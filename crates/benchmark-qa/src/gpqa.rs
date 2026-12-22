//! GPQA Diamond question pool, embedded at build time.
//!
//! The dataset is sourced and verified at build time (see `build.rs` and
//! `qa.lock.yaml`): the pinned `dataset.zip` is fetched, its ZipCrypto
//! archive is decrypted, the 78-column Airtable CSV is converted to
//! frozen-shuffle JSONL, and every stage output is sha256-verified against
//! the lock before it is staged under `target/qa-bundle` and embedded here
//! with `rust-embed`. No dataset content is committed to this repository.
//!
//! [`GpqaQuestion`] mirrors `benchmark_mmlu::MmluQuestion`'s field shape.
//! The pool loads once (lazily) from the embedded JSONL and is guarded on
//! load: 198 questions, unique ids, four non-empty choices each, an answer
//! index in `0..4`, and ids of the form `{subdomain-slug}-{nnn}` with
//! per-subdomain 3-digit counters in Record-ID-sorted order (the JSONL's
//! own order). A malformed pool panics at first access — it must never
//! reach a benchmark run.

use std::sync::LazyLock;

use rust_embed::Embed;
use serde::Deserialize;

use crate::QaPoolItem;

/// The staged QA dataset bundle produced by `build.rs`.
///
/// The folder is a *relative* path because `rust-embed`'s `compression` feature
/// rejects absolute paths; it resolves relative to this crate (where `Cargo.toml`
/// lives), so this points at `<repo>/target/qa-bundle`.
///
/// `debug-embed` is enabled so debug/test builds use the embedded data too.
///
/// This embeds the WHOLE bundle folder, so every QA category reads its staged
/// JSONL through this one struct (GPQA: `gpqa/gpqa.jsonl`; MMLU-Pro:
/// `mmlupro/mmlupro-test.jsonl`, `mmlupro/mmlupro-validation.jsonl`) — one
/// copy of the bundle in the binary, not one per category. Hence `pub(crate)`:
/// [`crate::mmlupro`] shares it.
#[derive(Embed)]
#[folder = "../../target/qa-bundle"]
pub(crate) struct QaBundle;

/// The embedded, converted GPQA Diamond JSONL inside the bundle.
const POOL_FILE: &str = "gpqa/gpqa.jsonl";

/// The expected pool size, pinned by `qa.lock.yaml` and re-checked on load.
const EXPECTED_QUESTIONS: usize = 198;

/// One GPQA Diamond question: the unit queued, run and scored in the `gpqa`
/// category. Field shape mirrors `benchmark_mmlu::MmluQuestion`; the field
/// order is the JSONL record's emitted field order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GpqaQuestion {
    /// Stable pool-wide identifier, `{subdomain-slug}-{nnn}`
    /// (e.g. `organic_chemistry-001`): the queue item's exercise and the
    /// result's exercise name.
    pub id: String,
    /// High-level domain (`Biology`, `Chemistry`, `Physics`): the
    /// stratification group.
    pub domain: String,
    /// Subdomain as written in the upstream CSV (e.g. `Organic Chemistry`).
    pub subdomain: String,
    /// The question text, verbatim UTF-8 (embedded newlines, raw LaTeX and
    /// non-ASCII characters preserved by the converter).
    pub question: String,
    /// The four answer choices post-shuffle, in A–D display order.
    pub choices: [String; 4],
    /// The correct choice's index AFTER the frozen shuffle: 0 = A … 3 = D.
    pub answer: u8,
}

impl QaPoolItem for GpqaQuestion {
    fn id(&self) -> &str {
        &self.id
    }
    fn group(&self) -> &str {
        &self.domain
    }
}

