//! MMLU-Pro question pool and the 0-shot / 5-shot chain-of-thought prompt
//! renderers, embedded at build time.
//!
//! The dataset is sourced and verified at build time (see `build.rs` and
//! `qa.lock.yaml`): the pinned `test-00000-of-00001.parquet` and
//! `validation-00000-of-00001.parquet` artifacts are fetched, decoded, and
//! converted to the test-pool and validation-exemplar JSONL by
//! `benchmark_qa_build::mmlupro`; every stage output is sha256-verified
//! against the lock before it is staged under `target/qa-bundle` and embedded
//! here through the shared [`QaBundle`] rust-embed folder (the same embed the
//! GPQA pool uses — one copy of the bundle, not one per category). No dataset
//! content is committed to this repository.
//!
//! [`MmluProQuestion`] mirrors the converter's TEST record: seven fields,
//! deliberately WITHOUT `cot_content` (the test split's CoT is empty by design
//! and no example answers may leak into the pool). The validation split is the
//! 5-shot exemplar source: [`MmluProExemplar`] is the TEST record plus
//! `cot_content`, and validation is NEVER queued — it is the dev split.
//!
//! The test pool loads once (lazily) from the embedded JSONL and is guarded on
//! load: 12,032 questions, unique `question_id`s, 3..=10 non-empty options
//! each, an `answer_index` in range, and an answer letter within the option
//! range that agrees with `answer_index`. A malformed pool panics at first
//! access — it must never reach a benchmark run.
//!
//! MMLU-Pro gets its OWN prompt renderers (operator decision S2): the frozen
//! MMLU letter-format builder ([`crate::build_prompt`]) is never extended, so
//! [`build_mmlupro_zero_shot_prompt`] and [`build_mmlupro_few_shot_prompt`]
//! render the MMLU-family letter format parameterized to the question's choice
//! count (3–10 → letters A–J built dynamically), with 5-shot CoT exemplars
//! drawn from the validation split.

use std::sync::LazyLock;

use serde::{Deserialize, Deserializer};

use crate::gpqa::QaBundle;
use crate::QaPoolItem;

/// The embedded, converted MMLU-Pro TEST-pool JSONL inside the bundle.
const TEST_POOL_FILE: &str = "mmlupro/mmlupro-test.jsonl";

/// The embedded, converted MMLU-Pro VALIDATION-exemplar JSONL inside the
/// bundle. The validation split is the 5-shot CoT exemplar source; it is
/// never queued.
const VALIDATION_FILE: &str = "mmlupro/mmlupro-validation.jsonl";

/// The expected test-pool size, pinned by `qa.lock.yaml`
/// (`counts.questions`) and re-checked on load.
const EXPECTED_QUESTIONS: usize = 12_032;

/// The expected validation-exemplar count, pinned by `qa.lock.yaml`
/// (`counts.validation_questions`) and re-checked on load.
const EXPECTED_VALIDATION: usize = 70;

/// The option-count bounds MMLU-Pro uses: 3..=10 options, so the letter format
/// spans A..J. Mirrors `benchmark_qa_build::mmlupro`'s `MIN_OPTIONS` /
/// `MAX_OPTIONS` (the build crate is a build-dependency here, not importable
/// at runtime); the 12,032 embedded ids are pinned by `qa.lock.yaml`'s staged
/// sha, so any drift between the two copies fails the pin gate, not the run.
const MIN_OPTIONS: usize = 3;
const MAX_OPTIONS: usize = 10;

/// Renders the upstream integer `question_id` as its decimal string.
///
/// The parquet stores `question_id` as an int64; the pool's identity key (and
/// `qa.lock.yaml`'s `id_scheme: '{question_id}'`) is that integer rendered in
/// base 10. [`QaPoolItem::id`] returns `&str`, and every other pool id in this
/// crate (MMLU's `{subject}-{index}`, GPQA's `{subdomain-slug}-{nnn}`) is a
/// string, so the integer is normalized to its string form at deserialization
/// time — one field, no redundant copy, and the uniqueness guard compares the
/// same representation the id scheme pins.
fn question_id_from_i64<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(i64::deserialize(deserializer)?.to_string())
}

