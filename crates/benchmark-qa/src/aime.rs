//! AIME 1983–2025 question pool and the zero-shot chain-of-thought prompt
//! renderer, embedded at build time.
//!
//! The dataset is sourced and verified at build time (see `build.rs` and
//! `qa.lock.yaml`): the pinned `train-00000-of-00001.parquet` artifact is
//! fetched, decoded, and converted to the pool JSONL by
//! `benchmark_qa_build::aime`; every stage output is sha256-verified against
//! the lock before it is staged under `target/qa-bundle` and embedded here
//! through the shared [`QaBundle`] rust-embed folder
//! (the same embed the GPQA and MMLU-Pro pools use — one copy of the bundle,
//! not one per category). No dataset content is committed to this repository.
//!
//! The pinned source carries 1,035 verified rows; the converter excludes the
//! 15 truncated statements pinned under the lock's `groups.excluded`
//! (operator decision, recorded in the lock's attribution), so the shipped
//! pool is **1,020 problems**. Answers are integers 0–999 by definition
//! (actual range 0–997); exactly one problem accepts a secondary answer
//! (2022 AIME II #8 → [80, 81]).
//!
//! [`AimeQuestion`] mirrors the converter's record: `id` (the lock's
//! undashed `id_scheme`, used as-is — never re-derived at runtime), `year`
//! (STRING — review decision N1), `part` (normalized to [`AimePart`]: the
//! staged JSONL carries `null` for the pre-2000 single-sitting years and
//! `"AIME I"` / `"AIME II"` from 2000), `index` (1–15 per sitting),
//! `problem` (LaTeX as-is, including the 51 rows with intact `[asy]` figure
//! code), and `accepted_answers` (non-empty, ⊆ 0–999).
//!
//! The pool loads once (lazily) from the embedded JSONL and is guarded on
//! load: 1,020 questions, unique ids matching the `(year, part, index)` id
//! scheme, a part/year consistency check (single-sitting ⟺ pre-2000),
//! `index` in 1–15, and a non-empty `accepted_answers` set within 0–999 on
//! every row. A malformed pool panics at first access — it must never reach
//! a benchmark run.
//!
//! AIME gets its own prompt renderer (operator decision S2, the GPQA /
//! MMLU-Pro precedent): the frozen MMLU letter format
//! ([`crate::build_prompt`]) never grows a CoT branch or an answer-less
//! question, so [`build_aime_prompt`] renders the zero-shot CoT shape —
//! instruction, then the problem statement verbatim. Grading is the integer
//! family: [`crate::parse_integer_answer`] + [`crate::answer_accepted`]
//! set membership (the [`crate::QaItem::Aime`] arm of [`crate::grade`]).

use std::sync::LazyLock;

use serde::{Deserialize, Deserializer};

use crate::gpqa::QaBundle;
use crate::QaPoolItem;

/// The embedded, converted AIME JSONL inside the bundle.
const POOL_FILE: &str = "aime/aime.jsonl";

/// The expected pool size, pinned by `qa.lock.yaml` (`counts.questions`:
/// 1,020 = 1,035 raw rows − the 15 excluded truncated statements) and
/// re-checked on load.
const EXPECTED_QUESTIONS: usize = 1_020;

/// First year with two sittings (AIME I + AIME II); years before this are
/// single-sitting (staged `part` = `null`). Mirrors
/// `benchmark_qa_build::aime::FIRST_TWO_SITTING_YEAR` (the build crate is a
/// build-dependency here, not importable at runtime); the 1,020 embedded rows
/// are pinned by `qa.lock.yaml`'s staged sha, so any drift between the two
/// copies fails the pin gate, not the benchmark.
const FIRST_TWO_SITTING_YEAR: u32 = 2000;

/// The answer range AIME is defined over: integers 0–999. Out-of-range
/// values never occur in the pool (the load guard rejects them) and are never
/// clamped on the grading side.
const MAX_ANSWER: u16 = 999;