/// Build the zero-shot chain-of-thought prompt for one GPQA question —
/// GPQA's own builder (operator decision S2): the frozen MMLU letter format
/// ([`crate::build_prompt`]) never grows a CoT branch, so GPQA gets its own
/// deterministic shape instead — and it is ALWAYS zero-shot: no exemplars
/// ever, no example answers embedded.
///
/// The shape (frozen; grading is tuned against it):
///
/// 1. an instruction that states the four choices A–D, asks the model to
///    think through the problem step by step, and names the final-answer
///    format the grader parses: the letter of the correct choice, on the
///    final line, in the form `Answer: X`;
/// 2. the question text, verbatim (embedded newlines and LaTeX preserved —
///    the converter keeps them);
/// 3. the four choices, lettered `A.`–`D.` in post-shuffle display order.
///
/// [`crate::parse_letter`] with 4 choices extracts the graded letter from
/// the reply (the `Answer: X` marker, a lone letter on the last non-empty
/// line, or a letter-led choice); an unparseable reply is graded wrong.
pub fn build_gpqa_prompt(question: &GpqaQuestion) -> String {
    let mut prompt = String::with_capacity(question.question.len() + 512);
    prompt.push_str(
        "Answer the following multiple choice question. Think through the \
         problem step by step, then give the letter of the correct choice on \
         the final line in the form \"Answer: X\", where X is A, B, C, or D.\n\n",
    );
    prompt.push_str(&question.question);
    prompt.push_str("\n\n");
    for (i, choice) in question.choices.iter().enumerate() {
        prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, choice));
    }
    prompt
}

/// The full GPQA Diamond pool, loaded once from the embedded bundle and
/// guarded (see [`validate`]). The lazy singleton mirrors the MMLU dataset
/// accessor: parsing happens on first access, never per call.
pub fn gpqa_questions() -> &'static [GpqaQuestion] {
    &POOL
}

static POOL: LazyLock<Vec<GpqaQuestion>> = LazyLock::new(load_pool);

fn load_pool() -> Vec<GpqaQuestion> {
    let file = QaBundle::get(POOL_FILE).unwrap_or_else(|| {
        panic!(
            "the embedded bundle is missing `{POOL_FILE}`: build.rs stages it \
             under target/qa-bundle before this crate compiles"
        )
    });
    let text = std::str::from_utf8(&file.data)
        .expect("the embedded GPQA JSONL is valid UTF-8 (the converter preserves it verbatim)");
    let questions: Vec<GpqaQuestion> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .expect("every embedded GPQA JSONL record parses into a GpqaQuestion")
        })
        .collect();
    validate(&questions);
    questions
}

/// The load-time guards: pool size, unique ids, four non-empty choices, the
/// answer index range, and the id contract `{subdomain-slug}-{nnn}` with
/// per-subdomain 3-digit counters in pool (Record-ID-sorted) order.
///
/// A violation panics: the embedded bundle failed the pin gate that produced
/// it, and a malformed pool must never reach a benchmark run.
fn validate(questions: &[GpqaQuestion]) {
    assert_eq!(
        questions.len(),
        EXPECTED_QUESTIONS,
        "the GPQA Diamond pool is pinned at {EXPECTED_QUESTIONS} questions"
    );
    let mut seen_ids = std::collections::HashSet::with_capacity(questions.len());
    let mut counters: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for q in questions {
        // Exactly four choices is enforced by the `[String; 4]` type itself;
        // the gate that is NOT type-level is presence.
        assert!(
            q.choices.iter().all(|c| !c.trim().is_empty()),
            "{}: all four answer choices are non-empty",
            q.id
        );
        assert!(
            q.answer < 4,
            "{}: answer index {} is outside 0..4",
            q.id,
            q.answer
        );
        assert!(seen_ids.insert(&q.id), "duplicate question id `{}`", q.id);

        // Id contract: `{subdomain-slug}-{nnn}`. The slug is the subdomain
        // lower-cased with non-alphanumeric runs collapsed to `_`; the
        // counter is 3 digits and counts up per subdomain in pool order
        // (the JSONL's Record-ID-sorted order).
        let slug = slugify(&q.subdomain);
        let (prefix, number) =
            q.id.rsplit_once('-')
                .unwrap_or_else(|| panic!("{}: id has no `-` separator", q.id));
        assert!(
            number.len() == 3 && number.chars().all(|c| c.is_ascii_digit()),
            "{}: id counter `{number}` is not 3 digits",
            q.id
        );
        assert_eq!(
            prefix, slug,
            "{}: id slug `{prefix}` does not match subdomain `{}` slug `{slug}`",
            q.id, q.subdomain
        );
        let counter = counters.entry(slug).or_insert(0);
        *counter += 1;
        assert_eq!(
            number.parse::<u32>().expect("3 ascii digits"),
            *counter,
            "{}: per-subdomain counter out of order (expected {counter} in pool order)",
            q.id
        );
    }
}