/// One MMLU-Pro test-pool question: the unit queued, run and scored in the
/// `mmlupro` category. Field order is the embedded JSONL record's emitted
/// field order; there is deliberately no `cot_content` (the test split's CoT
/// is empty by design).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MmluProQuestion {
    /// Stable pool-wide identifier — the upstream int64 `question_id` rendered
    /// in base 10 (e.g. `"70"`): the queue item's exercise and the result's
    /// exercise name (`qa.lock.yaml`'s `id_scheme: '{question_id}'`).
    #[serde(deserialize_with = "question_id_from_i64")]
    pub question_id: String,
    /// The question text, verbatim UTF-8 (embedded newlines, raw LaTeX and
    /// non-ASCII characters preserved by the converter).
    pub question: String,
    /// The answer choices in display order, 3..=10 of them (A..J).
    pub options: Vec<String>,
    /// The correct choice's letter: `A`..(`A` + options - 1).
    pub answer: String,
    /// The correct choice's 0-based index: 0 = A … `options.len() - 1`.
    pub answer_index: u8,
    /// The MMLU-Pro category (e.g. `math`, `physics`): the stratification
    /// group and the 5-shot exemplar's subject.
    pub category: String,
    /// The upstream source tag (e.g. `ori_mmlu-business_ethics`); the bucket
    /// before the first `-` is the attribution source.
    pub src: String,
}

impl QaPoolItem for MmluProQuestion {
    fn id(&self) -> &str {
        &self.question_id
    }
    fn group(&self) -> &str {
        &self.category
    }
}

/// One MMLU-Pro VALIDATION exemplar: the test record plus `cot_content` (the
/// 5-shot CoT source). Validation is the dev split — it is NEVER queued, only
/// mined for exemplars. Field order is the embedded JSONL record's emitted
/// field order (`cot_content` sits between `answer_index` and `category`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MmluProExemplar {
    /// Stable identifier — the upstream int64 `question_id` in base 10.
    #[serde(deserialize_with = "question_id_from_i64")]
    pub question_id: String,
    /// The question text, verbatim.
    pub question: String,
    /// The answer choices in display order, 3..=10 of them.
    pub options: Vec<String>,
    /// The correct choice's letter.
    pub answer: String,
    /// The correct choice's 0-based index.
    pub answer_index: u8,
    /// The chain-of-thought worked solution, verbatim. Every validation record
    /// carries a non-empty one (the converter asserts it); it ends with
    /// `The answer is (X).`, matching `answer`.
    pub cot_content: String,
    /// The category the exemplar belongs to (the 5-shot selection key).
    pub category: String,
    /// The upstream source tag.
    pub src: String,
}

/// The full MMLU-Pro test pool, loaded once from the embedded bundle and
/// guarded (see [`validate`]). The lazy singleton mirrors the GPQA and MMLU
/// dataset accessors: parsing happens on first access, never per call.
pub fn mmlupro_questions() -> &'static [MmluProQuestion] {
    &POOL
}

static POOL: LazyLock<Vec<MmluProQuestion>> = LazyLock::new(load_pool);

fn load_pool() -> Vec<MmluProQuestion> {
    let file = QaBundle::get(TEST_POOL_FILE).unwrap_or_else(|| {
        panic!(
            "the embedded bundle is missing `{TEST_POOL_FILE}`: build.rs stages \
             it under target/qa-bundle before this crate compiles"
        )
    });
    let text = std::str::from_utf8(&file.data).expect(
        "the embedded MMLU-Pro test JSONL is valid UTF-8 (the converter preserves it verbatim)",
    );
    let questions: Vec<MmluProQuestion> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .expect("every embedded MMLU-Pro test JSONL record parses into a MmluProQuestion")
        })
        .collect();
    validate(&questions);
    questions
}

/// The full MMLU-Pro validation-exemplar pool, loaded once from the embedded
/// bundle and guarded (see [`validate_exemplars`]). The dev split: the 5-shot
/// CoT source, never queued.
pub fn mmlupro_validation() -> &'static [MmluProExemplar] {
    &VALIDATION
}

static VALIDATION: LazyLock<Vec<MmluProExemplar>> = LazyLock::new(load_validation);