/// The AIME sitting a problem belongs to — the staged `part` field,
/// normalized to an enum distinguishing the three sittings. The staged JSONL
/// carries `null` for the pre-2000 single-sitting years and the literal
/// strings `"AIME I"` / `"AIME II"` from 2000 (the build-side converter
/// normalizes the raw `"AIME"` part string to `null`); the load-time guard
/// re-checks the part/year consistency this normalization encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AimePart {
    /// Pre-2000 single-sitting (staged `part` = `null`; the lock's
    /// `groups.parts` key is `single_sitting`).
    SingleSitting,
    /// AIME I, 2000 onward.
    AimeI,
    /// AIME II, 2000 onward.
    AimeII,
}

impl AimePart {
    /// The sitting's group label — the key `qa.lock.yaml` records under
    /// `groups.parts` (`single_sitting` / `AIME I` / `AIME II`). The stage-4
    /// execution surface records the same label as the result's part.
    pub fn label(self) -> &'static str {
        match self {
            AimePart::SingleSitting => "single_sitting",
            AimePart::AimeI => "AIME I",
            AimePart::AimeII => "AIME II",
        }
    }
}

/// Deserializes the staged `part` into an [`AimePart`]: `null` →
/// [`AimePart::SingleSitting`], `"AIME I"` → [`AimePart::AimeI`],
/// `"AIME II"` → [`AimePart::AimeII`]. Any other value is a deserialization
/// error — the staged layout (pinned by `qa.lock.yaml`'s staged sha) carries
/// only the three forms, so an unknown string means the pool drifted and must
/// fail loudly at load, not be guessed at.
fn part_from_option<'de, D>(deserializer: D) -> Result<AimePart, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(deserializer)?;
    match raw.as_deref() {
        None => Ok(AimePart::SingleSitting),
        Some("AIME I") => Ok(AimePart::AimeI),
        Some("AIME II") => Ok(AimePart::AimeII),
        Some(other) => Err(serde::de::Error::custom(format!(
            "unknown AIME part `{other}`: the staged layout carries only \
             null (single-sitting), \"AIME I\", or \"AIME II\""
        ))),
    }
}

/// One AIME problem: the unit queued, run and scored in the `aime` category.
/// Field order is the embedded JSONL record's emitted field order.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AimeQuestion {
    /// Stable pool-wide identifier, the lock's undashed `id_scheme` used
    /// as-is (never re-derived at runtime): pre-2000 `{year}-{index:02}`
    /// (e.g. `1983-01`); 2000+ `{year}-i{index:02}` / `{year}-ii{index:02}`
    /// (e.g. `2025-i07`, `2022-ii08`). The queue item's exercise and the
    /// result's exercise name; the year is the leading segment, so it stays
    /// recoverable for year-subset scheduling.
    pub id: String,
    /// Competition year as a STRING (review decision N1; e.g. `"1983"`): the
    /// stratification group and the year-subset selection key.
    pub year: String,
    /// The sitting the problem belongs to (staged `part`, normalized).
    #[serde(deserialize_with = "part_from_option")]
    pub part: AimePart,
    /// Problem number within its sitting, 1–15.
    pub index: i32,
    /// The problem statement, LaTeX verbatim (embedded newlines, raw LaTeX,
    /// `[asy]` figure code and non-ASCII characters preserved by the
    /// converter; the 51 rows carrying intact figure code keep them).
    pub problem: String,
    /// The accepted answers, upstream order preserved: non-empty, every
    /// value ⊆ 0–999. Usually a singleton; exactly one row carries a
    /// secondary answer (2022 AIME II #8 → [80, 81], the AoPS key: "080 or
    /// 081 (both were accepted)"). Correctness is set membership against
    /// the value [`crate::parse_integer_answer`] extracted.
    pub accepted_answers: Vec<u16>,
}

impl QaPoolItem for AimeQuestion {
    fn id(&self) -> &str {
        &self.id
    }
    fn group(&self) -> &str {
        &self.year
    }
}

