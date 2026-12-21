//! Embedded MMLU dataset: the frozen `cais/mmlu` test and dev splits,
//! committed as JSONL under `data/` and embedded at compile time. The binary
//! needs no network access and no files on disk at runtime.
//!
//! Provenance — upstream repository/revision, per-file sha256 of both the
//! upstream parquet files and the committed JSONL, and the expected counts —
//! lives in `data/manifest.json`. The `hash_verification` test re-hashes the
//! embedded content against that manifest; see
//! docs/adr/0001-commit-mmlu-dataset.md.

use std::sync::LazyLock;

use crate::MmluQuestion;

/// Committed dataset content, embedded at compile time.
const TEST_JSONL: &str = include_str!("../data/test.jsonl");
const DEV_JSONL: &str = include_str!("../data/dev.jsonl");

/// The frozen MMLU dataset: the full test split (the question pool every run
/// draws from) and the dev split (few-shot exemplars only — never queued,
/// never scored).
#[derive(Debug)]
pub struct MmluDataset {
    test: Vec<MmluQuestion>,
    dev: Vec<MmluQuestion>,
}

impl MmluDataset {
    /// The full test split in dataset order: the MMLU question pool
    /// (14,042 questions over 57 subjects).
    pub fn test(&self) -> &[MmluQuestion] {
        &self.test
    }

    /// The dev split in dataset order: 5 exemplars per subject (285 total).
    /// Source of few-shot prompts only.
    pub fn dev(&self) -> &[MmluQuestion] {
        &self.dev
    }

    /// Subject slugs in first-seen order (57).
    pub fn subjects(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for q in self.test.iter().chain(self.dev.iter()) {
            if !seen.contains(&q.subject) {
                seen.push(q.subject.clone());
            }
        }
        seen
    }

    /// Test-split questions for one subject, in dataset order. Empty for an
    /// unknown subject.
    pub fn test_for_subject(&self, subject: &str) -> Vec<&MmluQuestion> {
        self.test.iter().filter(|q| q.subject == subject).collect()
    }
}

/// Parse one committed JSONL file. Panics on invalid content on purpose: the
/// embedded constant is guarded by the hash verification test, so a parse
/// failure means load-bearing content was edited, not a runtime condition.
fn parse_jsonl(jsonl: &str) -> Vec<MmluQuestion> {
    jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid embedded MMLU JSONL: {e}"))
        })
        .collect()
}

/// The embedded dataset, parsed once and cached for the process lifetime.
static DATASET: LazyLock<MmluDataset> = LazyLock::new(|| MmluDataset {
    test: parse_jsonl(TEST_JSONL),
    dev: parse_jsonl(DEV_JSONL),
});

/// The frozen dataset. Parsed once, borrowed for the process lifetime —
/// cheap to call from any thread.
pub fn dataset() -> &'static MmluDataset {
    &DATASET
}

/// The MMLU question pool: the full test split (14,042 questions).
pub fn test_questions() -> &'static [MmluQuestion] {
    &dataset().test
}

/// The dev split (285 questions, 5 per subject): few-shot exemplar source.
/// Exemplars never appear in the question pool.
pub fn dev_questions() -> &'static [MmluQuestion] {
    &dataset().dev
}