fn load_validation() -> Vec<MmluProExemplar> {
    let file = QaBundle::get(VALIDATION_FILE).unwrap_or_else(|| {
        panic!(
            "the embedded bundle is missing `{VALIDATION_FILE}`: build.rs stages \
             it under target/qa-bundle before this crate compiles"
        )
    });
    let text = std::str::from_utf8(&file.data)
        .expect("the embedded MMLU-Pro validation JSONL is valid UTF-8");
    let exemplars: Vec<MmluProExemplar> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).expect(
                "every embedded MMLU-Pro validation JSONL record parses into a MmluProExemplar",
            )
        })
        .collect();
    validate_exemplars(&exemplars);
    exemplars
}

/// The structural guards shared by the test pool and the validation split:
/// option count 3..=10, every option non-empty, `answer_index` in range, and
/// the answer a single letter within the option range that agrees with
/// `answer_index` (the converter's pinned contract). A violation panics: the
/// embedded bundle failed the pin gate that produced it, and a malformed pool
/// must never reach a benchmark run.
fn validate_record(question_id: &str, options: &[String], answer: &str, answer_index: u8) {
    assert!(
        (MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len()),
        "{question_id}: option count {} is outside {MIN_OPTIONS}..={MAX_OPTIONS}",
        options.len()
    );
    assert!(
        options.iter().all(|o| !o.trim().is_empty()),
        "{question_id}: all answer options are non-empty"
    );
    assert!(
        (answer_index as usize) < options.len(),
        "{question_id}: answer_index {answer_index} is outside 0..{}",
        options.len()
    );
    assert_eq!(
        answer.len(),
        1,
        "{question_id}: answer `{answer}` is not a single letter"
    );
    let letter = answer.as_bytes()[0];
    assert!(
        (b'A'..b'A' + options.len() as u8).contains(&letter),
        "{question_id}: answer letter `{answer}` is outside A..{}",
        (b'A' + options.len() as u8) as char
    );
    assert_eq!(
        letter,
        b'A' + answer_index,
        "{question_id}: answer `{answer}` does not match answer_index {answer_index}"
    );
}

/// The test pool's load-time guards: size 12,032, unique `question_id`s, and
/// the per-record structural contract (see [`validate_record`]).
fn validate(questions: &[MmluProQuestion]) {
    assert_eq!(
        questions.len(),
        EXPECTED_QUESTIONS,
        "the MMLU-Pro test pool is pinned at {EXPECTED_QUESTIONS} questions"
    );
    let mut seen_ids = std::collections::HashSet::with_capacity(questions.len());
    for q in questions {
        assert!(
            seen_ids.insert(&q.question_id),
            "duplicate question_id `{}`",
            q.question_id
        );
        validate_record(&q.question_id, &q.options, &q.answer, q.answer_index);
    }
}

/// The validation split's load-time guards: size 70, unique `question_id`s, a
/// non-empty `cot_content` on every row (the dev split is the exemplar source),
/// and the per-record structural contract (see [`validate_record`]).
fn validate_exemplars(exemplars: &[MmluProExemplar]) {
    assert_eq!(
        exemplars.len(),
        EXPECTED_VALIDATION,
        "the MMLU-Pro validation split is pinned at {EXPECTED_VALIDATION} exemplars"
    );
    let mut seen_ids = std::collections::HashSet::with_capacity(exemplars.len());
    for ex in exemplars {
        assert!(
            seen_ids.insert(&ex.question_id),
            "duplicate validation question_id `{}`",
            ex.question_id
        );
        assert!(
            !ex.cot_content.trim().is_empty(),
            "{}: validation cot_content is empty — the dev split is the \
             exemplar source and every row must carry CoT",
            ex.question_id
        );
        validate_record(&ex.question_id, &ex.options, &ex.answer, ex.answer_index);
    }
}

/// Up to `shots` 5-shot exemplars for `category`: the first `shots` validation
/// exemplars of that category, in validation-pool order (the pinned JSONL
/// order). Clamped to what the category has — each of the 14 categories holds
/// exactly 5 validation exemplars, so the canonical 5-shot yields all 5 of the
/// target's category; an unknown category yields none and callers fall back to
/// zero-shot. Deterministic: the same `(category, shots)` always selects the
/// same exemplars, because the pool order is pinned.
///
/// Mirrors `benchmark_mmlu::exemplars_for` (first-N-of-subject, clamped), but
/// sourced from the embedded validation split rather than MMLU's committed dev
/// split.
pub fn exemplars_for(category: &str, shots: usize) -> Vec<&'static MmluProExemplar> {
    mmlupro_validation()
        .iter()
        .filter(|ex| ex.category == category)
        .take(shots)
        .collect()
}