/// The full AIME pool, loaded once from the embedded bundle and guarded (see
/// [`validate`]). The lazy singleton mirrors the GPQA and MMLU dataset
/// accessors: parsing happens on first access, never per call. The pool is
/// never sampled at runtime — year-subset selection is the scheduler's job
/// (plan decision: deterministic pool, no seed).
pub fn aime_questions() -> &'static [AimeQuestion] {
    &POOL
}

static POOL: LazyLock<Vec<AimeQuestion>> = LazyLock::new(load_pool);

fn load_pool() -> Vec<AimeQuestion> {
    let file = QaBundle::get(POOL_FILE).unwrap_or_else(|| {
        panic!(
            "the embedded bundle is missing `{POOL_FILE}`: build.rs stages \
             it under target/qa-bundle before this crate compiles"
        )
    });
    let text = std::str::from_utf8(&file.data)
        .expect("the embedded AIME JSONL is valid UTF-8 (the converter preserves it verbatim)");
    let questions: Vec<AimeQuestion> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .expect("every embedded AIME JSONL record parses into an AimeQuestion")
        })
        .collect();
    validate(&questions);
    questions
}

/// The load-time guards: pool size, unique ids, the id scheme derived from
/// `(year, part, index)` (the lock's `id_scheme` is the record), part/year
/// consistency (single-sitting ⟺ pre-2000), `index` in 1–15, a 4-digit
/// year, and a non-empty `accepted_answers` set within 0–999 on every row.
///
/// A violation panics: the embedded bundle failed the pin gate that produced
/// it, and a malformed pool must never reach a benchmark run.
fn validate(questions: &[AimeQuestion]) {
    assert_eq!(
        questions.len(),
        EXPECTED_QUESTIONS,
        "the AIME pool is pinned at {EXPECTED_QUESTIONS} questions"
    );
    let mut seen_ids = std::collections::HashSet::with_capacity(questions.len());
    for q in questions {
        assert!(seen_ids.insert(&q.id), "duplicate question id `{}`", q.id);
        assert!(
            q.year.len() == 4 && q.year.chars().all(|c| c.is_ascii_digit()),
            "{}: year `{}` is not 4 ascii digits",
            q.id,
            q.year
        );
        let year: u32 = q.year.parse().expect("a 4-digit ascii year parses as u32");
        assert!(
            (1..=15).contains(&q.index),
            "{}: index {} is outside 1..=15",
            q.id,
            q.index
        );
        match q.part {
            AimePart::SingleSitting => assert!(
                year < FIRST_TWO_SITTING_YEAR,
                "{}: single-sitting part in a two-sitting year ({year})",
                q.id
            ),
            AimePart::AimeI | AimePart::AimeII => assert!(
                year >= FIRST_TWO_SITTING_YEAR,
                "{}: two-sitting part in a single-sitting year ({year})",
                q.id
            ),
        }
        // The id scheme (the lock's `id_scheme`, reconciled undashed in the
        // spec): `{year}-{index:02}` single-sitting; `{year}-i{index:02}` /
        // `{year}-ii{index:02}` from 2000. The runtime uses the staged id
        // as-is; this check proves the staged ids still match their
        // `(year, part, index)` record.
        let expected_id = match q.part {
            AimePart::SingleSitting => format!("{}-{:02}", q.year, q.index),
            AimePart::AimeI => format!("{}-i{:02}", q.year, q.index),
            AimePart::AimeII => format!("{}-ii{:02}", q.year, q.index),
        };
        assert_eq!(
            q.id, expected_id,
            "{}: id does not match the (year, part, index) id scheme",
            q.id
        );
        assert!(
            !q.accepted_answers.is_empty(),
            "{}: accepted_answers is empty — the set accepts nothing and \
             grading would be impossible",
            q.id
        );
        assert!(
            q.accepted_answers.iter().all(|a| *a <= MAX_ANSWER),
            "{}: an accepted answer is outside 0..={MAX_ANSWER}",
            q.id
        );
    }
}