/// Lower-cases a subdomain into an id slug: runs of non-alphanumerics become
/// `_`, leading/trailing `_` are trimmed (`Organic Chemistry` ->
/// `organic_chemistry`).
///
/// Frozen copy of `benchmark_qa_build::gpqa::slugify` (the build crate is a
/// build-dependency here, not importable at runtime). The 198 embedded ids
/// are pinned by `qa.lock.yaml`'s `staged.jsonl` sha, so any drift between
/// the two copies fails the pin gate, not the benchmark.
fn slugify(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_sep = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_sep = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool is the pinned 198 GPQA Diamond questions with unique ids.
    #[test]
    fn pool_is_198_questions_with_unique_ids() {
        let questions = gpqa_questions();
        assert_eq!(
            questions.len(),
            EXPECTED_QUESTIONS,
            "the GPQA Diamond pool is 198 questions"
        );
        let mut ids: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(questions.len());
        for q in questions {
            assert!(ids.insert(&q.id), "duplicate question id `{}`", q.id);
        }
        assert_eq!(ids.len(), EXPECTED_QUESTIONS);
    }

    /// Every question carries four non-empty choices and an answer index in
    /// `0..4` (the same shape contract MMLU's pool tests enforce).
    #[test]
    fn every_question_has_four_non_empty_choices_and_a_valid_answer() {
        for q in gpqa_questions() {
            assert_eq!(q.choices.len(), 4, "{}: four choices", q.id);
            for (i, choice) in q.choices.iter().enumerate() {
                assert!(!choice.trim().is_empty(), "{}: choice {i} is empty", q.id);
            }
            assert!(q.answer < 4, "{}: answer {} outside 0..4", q.id, q.answer);
        }
    }

    /// Ids follow `{subdomain-slug}-{nnn}`: the slug is the subdomain's, the
    /// counter is 3 digits and counts up per subdomain in pool order.
    #[test]
    fn ids_follow_the_subdomain_slug_scheme_with_ordered_counters() {
        let mut counters: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for q in gpqa_questions() {
            let slug = slugify(&q.subdomain);
            assert!(
                q.id.starts_with(&format!("{slug}-")),
                "{}: id does not start with the subdomain slug `{slug}`",
                q.id
            );
            let number = &q.id[slug.len() + 1..];
            assert_eq!(number.len(), 3, "{}: counter is not 3 digits", q.id);
            assert!(
                number.chars().all(|c| c.is_ascii_digit()),
                "{}: counter `{number}` is not digits",
                q.id
            );
            let counter = counters.entry(slug).or_insert(0);
            *counter += 1;
            assert_eq!(
                number.parse::<u32>().unwrap(),
                *counter,
                "{}: per-subdomain counter out of order",
                q.id
            );
        }
    }

    /// The domain/subdomain tallies match the pinned facts: Biology 19 /
    /// Chemistry 93 / Physics 86 over 13 distinct subdomains (the same
    /// tallies `qa.lock.yaml` records).
    #[test]
    fn domain_and_subdomain_tallies_match_the_pinned_facts() {
        let mut domains: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        let mut subdomains: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for q in gpqa_questions() {
            *domains.entry(&q.domain).or_insert(0) += 1;
            subdomains.insert(&q.subdomain);
        }
        assert_eq!(
            domains.get("Biology"),
            Some(&19),
            "Biology has 19 questions: {domains:?}"
        );
        assert_eq!(
            domains.get("Chemistry"),
            Some(&93),
            "Chemistry has 93 questions: {domains:?}"
        );
        assert_eq!(
            domains.get("Physics"),
            Some(&86),
            "Physics has 86 questions: {domains:?}"
        );
        assert_eq!(domains.len(), 3, "exactly three domains: {domains:?}");
        assert_eq!(
            subdomains.len(),
            13,
            "13 distinct subdomains: {subdomains:?}"
        );
    }

    /// Answer-letter distribution guard: with n = 198 and p = 0.25 under a
    /// uniform correct letter, each letter's count is Binomial(198, 0.25):
    /// mean = 49.5, σ = √(n·p·(1−p)) = √37.125 ≈ 6.09, so the ±3σ band is
    /// [31.2, 67.8] → the integer guard **31..=68**. The bound is loose
    /// enough for binomial noise — P(a given letter falls outside ±3σ) ≈
    /// 0.27%, and the frozen seed's true counts (A=45, B=46, C=54, D=53)
    /// sit ~2.3σ inside it — and tight enough to catch systematic bias:
    /// all-A (198/0/0/0), a letter missing entirely (0), or any ~2× skew
    /// all fail. The shuffle is uniform per question (the frozen
    /// `SeededRng` Fisher–Yates over `[correct, inc1, inc2, inc3]`), so a
    /// pass means no positional bias leaked into the converted pool.
    #[test]
    fn answer_letter_distribution_is_balanced() {
        let mut counts = [0u32; 4];
        for q in gpqa_questions() {
            counts[q.answer as usize] += 1;
        }
        assert_eq!(counts.iter().sum::<u32>(), EXPECTED_QUESTIONS as u32);
        for (letter, count) in counts.iter().enumerate() {
            assert!(
                (31..=68).contains(count),
                "answer letter {} has {count} questions — outside the 31..=68 \
                 3σ band; counts {counts:?} suggest systematic bias, not the \
                 frozen uniform shuffle",
                (b'A' + letter as u8) as char,
            );
        }
    }

    /// The embedded bundle's sha256 equals the `qa.lock.yaml` `staged.jsonl`
    /// pin: what runs in the binary is byte-identical to what the lock pins
    /// (the same contract the MMLU manifest hash test guards for the
    /// committed dataset).
    #[test]
    fn embedded_bundle_matches_the_lock_pin() {
        use benchmark_qa_build::lock::QaLock;
        use benchmark_qa_build::verify::sha256_hex;

        const LOCK: &str = include_str!("../../../qa.lock.yaml");
        let lock = QaLock::parse(LOCK).expect("the committed qa.lock.yaml parses");
        let entry = lock.datasets.get("gpqa").expect("the lock pins gpqa");
        let pin = &entry.staged["jsonl"];
        assert_eq!(pin.path, "gpqa.jsonl");
        let embedded = QaBundle::get(POOL_FILE).expect("the embedded GPQA JSONL");
        assert_eq!(
            sha256_hex(&embedded.data),
            pin.sha256,
            "the embedded bundle drifted from the qa.lock.yaml pin: rebuild \
             from a verified cache, or re-pin deliberately with repin"
        );
    }

    /// The pool is a parsed-once singleton (the LazyLock contract).
    #[test]
    fn pool_is_a_parsed_once_singleton() {
        let first = gpqa_questions().as_ptr();
        let second = gpqa_questions().as_ptr();
        assert_eq!(first, second, "gpqa_questions() parses the pool once");
    }

    // =========================================================================
    // Prompt builder + grading glue — synthetic fixtures: no embedded data,
    // no network. These exercise [`build_gpqa_prompt`] and the letter-family
    // grading of the [`crate::QaItem::Gpqa`] variant.
    // =========================================================================

    /// A synthetic GPQA question for the prompt/grading tests.
    fn fixture(answer: u8) -> GpqaQuestion {
        GpqaQuestion {
            id: "test_domain-001".to_string(),
            domain: "Test Domain".to_string(),
            subdomain: "Test Domain".to_string(),
            question: "What is the value of X?".to_string(),
            choices: [
                "alpha".to_string(),
                "beta".to_string(),
                "gamma".to_string(),
                "delta".to_string(),
            ],
            answer,
        }
    }

    /// The prompt shape is the frozen zero-shot CoT: the question verbatim,
    /// the four choices lettered A–D in display order, the step-by-step
    /// instruction, and the final-letter format the grader parses — and it
    /// is deterministic (same question, same bytes).
    #[test]
    fn gpqa_prompt_states_the_four_lettered_choices_and_the_cot_instruction() {
        let q = fixture(2);
        let prompt = build_gpqa_prompt(&q);
        assert_eq!(prompt, build_gpqa_prompt(&q), "deterministic");
        // The question text, verbatim.
        assert!(prompt.contains("What is the value of X?"));
        // The four choices, lettered A–D in post-shuffle display order.
        assert!(prompt.contains("A. alpha"));
        assert!(prompt.contains("B. beta"));
        assert!(prompt.contains("C. gamma"));
        assert!(prompt.contains("D. delta"));
        // The CoT instruction and the final-answer format the grader parses.
        assert!(prompt.contains("step by step"));
        assert!(prompt.contains("Answer: X"));
        assert!(prompt.contains("A, B, C, or D"));
    }

    /// The prompt is zero-shot: no exemplar header, no example answers — the
    /// MMLU few-shot preamble never appears, each choice letter occurs
    /// exactly once, and the dispatch surface routes the GPQA variant to
    /// this builder with an empty exemplar slice.
    #[test]
    fn gpqa_prompt_is_zero_shot_with_no_exemplars() {
        let q = fixture(0);
        let prompt = build_gpqa_prompt(&q);
        assert!(
            !prompt.contains("with answers"),
            "no few-shot exemplar header"
        );
        for letter in ['A', 'B', 'C', 'D'] {
            assert_eq!(
                prompt.matches(&format!("{letter}. ")).count(),
                1,
                "exactly one `{letter}. ` choice — no exemplar blocks"
            );
        }
        // The dispatch surface's GPQA arm is this builder, zero-shot.
        let item = crate::QaItem::Gpqa(q.clone());
        assert_eq!(crate::qa_build_prompt(&item, 0, &[]), prompt);
    }

    /// Grading glue: the letter family. The recorded post-shuffle `answer`
    /// index is the expected letter; a correct letter grades [`QaGrade::Correct`]
    /// (in every form `parse_letter` accepts), a wrong letter
    /// [`QaGrade::Wrong`], and a reply with no parseable letter
    /// [`QaGrade::Unparseable`] — deterministic, no LLM judge, no retry.
    #[test]
    fn gpqa_grading_is_the_letter_family() {
        use crate::{grade, QaExpected, QaGrade, QaItem, QaParsed};

        // Answer index 1 = B: every reply form the prompt asks for grades
        // correct with the parsed letter recorded.
        for reply in [
            "Answer: B",
            "The answer is (B) because gamma is not X.",
            "Reasoning first.\nThe answer is B.",
            "Some reasoning here.\nB",
        ] {
            let item = QaItem::Gpqa(fixture(1));
            assert_eq!(
                grade(&item, reply),
                QaGrade::Correct {
                    parsed: QaParsed::Letter(1),
                    expected: QaExpected::Letter(1),
                },
                "`{reply}` grades correct"
            );
        }

        // A letter that parses but is not the expected one: wrong.
        let item = QaItem::Gpqa(fixture(1));
        assert_eq!(
            grade(&item, "Answer: D"),
            QaGrade::Wrong {
                parsed: QaParsed::Letter(3),
                expected: QaExpected::Letter(1),
            }
        );

        // No parseable letter: unparseable (counted wrong downstream), and a
        // letter outside the 0..4 range (E) is rejected, not clamped.
        for reply in ["I do not know.", "", "The value is complex."] {
            let item = QaItem::Gpqa(fixture(1));
            assert_eq!(
                grade(&item, reply),
                QaGrade::Unparseable {
                    expected: QaExpected::Letter(1),
                },
                "`{reply}` is unparseable"
            );
        }
        let item = QaItem::Gpqa(fixture(1));
        assert_eq!(
            grade(&item, "Answer: E"),
            QaGrade::Unparseable {
                expected: QaExpected::Letter(1),
            },
            "E is outside the A–D range: rejected, never clamped to D"
        );
    }

    /// The dispatch surface's pool accessors (`QaPoolItem` on `QaItem`) read
    /// through the GPQA variant: id and domain group.
    #[test]
    fn qa_item_gpqa_variant_exposes_id_and_domain_group() {
        use crate::QaPoolItem;
        let item = crate::QaItem::Gpqa(fixture(0));
        assert_eq!(item.id(), "test_domain-001");
        assert_eq!(item.group(), "Test Domain");
    }
}