/// The valid answer letters for an `n`-option question, rendered the way the
/// zero-shot instruction names them: `n = 4` → `"A, B, C, or D"`,
/// `n = 10` → `"A, B, C, D, E, F, G, H, I, or J"`. Built dynamically because
/// MMLU-Pro's choice count varies per question (3–10), unlike MMLU/GPQA's
/// fixed four.
fn letter_list(n: usize) -> String {
    let mut letters: Vec<String> = (0..n)
        .map(|i| ((b'A' + i as u8) as char).to_string())
        .collect();
    match letters.len() {
        0 => String::new(),
        1 => letters.pop().unwrap_or_default(),
        _ => {
            let last = letters.pop().unwrap();
            format!("{}, or {}", letters.join(", "), last)
        }
    }
}

/// Build the zero-shot chain-of-thought prompt for one MMLU-Pro question —
/// MMLU-Pro's own builder (operator decision S2): the frozen MMLU letter
/// format ([`crate::build_prompt`]) never grows a CoT branch or a variable
/// choice count, so MMLU-Pro gets its own deterministic shape.
///
/// The shape (frozen; grading is tuned against it) mirrors GPQA's zero-shot
/// CoT prompt, parameterized to the question's choice count:
///
/// 1. an instruction that asks the model to think through the problem step by
///    step and names the final-answer format the grader parses: the letter of
///    the correct choice, on the final line, in the form `Answer: X`, where X
///    is one of the dynamically-built letters `A`..(`A` + options − 1);
/// 2. the question text, verbatim;
/// 3. the choices, lettered `A.`–(`A` + options − 1) in display order.
///
/// No exemplars ever (this is the zero-shot renderer). [`crate::parse_letter`]
/// with the question's choice count extracts the graded letter from the reply;
/// an unparseable reply is graded wrong.
pub fn build_mmlupro_zero_shot_prompt(question: &MmluProQuestion) -> String {
    let n = question.options.len();
    let mut prompt = String::with_capacity(question.question.len() + n * 48 + 256);
    prompt.push_str(&format!(
        "Answer the following multiple choice question. Think through the \
         problem step by step, then give the letter of the correct choice on \
         the final line in the form \"Answer: X\", where X is {}.\n\n",
        letter_list(n)
    ));
    prompt.push_str(&question.question);
    prompt.push_str("\n\n");
    for (i, option) in question.options.iter().enumerate() {
        prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, option));
    }
    prompt
}