/// Build the zero-shot chain-of-thought prompt for one AIME problem — AIME's
/// own builder (operator decision S2, the GPQA / MMLU-Pro precedent): the
/// frozen MMLU letter format ([`crate::build_prompt`]) never grows a CoT
/// branch and never renders a question without choices, so AIME gets its own
/// deterministic shape — and it is ALWAYS zero-shot: no exemplars ever, no
/// example answers embedded.
///
/// The shape (frozen; grading is tuned against it) mirrors the GPQA /
/// MMLU-Pro zero-shot CoT prompts, adapted to an answer-less integer problem:
///
/// 1. an instruction that asks the model to think through the problem step by
///    step and names the final-answer format the grader parses: a single
///    integer between 0 and 999, on the final line, in the form
///    `Answer: N` — the `Answer` marker also feeds
///    [`crate::parse_integer_answer`]'s marker branch;
/// 2. the problem statement, verbatim (LaTeX, embedded newlines and `[asy]`
///    figure code preserved by the converter).
///
/// No choices, no completion marker after the problem: the model writes the
/// `Answer: N` line itself. [`crate::parse_integer_answer`] extracts the
/// graded integer from the reply (boxed-first, the last valid `answer`
/// marker, the last non-empty line; out-of-range candidates are unparseable,
/// never clamped); correctness is [`crate::answer_accepted`] set membership
/// in the problem's `accepted_answers`; an unparseable reply is graded wrong.
pub fn build_aime_prompt(question: &AimeQuestion) -> String {
    let mut prompt = String::with_capacity(question.problem.len() + 256);
    prompt.push_str(
        "Answer the following mathematics problem. Think through the \
         problem step by step, then give your answer as a single integer \
         between 0 and 999 on the final line in the form \"Answer: N\".\n\n",
    );
    prompt.push_str(&question.problem);
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic AIME question for the prompt/grading tests.
    fn fixture(id: &str, year: &str, part: AimePart, index: i32, accepted: &[u16]) -> AimeQuestion {
        AimeQuestion {
            id: id.to_string(),
            year: year.to_string(),
            part,
            index,
            problem: "What is the value of X?".to_string(),
            accepted_answers: accepted.to_vec(),
        }
    }

    // =========================================================================
    // Pool loading + guards — the real embedded pool.
    // =========================================================================

    /// The pool is the pinned 1,020 AIME problems with unique ids.
    #[test]
    fn pool_is_1020_questions_with_unique_ids() {
        let questions = aime_questions();
        assert_eq!(
            questions.len(),
            EXPECTED_QUESTIONS,
            "the AIME pool is 1,020 questions (1,035 raw − 15 excluded)"
        );
        let mut ids: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(questions.len());
        for q in questions {
            assert!(ids.insert(&q.id), "duplicate question id `{}`", q.id);
        }
        assert_eq!(ids.len(), EXPECTED_QUESTIONS);
    }

    /// Year coverage is complete: every year 1983–2025 is present (43
    /// distinct years, minus none — the 15 excluded rows do not empty any
    /// year).
    #[test]
    fn year_coverage_is_complete_1983_to_2025() {
        let mut years: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for q in aime_questions() {
            years.insert(&q.year);
        }
        assert_eq!(years.len(), 43, "43 distinct years: {years:?}");
        assert_eq!(years.iter().next().copied(), Some("1983"));
        assert_eq!(years.iter().next_back().copied(), Some("2025"));
        for year in 1983..=2025 {
            let key = year.to_string();
            assert!(
                years.contains(key.as_str()),
                "year {year} is missing from the pool"
            );
        }
    }

    /// Per-year counts match the pinned fact table (`qa.lock.yaml`
    /// `groups.years`, verified against the AoPS record at pin time): the
    /// full-sitting years carry 15 (single-sitting) or 30 (two sittings);
    /// the exclusion years are 1989→12, 2000→28, 2008/2010/2013/2023/2024→29.
    #[test]
    fn per_year_counts_match_the_pinned_facts() {
        let mut counts: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        for q in aime_questions() {
            *counts.entry(&q.year).or_insert(0) += 1;
        }
        let expected: [(&str, u32); 43] = [
            ("1983", 15),
            ("1984", 14),
            ("1985", 15),
            ("1986", 14),
            ("1987", 15),
            ("1988", 15),
            ("1989", 12),
            ("1990", 14),
            ("1991", 14),
            ("1992", 15),
            ("1993", 15),
            ("1994", 14),
            ("1995", 15),
            ("1996", 15),
            ("1997", 15),
            ("1998", 15),
            ("1999", 15),
            ("2000", 28),
            ("2001", 30),
            ("2002", 30),
            ("2003", 30),
            ("2004", 30),
            ("2005", 30),
            ("2006", 30),
            ("2007", 30),
            ("2008", 29),
            ("2009", 30),
            ("2010", 29),
            ("2011", 30),
            ("2012", 30),
            ("2013", 29),
            ("2014", 30),
            ("2015", 30),
            ("2016", 30),
            ("2017", 30),
            ("2018", 30),
            ("2019", 30),
            ("2020", 30),
            ("2021", 30),
            ("2022", 30),
            ("2023", 29),
            ("2024", 29),
            ("2025", 30),
        ];
        for (year, count) in expected {
            assert_eq!(
                counts.get(year),
                Some(&count),
                "year {year} count mismatch: {counts:?}"
            );
        }
        assert_eq!(
            counts.len(),
            expected.len(),
            "no year beyond the fact table"
        );
        let total: u32 = counts.values().sum();
        assert_eq!(total, EXPECTED_QUESTIONS as u32);
    }

    /// Part distribution matches the pinned facts (`qa.lock.yaml`
    /// `groups.parts`): 247 single-sitting + 388 AIME I + 385 AIME II over
    /// 1,020 — and the part/year normalization holds: single-sitting ⟺
    /// pre-2000, two sittings ⟺ 2000+.
    #[test]
    fn part_distribution_is_247_388_385_with_part_year_consistency() {
        let mut labels: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        for q in aime_questions() {
            *labels.entry(q.part.label()).or_insert(0) += 1;
        }
        assert_eq!(
            labels.get("single_sitting"),
            Some(&247),
            "single-sitting count: {labels:?}"
        );
        assert_eq!(labels.get("AIME I"), Some(&388), "AIME I count: {labels:?}");
        assert_eq!(
            labels.get("AIME II"),
            Some(&385),
            "AIME II count: {labels:?}"
        );
        assert_eq!(labels.len(), 3, "exactly three sittings: {labels:?}");

        // The normalization invariant: the staged `part` distinguishes the
        // three sittings exactly along the 2000 boundary.
        for q in aime_questions() {
            let year: u32 = q.year.parse().unwrap();
            match q.part {
                AimePart::SingleSitting => assert!(year < FIRST_TWO_SITTING_YEAR),
                AimePart::AimeI | AimePart::AimeII => {
                    assert!(year >= FIRST_TWO_SITTING_YEAR)
                }
            }
        }
    }

    /// Id scheme goldens + structure: the three scheme forms exist verbatim
    /// (`1983-01` single-sitting, `2025-i07` AIME I, `2022-ii08` AIME II —
    /// the ids are used as-is, never re-derived at runtime), and every id in
    /// the pool matches the `(year, part, index)` scheme the lock records.
    #[test]
    fn id_scheme_goldens_and_per_row_structure() {
        let pool = aime_questions();
        let by_id: std::collections::HashMap<&str, &AimeQuestion> =
            pool.iter().map(|q| (q.id.as_str(), q)).collect();
        for golden in ["1983-01", "2025-i07", "2022-ii08"] {
            let q = by_id
                .get(golden)
                .unwrap_or_else(|| panic!("golden id `{golden}` is missing from the pool"));
            assert_eq!(q.year, &golden[..4]);
            match golden {
                "1983-01" => assert_eq!(q.part, AimePart::SingleSitting),
                "2025-i07" => assert_eq!(q.part, AimePart::AimeI),
                _ => assert_eq!(q.part, AimePart::AimeII),
            }
        }
        // Every id matches the scheme derived from its record (the same
        // contract [`validate`] enforces at load).
        for q in pool {
            let expected = match q.part {
                AimePart::SingleSitting => format!("{}-{:02}", q.year, q.index),
                AimePart::AimeI => format!("{}-i{:02}", q.year, q.index),
                AimePart::AimeII => format!("{}-ii{:02}", q.year, q.index),
            };
            assert_eq!(q.id, expected, "{}: id scheme drift", q.id);
        }
    }

    /// Accepted-answer guards: non-empty on every row, every value ⊆ 0–999,
    /// and exactly ONE multi-answer row — 2022 AIME II #8 → [80, 81] (the
    /// AoPS key: "080 or 081 (both were accepted)").
    #[test]
    fn accepted_answers_are_non_empty_in_range_with_exactly_one_multi_answer_row() {
        let mut multi: Vec<&str> = Vec::new();
        for q in aime_questions() {
            assert!(
                !q.accepted_answers.is_empty(),
                "{}: empty accepted_answers",
                q.id
            );
            assert!(
                q.accepted_answers.iter().all(|a| *a <= MAX_ANSWER),
                "{}: accepted answer outside 0..={MAX_ANSWER}",
                q.id
            );
            if q.accepted_answers.len() > 1 {
                multi.push(q.id.as_str());
            }
        }
        assert_eq!(
            multi,
            vec!["2022-ii08"],
            "exactly one multi-answer row: 2022 AIME II #8"
        );
        let row = aime_questions()
            .iter()
            .find(|q| q.id == "2022-ii08")
            .expect("2022-ii08 is in the pool");
        assert_eq!(row.accepted_answers, vec![80, 81]);
    }

    /// Problem-text guards: 2024 AIME I #5 had its `==Video Solution` tail
    /// trimmed at conversion (the tail must not survive) and keeps its
    /// `[asy]` figure code intact; no row anywhere carries the tail; 51 rows
    /// carry intact `[asy]` figure code; the year is a STRING (review
    /// decision N1 — the field type is `String`, so a JSON number could not
    /// deserialize into it at all).
    #[test]
    fn problem_text_guards_video_tail_trimmed_asy_intact_year_is_string() {
        let video_tail = "==Video Solution";
        let mut asy_rows = 0usize;
        for q in aime_questions() {
            assert!(
                !q.problem.contains(video_tail),
                "{}: the ==Video Solution tail survived conversion",
                q.id
            );
            if q.problem.contains("[asy]") {
                asy_rows += 1;
                assert!(
                    q.problem.contains("[/asy]"),
                    "{}: [asy] figure code is not closed",
                    q.id
                );
            }
            // Year is a 4-digit string (the N1 decision; type-level String).
            assert_eq!(q.year.len(), 4, "{}: year is not a 4-char string", q.id);
        }
        assert_eq!(asy_rows, 51, "51 rows carry intact [asy] figure code");
        let row = aime_questions()
            .iter()
            .find(|q| q.id == "2024-i05")
            .expect("2024-i05 is in the pool");
        assert!(
            !row.problem.contains(video_tail),
            "2024-i05: ==Video Solution tail must be trimmed"
        );
        assert!(
            row.problem.contains("[asy]") && row.problem.contains("[/asy]"),
            "2024-i05: [asy] figure code must be intact"
        );
    }

    /// The embedded bundle's sha256 equals the `qa.lock.yaml` staged pin:
    /// what runs in the binary is byte-identical to what the lock pins (the
    /// same contract the GPQA and MMLU-Pro pool tests guard).
    #[test]
    fn embedded_bundle_matches_the_lock_pin() {
        use benchmark_qa_build::lock::QaLock;
        use benchmark_qa_build::verify::sha256_hex;

        const LOCK: &str = include_str!("../../../qa.lock.yaml");
        let lock = QaLock::parse(LOCK).expect("the committed qa.lock.yaml parses");
        let entry = lock.datasets.get("aime").expect("the lock pins aime");
        let pin = &entry.staged["jsonl"];
        assert_eq!(pin.path, "aime.jsonl");
        let embedded = QaBundle::get(POOL_FILE).expect("the embedded AIME JSONL");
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
        let first = aime_questions().as_ptr();
        let second = aime_questions().as_ptr();
        assert_eq!(first, second, "aime_questions() parses the pool once");
    }

    // =========================================================================
    // Prompt builder — zero-shot CoT, integer answer format.
    // =========================================================================

    /// The zero-shot prompt's exact shape with synthetic inputs: the CoT
    /// instruction naming the single-integer 0–999 `Answer: N` format, the
    /// problem statement verbatim after a blank line, no choices, no
    /// completion marker, no exemplars — and deterministic.
    #[test]
    fn aime_prompt_exact_golden() {
        let q = fixture("2025-i01", "2025", AimePart::AimeI, 1, &[463]);
        let prompt = build_aime_prompt(&q);
        let expected = "Answer the following mathematics problem. Think \
through the problem step by step, then give your answer as a single integer \
between 0 and 999 on the final line in the form \"Answer: N\".\n\n\
What is the value of X?";
        assert_eq!(prompt, expected, "0-shot golden");
        assert_eq!(prompt, build_aime_prompt(&q), "deterministic");
    }

    /// The prompt is zero-shot: no exemplar header, no example answers — the
    /// MMLU few-shot preamble never appears — and the dispatch surface routes
    /// the Aime variant to this builder with an empty exemplar slice.
    #[test]
    fn aime_prompt_is_zero_shot_with_no_exemplars() {
        let q = fixture("2022-ii08", "2022", AimePart::AimeII, 8, &[80, 81]);
        let prompt = build_aime_prompt(&q);
        assert!(
            !prompt.contains("with answers"),
            "no few-shot exemplar header"
        );
        // The instruction and the final-answer format the grader parses.
        assert!(prompt.contains("step by step"));
        assert!(prompt.contains("Answer: N"));
        assert!(prompt.contains("single integer"));
        assert!(prompt.contains("between 0 and 999"));
        // The dispatch surface's Aime arm is this builder, zero-shot.
        let item = crate::QaItem::Aime(q.clone());
        assert_eq!(crate::qa_build_prompt(&item, 0, &[]), prompt);
    }

    /// The prompt carries the problem statement verbatim on the REAL pool:
    /// LaTeX as-is (a raw-backslash problem and an `[asy]` figure row), the
    /// problem ending the prompt (nothing appended after it).
    #[test]
    fn aime_prompt_carries_the_real_problem_verbatim() {
        let pool = aime_questions();
        for id in ["1983-01", "1983-04", "2022-ii08", "2024-i05"] {
            let q = pool
                .iter()
                .find(|q| q.id == id)
                .expect("{id} is in the pool");
            let prompt = build_aime_prompt(q);
            assert!(
                prompt.ends_with(&q.problem),
                "{id}: the prompt ends with the problem verbatim"
            );
            assert!(
                prompt.contains(&q.problem),
                "{id}: the problem is embedded verbatim"
            );
        }
        // The [asy] figure row keeps its figure code inside the prompt.
        let asy = pool
            .iter()
            .find(|q| q.problem.contains("[asy]"))
            .expect("an [asy] row is in the pool");
        assert!(build_aime_prompt(asy).contains("[asy]"));
    }

    // =========================================================================
    // Integer grading — the dispatch surface's Aime arm.
    // =========================================================================

    /// Grading glue: the integer family through [`crate::grade`]. The frozen
    /// parser cases (Task 2) exercised through the dispatch surface:
    /// `\boxed{463}`, "The answer is 463", leading zeros `\boxed{0463}` →
    /// 463, out-of-range rejection (never clamped), `\boxed{1234}` →
    /// unparseable without fall-through, and unparseable replies → wrong.
    #[test]
    fn aime_grading_is_the_integer_family() {
        use crate::{grade, QaExpected, QaGrade, QaItem, QaParsed};

        // Singleton accepted set {463}.
        let correct = QaItem::Aime(fixture("t-01", "2025", AimePart::AimeI, 1, &[463]));
        for reply in [
            r"\boxed{463}",
            "The answer is 463",
            r"\boxed{0463}",
            "Reasoning first.\nThe answer is 463.",
            "Answer: 463",
        ] {
            assert_eq!(
                grade(&correct, reply),
                QaGrade::Correct {
                    parsed: QaParsed::Integer(463),
                    expected: QaExpected::Integer(463),
                },
                "`{reply}` grades correct"
            );
        }

        // Parses but not accepted: wrong, verdict carries both values.
        let wrong_item = QaItem::Aime(fixture("t-02", "2025", AimePart::AimeI, 2, &[463]));
        assert_eq!(
            grade(&wrong_item, "The answer is 462"),
            QaGrade::Wrong {
                parsed: QaParsed::Integer(462),
                expected: QaExpected::Integer(463),
            }
        );

        // Out-of-range values are unparseable (→ wrong downstream), never
        // clamped; `\boxed{1234}` is a committed answer: no fall-through to
        // a later marker or line.
        for reply in [
            r"\boxed{1234}",
            "The answer is 1234",
            "The value is 1000.",
            r"\boxed{1000} but the answer is 5",
        ] {
            let item = QaItem::Aime(fixture("t-03", "2025", AimePart::AimeI, 3, &[463]));
            assert_eq!(
                grade(&item, reply),
                QaGrade::Unparseable {
                    expected: QaExpected::Integer(463),
                },
                "`{reply}` is unparseable, never clamped"
            );
        }

        // No parseable integer: unparseable (counted wrong downstream).
        for reply in ["I do not know.", "", "   \n  \n"] {
            let item = QaItem::Aime(fixture("t-04", "2025", AimePart::AimeI, 4, &[463]));
            assert_eq!(
                grade(&item, reply),
                QaGrade::Unparseable {
                    expected: QaExpected::Integer(463),
                },
                "`{reply}` is unparseable"
            );
        }
    }

    /// The multi-answer acceptance through the dispatch surface: the real
    /// 2022 AIME II #8 row accepts BOTH 80 and 81 (set membership); the
    /// verdict names the first accepted answer (upstream order preserved);
    /// 82 is wrong. Graded against the REAL pool row, not a fixture.
    #[test]
    fn aime_grading_multi_answer_accepts_both_on_the_real_row() {
        use crate::{grade, QaExpected, QaGrade, QaItem, QaParsed};

        let row = aime_questions()
            .iter()
            .find(|q| q.id == "2022-ii08")
            .expect("2022-ii08 is in the pool");
        let item = QaItem::Aime(row.clone());
        let expected = QaExpected::Integer(80);
        for reply in ["Answer: 80", "The answer is 81", r"\boxed{80}"] {
            let parsed = crate::parse_integer_answer(reply).unwrap();
            assert_eq!(
                grade(&item, reply),
                QaGrade::Correct {
                    parsed: QaParsed::Integer(parsed),
                    expected,
                },
                "`{reply}` grades correct — 80 and 81 are both accepted"
            );
        }
        assert_eq!(
            grade(&item, "Answer: 82"),
            QaGrade::Wrong {
                parsed: QaParsed::Integer(82),
                expected,
            }
        );
    }

    /// The dispatch surface's pool accessors (`QaPoolItem` on `QaItem`) read
    /// through the Aime variant: id and year group.
    #[test]
    fn qa_item_aime_variant_exposes_id_and_year_group() {
        use crate::QaPoolItem;
        let item = crate::QaItem::Aime(fixture(
            "1983-01",
            "1983",
            AimePart::SingleSitting,
            1,
            &[60],
        ));
        assert_eq!(item.id(), "1983-01");
        assert_eq!(item.group(), "1983");
        // The real pool's first row is the same identity.
        let first = &aime_questions()[0];
        assert_eq!(first.id, "1983-01");
        assert_eq!(first.year, "1983");
        assert_eq!(first.part, AimePart::SingleSitting);
        let real = crate::QaItem::Aime(first.clone());
        assert_eq!(real.id(), "1983-01");
        assert_eq!(real.group(), "1983");
    }
}