/// Up to `shots` exemplars for `subject`: the first `shots` dev questions of
/// that subject, in dataset order. Clamped to what the subject has (5), so
/// `shots` above 5 yields 5; an unknown subject yields none, and callers fall
/// back to zero-shot via [`crate::build_prompt`].
pub fn exemplars_for(subject: &str, shots: usize) -> Vec<&'static MmluQuestion> {
    dataset()
        .dev
        .iter()
        .filter(|q| q.subject == subject)
        .take(shots)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use sha2::{Digest, Sha256};
    use std::collections::{HashMap, HashSet};

    /// Provenance manifest, embedded so the verification test never touches
    /// the filesystem.
    const MANIFEST_JSON: &str = include_str!("../data/manifest.json");

    #[derive(Deserialize)]
    struct Manifest {
        dataset: String,
        license: String,
        upstream: Upstream,
        committed: Committed,
    }

    #[derive(Deserialize)]
    struct Upstream {
        repository: String,
        revision: String,
        test: UpstreamFile,
        dev: UpstreamFile,
    }

    #[derive(Deserialize)]
    struct UpstreamFile {
        path: String,
        sha256: String,
    }

    #[derive(Deserialize)]
    struct Committed {
        test: CommittedFile,
        dev: CommittedFile,
    }

    #[derive(Deserialize)]
    struct CommittedFile {
        file: String,
        sha256: String,
        questions: usize,
        subjects: usize,
        #[serde(default)]
        exemplars_per_subject: Option<usize>,
    }

    fn manifest() -> Manifest {
        serde_json::from_str(MANIFEST_JSON).expect("manifest.json parses")
    }

    fn sha256_hex(data: &[u8]) -> String {
        let digest = Sha256::digest(data);
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The committed JSONL files are the frozen benchmark content: their
    /// sha256 must match the provenance manifest exactly. Any edit — to text,
    /// choices, answers or ordering — fails here.
    #[test]
    fn hash_verification() {
        let m = manifest();
        assert_eq!(m.dataset, "cais/mmlu");
        assert_eq!(m.license, "MIT");
        assert_eq!(
            m.upstream.repository,
            "https://huggingface.co/datasets/cais/mmlu"
        );
        assert_eq!(m.upstream.test.path, "all/test-00000-of-00001.parquet");
        assert_eq!(m.upstream.dev.path, "all/dev-00000-of-00001.parquet");
        assert!(
            m.upstream.revision.len() == 40
                && m.upstream.revision.chars().all(|c| c.is_ascii_hexdigit()),
            "upstream revision is a pinned git commit sha: {}",
            m.upstream.revision
        );
        for (name, upstream, embedded) in [
            ("test", &m.upstream.test, TEST_JSONL.as_bytes()),
            ("dev", &m.upstream.dev, DEV_JSONL.as_bytes()),
        ] {
            assert_eq!(upstream.sha256.len(), 64, "{name}: upstream sha256 is hex");
            assert!(
                upstream.sha256.chars().all(|c| c.is_ascii_hexdigit()),
                "{name}: upstream sha256 is lowercase hex"
            );
            let committed = if name == "test" {
                &m.committed.test
            } else {
                &m.committed.dev
            };
            assert_eq!(
                sha256_hex(embedded),
                committed.sha256,
                "{name}.jsonl drifted from the committed provenance"
            );
        }
    }

    #[test]
    fn manifest_counts_match_the_embedded_data() {
        let m = manifest();
        assert_eq!(m.committed.test.file, "test.jsonl");
        assert_eq!(m.committed.dev.file, "dev.jsonl");
        assert_eq!(m.committed.test.questions, test_questions().len());
        assert_eq!(m.committed.dev.questions, dev_questions().len());
        assert_eq!(m.committed.test.subjects, dataset().subjects().len());
        assert_eq!(m.committed.dev.subjects, dataset().subjects().len());
        assert_eq!(m.committed.dev.exemplars_per_subject, Some(5));
    }

    #[test]
    fn test_split_is_the_frozen_14042_questions_over_57_subjects() {
        assert_eq!(test_questions().len(), 14_042);
        assert_eq!(dataset().subjects().len(), 57);
        // Every subject has at least 100 test questions (the MMLU floor).
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for q in test_questions() {
            *counts.entry(q.subject.as_str()).or_default() += 1;
        }
        assert_eq!(counts.len(), 57);
        assert!(
            counts.values().all(|&n| n >= 100),
            "subjects below the 100-question floor: {counts:?}"
        );
    }

    #[test]
    fn dev_split_is_285_questions_5_per_subject() {
        assert_eq!(dev_questions().len(), 285);
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for q in dev_questions() {
            *counts.entry(q.subject.as_str()).or_default() += 1;
        }
        assert_eq!(counts.len(), 57);
        assert!(
            counts.values().all(|&n| n == 5),
            "dev split must hold exactly 5 per subject: {counts:?}"
        );
    }

    #[test]
    fn ids_are_stable_well_formed_and_unique() {
        for (split, questions) in [("test", test_questions()), ("dev", dev_questions())] {
            let mut seen: HashSet<String> = HashSet::new();
            let mut per_subject: HashMap<&str, usize> = HashMap::new();
            for q in questions {
                let index = per_subject.entry(q.subject.as_str()).or_insert(0);
                assert_eq!(
                    q.id,
                    format!("{}-{:04}", q.subject, *index),
                    "{split}: id does not follow {{subject}}-{{index:04}}"
                );
                *index += 1;
                assert!(seen.insert(q.id.clone()), "{split}: duplicate id {}", q.id);
            }
        }
    }

    #[test]
    fn every_question_has_four_non_empty_choices_and_a_valid_answer() {
        for q in test_questions().iter().chain(dev_questions().iter()) {
            assert!(!q.question.trim().is_empty(), "empty question: {}", q.id);
            assert_eq!(q.choices.len(), 4, "not four choices: {}", q.id);
            for choice in &q.choices {
                assert!(
                    !choice.trim().is_empty(),
                    "empty choice in {}: {:?}",
                    q.id,
                    q.choices
                );
            }
            assert!(q.answer < 4, "answer {} out of range: {}", q.answer, q.id);
        }
    }

    #[test]
    fn exemplars_are_the_first_dev_questions_of_the_subject() {
        let dev = dev_questions();
        for subject in dataset().subjects() {
            let expected: Vec<&MmluQuestion> = dev
                .iter()
                .filter(|q| q.subject == subject)
                .take(5)
                .collect();
            let got = exemplars_for(&subject, 5);
            assert_eq!(got.len(), 5, "{subject}: expected 5 exemplars");
            for (g, e) in got.iter().zip(expected.iter()) {
                assert_eq!(g.id, e.id, "{subject}: exemplar order/content drift");
                assert_eq!(g.question, e.question);
                assert_eq!(g.answer, e.answer);
            }
            // Prefix property: fewer shots = a prefix of the 5-shot list.
            let prefix = exemplars_for(&subject, 3);
            let got_ids: Vec<&str> = got.iter().map(|q| q.id.as_str()).collect();
            assert_eq!(
                prefix.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
                &got_ids[..3]
            );
            assert!(exemplars_for(&subject, 0).is_empty());
            assert_eq!(
                exemplars_for(&subject, 99).len(),
                5,
                "{subject}: shots clamp to what the subject has"
            );
        }
    }

    #[test]
    fn exemplars_for_unknown_subject_is_empty_not_panic() {
        assert!(exemplars_for("not_a_subject", 5).is_empty());
        assert!(exemplars_for("", 5).is_empty());
    }

    #[test]
    fn dataset_is_a_parsed_once_singleton() {
        let a = dataset();
        let b = dataset();
        assert!(std::ptr::eq(a, b), "dataset() must not re-parse");
        assert!(std::ptr::eq(test_questions(), a.test()));
        assert!(std::ptr::eq(dev_questions(), a.dev()));
        assert_eq!(test_questions().len() + dev_questions().len(), 14_327);
    }

    #[test]
    fn test_for_subject_returns_only_that_subject_in_order() {
        let college_medicine = dataset().test_for_subject("college_medicine");
        assert!(!college_medicine.is_empty());
        assert!(college_medicine
            .iter()
            .all(|q| q.subject == "college_medicine"));
        // Same content as filtering test_questions() directly.
        let direct: Vec<&MmluQuestion> = test_questions()
            .iter()
            .filter(|q| q.subject == "college_medicine")
            .collect();
        assert_eq!(college_medicine, direct);
        assert!(dataset().test_for_subject("not_a_subject").is_empty());
    }
}