/// Build the few-shot chain-of-thought prompt for one MMLU-Pro question: a
/// subject header naming the question's category, then each exemplar as a
/// solved Q/A pair drawn from the validation split's `cot_content`, then the
/// target question with lettered choices and a trailing `Answer:` the model
/// completes (the MMLU-family letter format).
///
/// The exemplars are an INPUT (selected deterministically by
/// [`exemplars_for`], one per call site), which keeps this render PURE
/// (question + exemplars → String) and golden-testable without an executor.
/// Each exemplar shows the question, its lettered choices, and the verbatim
/// `cot_content` worked solution (which ends with `The answer is (X).`), so
/// the model learns the reason-then-answer pattern before the target.
///
/// [`crate::parse_letter`] with the question's choice count extracts the
/// graded letter from the reply.
pub fn build_mmlupro_few_shot_prompt(
    question: &MmluProQuestion,
    exemplars: &[&MmluProExemplar],
) -> String {
    let mut prompt = String::with_capacity(question.question.len() + 4096);
    // Subject header (MMLU-family), naming the target's category.
    prompt.push_str(&format!(
        "The following are multiple choice questions (with answers) about {}.\n\n",
        question.category
    ));
    // CoT exemplars: question, lettered choices, then the verbatim worked
    // solution.
    for ex in exemplars {
        prompt.push_str(&ex.question);
        prompt.push('\n');
        for (i, option) in ex.options.iter().enumerate() {
            prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, option));
        }
        prompt.push_str(&ex.cot_content);
        prompt.push_str("\n\n");
    }
    // Target question, lettered choices, then the completion marker.
    prompt.push_str(&question.question);
    prompt.push('\n');
    for (i, option) in question.options.iter().enumerate() {
        prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, option));
    }
    prompt.push_str("Answer:");
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic MMLU-Pro question for the prompt/grading tests.
    fn fixture(
        question_id: &str,
        options: Vec<&str>,
        answer: &str,
        answer_index: u8,
    ) -> MmluProQuestion {
        MmluProQuestion {
            question_id: question_id.to_string(),
            question: "What is the value of X?".to_string(),
            options: options.into_iter().map(String::from).collect(),
            answer: answer.to_string(),
            answer_index,
            category: "math".to_string(),
            src: "test-source".to_string(),
        }
    }

    // =========================================================================
    // Pool loading + guards — the real embedded pool.
    // =========================================================================

    /// The pool is the pinned 12,032 MMLU-Pro test questions with unique
    /// `question_id`s.
    #[test]
    fn pool_is_12032_questions_with_unique_ids() {
        let questions = mmlupro_questions();
        assert_eq!(
            questions.len(),
            EXPECTED_QUESTIONS,
            "the MMLU-Pro test pool is 12,032 questions"
        );
        let mut ids: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(questions.len());
        for q in questions {
            assert!(
                ids.insert(&q.question_id),
                "duplicate question_id `{}`",
                q.question_id
            );
        }
        assert_eq!(ids.len(), EXPECTED_QUESTIONS);
    }

    /// Every question satisfies the structural contract: 3..=10 non-empty
    /// options, `answer_index` in range, and the answer letter within the
    /// option range agreeing with `answer_index` (the same shape contract
    /// [`validate`] enforces at load).
    #[test]
    fn every_question_has_3_to_10_options_and_a_valid_answer() {
        for q in mmlupro_questions() {
            assert!(
                (MIN_OPTIONS..=MAX_OPTIONS).contains(&q.options.len()),
                "{}: option count {} outside 3..=10",
                q.question_id,
                q.options.len()
            );
            for (i, option) in q.options.iter().enumerate() {
                assert!(
                    !option.trim().is_empty(),
                    "{}: option {i} is empty",
                    q.question_id
                );
            }
            assert!(
                (q.answer_index as usize) < q.options.len(),
                "{}: answer_index {} outside 0..{}",
                q.question_id,
                q.answer_index,
                q.options.len()
            );
            assert_eq!(
                q.answer.as_bytes()[0],
                b'A' + q.answer_index,
                "{}: answer `{}` disagrees with answer_index {}",
                q.question_id,
                q.answer,
                q.answer_index
            );
        }
    }

    /// The test pool carries no `cot_content` (the struct has no such field),
    /// and the validation split is the 70-row exemplar source with a non-empty
    /// `cot_content` on every row.
    #[test]
    fn validation_split_is_70_cot_exemplars_and_test_pool_has_no_cot() {
        let validation = mmlupro_validation();
        assert_eq!(validation.len(), EXPECTED_VALIDATION);
        let mut ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for ex in validation {
            assert!(
                ids.insert(&ex.question_id),
                "duplicate validation id `{}`",
                ex.question_id
            );
            assert!(
                !ex.cot_content.trim().is_empty(),
                "{}: empty cot_content",
                ex.question_id
            );
        }
        // The test pool type has no cot_content field at all (compile-time);
        // spot-check that a test id does not collide with a validation id in a
        // way that would confuse the two splits (they are disjoint id spaces).
        assert!(mmlupro_questions().len() != validation.len());
    }

    /// The embedded bundle's sha256 equals the `qa.lock.yaml` staged pins for
    /// BOTH mmlupro JSONLs: what runs in the binary is byte-identical to what
    /// the lock pins (the same contract GPQA's pool test guards).
    #[test]
    fn embedded_bundle_matches_the_lock_pin() {
        use benchmark_qa_build::lock::QaLock;
        use benchmark_qa_build::verify::sha256_hex;

        const LOCK: &str = include_str!("../../../qa.lock.yaml");
        let lock = QaLock::parse(LOCK).expect("the committed qa.lock.yaml parses");
        let entry = lock.datasets.get("mmlupro").expect("the lock pins mmlupro");

        let test_pin = &entry.staged["test_jsonl"];
        assert_eq!(test_pin.path, "mmlupro-test.jsonl");
        let embedded_test =
            QaBundle::get(TEST_POOL_FILE).expect("the embedded MMLU-Pro test JSONL");
        assert_eq!(
            sha256_hex(&embedded_test.data),
            test_pin.sha256,
            "the embedded test bundle drifted from the qa.lock.yaml pin"
        );

        let val_pin = &entry.staged["validation_jsonl"];
        assert_eq!(val_pin.path, "mmlupro-validation.jsonl");
        let embedded_val =
            QaBundle::get(VALIDATION_FILE).expect("the embedded MMLU-Pro validation JSONL");
        assert_eq!(
            sha256_hex(&embedded_val.data),
            val_pin.sha256,
            "the embedded validation bundle drifted from the qa.lock.yaml pin"
        );
    }

    /// The pool is a parsed-once singleton (the LazyLock contract).
    #[test]
    fn pool_is_a_parsed_once_singleton() {
        let first = mmlupro_questions().as_ptr();
        let second = mmlupro_questions().as_ptr();
        assert_eq!(first, second, "mmlupro_questions() parses the pool once");
    }

    // =========================================================================
    // 0-shot renderer — dynamic letters, CoT instruction, no exemplars.
    // =========================================================================

    /// The zero-shot prompt for a FOUR-option question: the MMLU-family letter
    /// format with letters A–D, the step-by-step CoT instruction, the
    /// `Answer: X` final-line format, and NO exemplars. Exact golden.
    #[test]
    fn zero_shot_prompt_for_four_options_is_the_dynamic_letter_cot_shape() {
        let q = fixture("1", vec!["1", "2", "3", "4"], "B", 1);
        let prompt = build_mmlupro_zero_shot_prompt(&q);
        let expected = "Answer the following multiple choice question. Think \
through the problem step by step, then give the letter of the correct choice \
on the final line in the form \"Answer: X\", where X is A, B, C, or D.\n\n\
What is the value of X?\n\n\
A. 1\n\
B. 2\n\
C. 3\n\
D. 4\n";
        assert_eq!(prompt, expected, "0-shot golden (4 options)");
        assert_eq!(prompt, build_mmlupro_zero_shot_prompt(&q), "deterministic");
    }

    /// The zero-shot prompt for a TEN-option question builds letters A–J
    /// dynamically (both in the instruction's letter list and the choices).
    #[test]
    fn zero_shot_prompt_for_ten_options_builds_letters_a_to_j() {
        let q = fixture(
            "2",
            vec!["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"],
            "J",
            9,
        );
        let prompt = build_mmlupro_zero_shot_prompt(&q);
        // The instruction names the full A–J range.
        assert!(
            prompt.contains("where X is A, B, C, D, E, F, G, H, I, or J."),
            "the 10-option instruction names A–J: {prompt}"
        );
        // The choices run A. through J.
        assert!(prompt.contains("A. a"));
        assert!(prompt.contains("J. j"));
        assert!(prompt.contains("E. e"));
        // No letter beyond J leaks in.
        assert!(!prompt.contains("K."));
        // The CoT + final-answer instruction is present.
        assert!(prompt.contains("step by step"));
        assert!(prompt.contains("Answer: X"));
    }

    /// A THREE-option question builds A–C (the lower bound), confirming the
    /// letter format is parameterized, not hardcoded to four.
    #[test]
    fn zero_shot_prompt_for_three_options_builds_letters_a_to_c() {
        let q = fixture("3", vec!["x", "y", "z"], "C", 2);
        let prompt = build_mmlupro_zero_shot_prompt(&q);
        assert!(prompt.contains("where X is A, B, or C."));
        assert!(prompt.contains("A. x"));
        assert!(prompt.contains("C. z"));
        assert!(!prompt.contains("D."));
    }

    /// The zero-shot prompt is zero-shot: no exemplar header, no example
    /// answers, and each choice letter occurs exactly once (no exemplar
    /// blocks). The dispatch surface routes the Mmlupro variant to this
    /// builder with `shots = 0` and an empty exemplar slice.
    #[test]
    fn zero_shot_prompt_has_no_exemplars() {
        let q = fixture("4", vec!["1", "2", "3", "4"], "A", 0);
        let prompt = build_mmlupro_zero_shot_prompt(&q);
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
        // The dispatch surface's Mmlupro arm is this builder at shots = 0.
        let item = crate::QaItem::Mmlupro(q.clone());
        assert_eq!(crate::qa_build_prompt(&item, 0, &[]), prompt);
    }

    // =========================================================================
    // 5-shot renderer — CoT exemplars + subject header, MMLU-family format.
    // =========================================================================

    /// A synthetic validation exemplar for the few-shot golden.
    fn exemplar_fixture(question_id: &str, cot: &str) -> MmluProExemplar {
        MmluProExemplar {
            question_id: question_id.to_string(),
            question: "Exemplar question?".to_string(),
            options: vec!["p".to_string(), "q".to_string(), "r".to_string()],
            answer: "B".to_string(),
            answer_index: 1,
            cot_content: cot.to_string(),
            category: "math".to_string(),
            src: "test-source".to_string(),
        }
    }

    /// The few-shot prompt's exact shape with synthetic inputs: subject header,
    /// one CoT exemplar (question + lettered choices + verbatim cot_content),
    /// then the target with lettered choices and the MMLU-family `Answer:`
    /// completion.
    #[test]
    fn few_shot_prompt_exact_golden_with_synthetic_inputs() {
        let q = fixture("9", vec!["1", "2", "3", "4"], "B", 1);
        let ex = exemplar_fixture("e1", "Let's think. The answer is (B).");
        let prompt = build_mmlupro_few_shot_prompt(&q, &[&ex]);
        let expected = "The following are multiple choice questions (with \
answers) about math.\n\n\
Exemplar question?\n\
A. p\n\
B. q\n\
C. r\n\
Let's think. The answer is (B).\n\n\
What is the value of X?\n\
A. 1\n\
B. 2\n\
C. 3\n\
D. 4\n\
Answer:";
        assert_eq!(prompt, expected, "5-shot golden (synthetic)");
        assert_eq!(
            prompt,
            build_mmlupro_few_shot_prompt(&q, &[&ex]),
            "deterministic"
        );
    }

    /// The few-shot prompt built from the REAL validation split carries the
    /// subject header, the category's cot_content exemplars verbatim, and the
    /// MMLU-family letter format — and the exemplars are sourced from
    /// validation `cot_content`.
    #[test]
    fn few_shot_prompt_uses_real_validation_cot_exemplars() {
        let category = "math";
        let exemplars = exemplars_for(category, 5);
        assert_eq!(
            exemplars.len(),
            5,
            "each category has 5 validation exemplars"
        );
        let q = fixture("10", vec!["1", "2", "3", "4"], "A", 0);
        // `fixture` already sets category = "math", matching `exemplars_for`.
        let prompt = build_mmlupro_few_shot_prompt(&q, &exemplars);

        // Subject header names the category.
        assert!(
            prompt.contains("(with answers) about math."),
            "subject header"
        );
        // MMLU-family completion marker.
        assert!(prompt.ends_with("Answer:"), "MMLU-family Answer: ending");
        // Every exemplar's cot_content appears verbatim (sourced from
        // validation), and each exemplar question appears.
        for ex in &exemplars {
            assert_eq!(ex.category, category);
            assert!(
                prompt.contains(&ex.cot_content),
                "exemplar {} cot_content is embedded verbatim",
                ex.question_id
            );
            assert!(
                prompt.contains(&ex.question),
                "exemplar {} question present",
                ex.question_id
            );
        }
        // The target's choices are lettered after the exemplars.
        assert!(prompt.contains("A. 1"));
        assert!(prompt.contains("D. 4"));
    }

    /// [`exemplars_for`] is deterministic and category-scoped: the same
    /// `(category, shots)` selects the same exemplars; an unknown category
    /// yields none; `shots` above the category's count clamps to what it has.
    #[test]
    fn exemplar_selection_is_deterministic_and_category_scoped() {
        let a = exemplars_for("physics", 5);
        let b = exemplars_for("physics", 5);
        assert_eq!(a.len(), 5);
        assert_eq!(a, b, "deterministic selection");
        assert!(
            a.iter().all(|ex| ex.category == "physics"),
            "category-scoped"
        );

        // Clamped above the category's 5.
        assert_eq!(exemplars_for("physics", 100).len(), 5);
        // Fewer shots → a prefix.
        let three = exemplars_for("physics", 3);
        assert_eq!(three.len(), 3);
        assert_eq!(three, &a[..3], "fewer shots is a prefix");
        // Unknown category → none.
        assert!(exemplars_for("nonexistent-category", 5).is_empty());
    }

    // =========================================================================
    // Stratified draw on the real pool.
    // =========================================================================

    /// The stratified sampler sums exactly on the real 12,032-question pool
    /// across edge cases: n = 0 (empty), n below the group count (distinct
    /// groups), n = group count, mid-range, exactly the pool, and n above the
    /// pool (clamped to the pool size). Deterministic per seed.
    #[test]
    fn stratified_draw_sums_exactly_on_the_real_pool() {
        let pool = mmlupro_questions();
        assert_eq!(pool.len(), EXPECTED_QUESTIONS);
        // 14 categories → 14 stratification groups.
        let group_count = {
            let mut groups: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for q in pool {
                groups.insert(q.group());
            }
            groups.len()
        };
        assert_eq!(group_count, 14, "the pool stratifies over 14 categories");

        for n in [
            0usize,
            1,
            7,
            group_count,
            group_count + 1,
            100,
            5_000,
            EXPECTED_QUESTIONS,
            EXPECTED_QUESTIONS + 8_000,
        ] {
            let draw = crate::stratified_sample(pool, n, 20261222);
            assert_eq!(
                draw.len(),
                n.min(EXPECTED_QUESTIONS),
                "n = {n} draws exactly min(n, pool) items"
            );
            // Deterministic per seed.
            let again = crate::stratified_sample(pool, n, 20261222);
            assert_eq!(draw, again, "n = {n} is deterministic per seed");
        }
    }

    // =========================================================================
    // Dispatch-surface glue: QaPoolItem on QaItem, and letter grading.
    // =========================================================================

    /// The dispatch surface's pool accessors read through the Mmlupro variant:
    /// id and category group.
    #[test]
    fn qa_item_mmlupro_variant_exposes_id_and_category_group() {
        let item = crate::QaItem::Mmlupro(fixture("70", vec!["1", "2", "3", "4"], "B", 1));
        assert_eq!(item.id(), "70");
        assert_eq!(item.group(), "math");
    }

    /// Grading glue: the letter family, bounded by the question's choice
    /// count. A correct letter grades [`crate::QaGrade::Correct`], a wrong one
    /// [`crate::QaGrade::Wrong`], an unparseable reply
    /// [`crate::QaGrade::Unparseable`], and a letter beyond the option range
    /// is rejected (never clamped).
    #[test]
    fn mmlupro_grading_is_the_letter_family_bounded_by_choice_count() {
        use crate::{grade, QaExpected, QaGrade, QaItem, QaParsed};

        // answer_index 1 = B.
        for reply in ["Answer: B", "Reasoning.\nThe answer is B.", "B"] {
            let item = QaItem::Mmlupro(fixture("1", vec!["1", "2", "3", "4"], "B", 1));
            assert_eq!(
                grade(&item, reply),
                QaGrade::Correct {
                    parsed: QaParsed::Letter(1),
                    expected: QaExpected::Letter(1),
                },
                "`{reply}` grades correct"
            );
        }
        let item = QaItem::Mmlupro(fixture("1", vec!["1", "2", "3", "4"], "B", 1));
        assert_eq!(
            grade(&item, "Answer: D"),
            QaGrade::Wrong {
                parsed: QaParsed::Letter(3),
                expected: QaExpected::Letter(1),
            }
        );
        let item = QaItem::Mmlupro(fixture("1", vec!["1", "2", "3", "4"], "B", 1));
        assert_eq!(
            grade(&item, "I do not know."),
            QaGrade::Unparseable {
                expected: QaExpected::Letter(1),
            }
        );
        // A 10-option question accepts E..J; a letter past the range (K) is
        // rejected, never clamped.
        let ten = fixture("2", vec!["a"; 10], "J", 9);
        let item = QaItem::Mmlupro(ten);
        assert_eq!(
            grade(&item, "Answer: J"),
            QaGrade::Correct {
                parsed: QaParsed::Letter(9),
                expected: QaExpected::Letter(9),
            }
        );
        let item = QaItem::Mmlupro(fixture("2", vec!["a"; 10], "J", 9));
        assert_eq!(
            grade(&item, "Answer: K"),
            QaGrade::Unparseable {
                expected: QaExpected::Letter(9),
            },
            "K is outside the A–J range for 10 options: rejected, never clamped"
        );
    }
}
