//! MMLU (Measuring Massive Multitask Language Understanding) question pool,
//! sampling and grading, vendored as a library.
//!
//! The dataset is the frozen `cais/mmlu` release (MIT license, unchanged since
//! 2020). Unlike Exercism tracks, its content IS committed: see
//! `docs/adr/0001-commit-mmlu-dataset.md`. The committed JSONL is
//! load-bearing benchmark content — the hash verification test is the guard
//! against accidental edits.
//!
//! The question model ([`MmluQuestion`]) and the dataset loading (embedded
//! JSONL, pool accessors, few-shot exemplars) live in this crate:
//! [`dataset()`], [`test_questions()`], [`dev_questions()`],
//! [`exemplars_for()`]. The generic machinery — seeded RNG, stratified
//! sampler, answer-letter parser and the letter-format prompt builder — now
//! lives in `benchmark-qa` and is re-exported here unchanged, so every
//! existing path ([`SeededRng`], [`stratified_sample`], [`parse_answer`],
//! [`build_prompt`]) and every frozen behavior is preserved.

mod dataset;

pub use benchmark_qa::{
    build_prompt, parse_answer, parse_letter, stratified_sample, QaPoolItem, QaPromptItem,
    SeededRng,
};
pub use dataset::{dataset, dev_questions, exemplars_for, test_questions, MmluDataset};

use serde::{Deserialize, Serialize};

/// A single MMLU question: the unit queued, run and scored in the `mmlu`
/// category. One question → one queue item → one result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmluQuestion {
    /// Stable pool-wide identifier, `{subject}-{index}` (e.g.
    /// `college_biology-0042`). Used as the queue item's exercise value and
    /// in the result filename.
    pub id: String,
    /// Subject slug, e.g. `college_biology`. Carried in the queue item's
    /// `language` field so the dashboard can group by subject.
    pub subject: String,
    /// The question text.
    pub question: String,
    /// The four answer choices, in order (A, B, C, D).
    pub choices: [String; 4],
    /// The correct choice index: 0 = A … 3 = D.
    pub answer: u8,
}

impl MmluQuestion {
    /// The correct letter: `A`…`D`.
    pub fn answer_letter(&self) -> char {
        (b'A' + self.answer) as char
    }
}

/// The stratified sampler's view of an MMLU question: the pool identifier and
/// the subject it stratifies over.
impl QaPoolItem for MmluQuestion {
    fn id(&self) -> &str {
        &self.id
    }
    fn group(&self) -> &str {
        &self.subject
    }
}

/// The prompt builder's accessor surface for MMLU: the frozen letter format
/// itself lives in `benchmark_qa::build_prompt`.
impl QaPromptItem for MmluQuestion {
    fn question_text(&self) -> &str {
        &self.question
    }
    fn choices(&self) -> &[String] {
        &self.choices
    }
    fn answer_letter(&self) -> char {
        MmluQuestion::answer_letter(self)
    }
    fn subject_header(&self) -> &str {
        &self.subject
    }
}

/// The dispatch surface's MMLU item: this crate owns the mapping from its
/// dataset type onto `benchmark-qa`'s [`QaItem`] payload — `MmluItem` is
/// foreign here but `MmluQuestion` local, so the orphan rule puts the impl
/// in this crate (the same pattern as the `QaPoolItem`/`QaPromptItem` impls
/// above). The executor and the scheduler convert at the boundary.
impl From<&MmluQuestion> for benchmark_qa::MmluItem {
    fn from(q: &MmluQuestion) -> Self {
        benchmark_qa::MmluItem {
            id: q.id.clone(),
            subject: q.subject.clone(),
            question: q.question.clone(),
            choices: q.choices.to_vec(),
            answer: q.answer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(id: &str, subject: &str, answer: u8) -> MmluQuestion {
        MmluQuestion {
            id: id.to_string(),
            subject: subject.to_string(),
            question: format!("Question {id}?"),
            choices: ["a1".into(), "b2".into(), "c3".into(), "d4".into()],
            answer,
        }
    }

    #[test]
    fn answer_letter_maps_index() {
        assert_eq!(q("x-1", "s", 0).answer_letter(), 'A');
        assert_eq!(q("x-2", "s", 3).answer_letter(), 'D');
    }

    /// The dispatch-surface conversion mirrors every field (the executor and
    /// the scheduler build `QaItem`s through it).
    #[test]
    fn from_ref_converts_to_qa_mmlu_item() {
        let question = q("college_biology-0001", "college_biology", 2);
        let item: benchmark_qa::MmluItem = (&question).into();
        assert_eq!(item.id, question.id);
        assert_eq!(item.subject, question.subject);
        assert_eq!(item.question, question.question);
        assert_eq!(item.choices, question.choices.to_vec());
        assert_eq!(item.answer, question.answer);
        assert_eq!(item.answer_letter(), 'C');
        // The converted item carries the same prompt bytes.
        assert_eq!(
            benchmark_qa::build_prompt(&item, &[]),
            benchmark_qa::build_prompt(&question, &[])
        );
    }

    #[test]
    fn zero_shot_prompt_shape() {
        let question = q("college_biology-0001", "college_biology", 2);
        let prompt = build_prompt(&question, &[]);
        assert!(prompt.starts_with("Question college_biology-0001?"));
        assert!(prompt.contains("A. a1"));
        assert!(prompt.contains("D. d4"));
        assert!(prompt.ends_with("Answer:"));
        assert!(!prompt.contains("with answers"));
    }

    #[test]
    fn five_shot_prompt_includes_subject_header_and_exemplars() {
        let question = q("college_biology-0001", "college_biology", 2);
        let exemplars: Vec<MmluQuestion> = (0..5)
            .map(|i| q(&format!("college_biology-000{i}",), "college_biology", 1))
            .collect();
        let refs: Vec<&MmluQuestion> = exemplars.iter().collect();
        let prompt = build_prompt(&question, &refs);
        assert!(prompt.contains("with answers) about college_biology"));
        assert_eq!(prompt.matches("Answer: B").count(), 5);
        assert!(prompt.ends_with("Answer:"));
    }

    #[test]
    fn parse_answer_finds_letter_after_marker() {
        assert_eq!(parse_answer("The correct option is B."), None); // no "answer" marker, multi-char line
        assert_eq!(parse_answer("Answer: C"), Some(2));
        assert_eq!(parse_answer("blah\nAnswer: D\n"), Some(3));
        assert_eq!(parse_answer("The answer is (B) because..."), Some(1));
        // Last marker wins.
        assert_eq!(parse_answer("Answer: A ... wait, Answer: B"), Some(1));
    }

    #[test]
    fn parse_answer_falls_back_to_lone_letter() {
        assert_eq!(parse_answer("I think\n\nB\n"), Some(1));
        assert_eq!(parse_answer("(D)"), Some(3));
        assert_eq!(parse_answer("E"), None);
        assert_eq!(parse_answer("A and B"), None);
        assert_eq!(parse_answer(""), None);
    }

    /// Regression: the first MMLU run (world_religions-0126, expected D) had
    /// the model echo "D. Descends from heaven" and it was graded
    /// "unparseable reply, graded wrong". A letter-led choice must resolve.
    #[test]
    fn parse_answer_resolves_letter_led_choice() {
        // The exact raw reply from the run.
        assert_eq!(parse_answer("D. Descends from heaven"), Some(3));
        // Bare letter + delimiter, and the other delimiters models use.
        assert_eq!(parse_answer("D."), Some(3));
        assert_eq!(parse_answer("D) Descends from heaven"), Some(3));
        assert_eq!(parse_answer("D: Descends from heaven"), Some(3));
        // Case-insensitive.
        assert_eq!(parse_answer("d. descends from heaven"), Some(3));
        // Letter-led answer followed by an explanation still resolves.
        assert_eq!(
            parse_answer("B. The mitochondria\nBecause it is..."),
            Some(1)
        );
    }

    /// Regression: splash-qwen4-35b answered MMLU as a bold, letter-led choice
    /// followed by an explanation ("**B. abelian group**\n\n..."), and all 91
    /// such replies were mis-graded "unparseable reply, graded wrong".
    #[test]
    fn parse_answer_resolves_bold_letter_led_choice() {
        // Real reply from the splash-qwen4-35b run (abstract_algebra-0031, expected B).
        assert_eq!(
            parse_answer(
                "**B. abelian group**\n\nSince $(ab)^{-1} = b^{-1}a^{-1}$ always holds in a group, the hypothesis gives $b^{-1}a^{-1} = a^{-1}b^{-1}$ for all $a,b \\in G$."
            ),
            Some(1)
        );
        // Real reply (anatomy-0114, expected A).
        assert_eq!(
            parse_answer(
                "**A. Closed, greenstick**\n\nThe bone is bent (incomplete fracture) with intact skin, so it is neither open nor compound."
            ),
            Some(0)
        );
        // Emphasis closing before the delimiter still resolves.
        assert_eq!(
            parse_answer(
                "**D**. 4 W\n\nSince P = V²/R, doubling the voltage quadruples the power."
            ),
            Some(3)
        );
        // Standalone bold letter followed by an em-dash and explanation —
        // splash-qwen4-35b's other observed shape ("**A** — recover, ...").
        assert_eq!(
            parse_answer(
                "**A** — recover, if a reasonable consumer would not expect such a pebble."
            ),
            Some(0)
        );
        assert_eq!(
            parse_answer(
                "**B** — provide a greater capacity to evaluate students in large groups."
            ),
            Some(1)
        );
        // Standalone bold letter on its own line, explanation after.
        assert_eq!(
            parse_answer("**D**\n\nBecause recent events can be checked against outside sources."),
            Some(3)
        );
        // Non-bold letter + space + em-dash still resolves via the delimiter.
        assert_eq!(parse_answer("C — the Queen Mother of the West"), Some(2));
    }

    /// Regression: the choice text "There is insufficient information to
    /// answer this question." contains the word "answer", creating a stray
    /// marker; the parser then read the English article "a" out of the
    /// explanation ("...probability of a Type I error") as the answer. Both
    /// models answered D on high_school_statistics-0184 and were graded A.
    #[test]
    fn parse_answer_ignores_article_a_after_stray_answer_marker() {
        // splash-qwen4-35b's real reply (letter-led D + stray marker + article).
        assert_eq!(
            parse_answer(
                "**D. There is insufficient information to answer this question.**\n\nThe significance level α = 0.10 gives the probability of a **Type I** error (rejecting a true null hypothesis). The probability of a **Type II** error, denoted β, depends on the sample size — none of which are given."
            ),
            Some(3)
        );
        // Nemochonk-Nano's real reply: the "Answer: D" BEFORE the stray marker
        // must still be found (scan every marker, not just the last).
        assert_eq!(
            parse_answer(
                "**Answer: D. There is insufficient information to answer this question.**\n\nThe significance level determines the probability of a **Type I error**, not a Type II error. It cannot be assumed to be 0.90."
            ),
            Some(3)
        );
        // A genuine lowercase answer after "answer" is still read (only the
        // standalone article "a" is skipped, not lowercase b/c/d).
        assert_eq!(parse_answer("The answer is b because it follows."), Some(1));
    }

    /// A lone letter wrapped in markdown emphasis (bold/italic) resolves.
    #[test]
    fn parse_answer_resolves_markdown_emphasis() {
        assert_eq!(parse_answer("**D**"), Some(3));
        assert_eq!(parse_answer("_B_"), Some(1));
        assert_eq!(parse_answer("*A*"), Some(0));
        assert_eq!(parse_answer("(**C**)"), Some(2));
    }

    /// The new branches must not swallow genuinely ambiguous replies: prose,
    /// multi-letter answers and a letter followed by a space stay unparseable.
    #[test]
    fn parse_answer_stays_strict_on_ambiguous_replies() {
        assert_eq!(parse_answer("A and B"), None);
        assert_eq!(parse_answer("The correct option is B."), None);
        assert_eq!(parse_answer("I do not know."), None);
        assert_eq!(parse_answer(""), None);
        // Letter-led requires a '.'/')'/':' delimiter; a bare letter + space is prose.
        assert_eq!(parse_answer("D is the right choice here"), None);
    }

    #[test]
    fn seeded_rng_is_deterministic() {
        let mut a = SeededRng::new(42);
        let mut b = SeededRng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let mut c = SeededRng::new(43);
        // Different seeds diverge (with overwhelming probability).
        assert_ne!(SeededRng::new(1).next_u64(), SeededRng::new(2).next_u64());
        let _ = c.next_u64();
    }

    fn pool() -> Vec<MmluQuestion> {
        let mut v = Vec::new();
        for s in 0..10 {
            for i in 0..50 {
                v.push(q(
                    &format!("subj{s}-{i:04}"),
                    &format!("subj{s}"),
                    (i % 4) as u8,
                ));
            }
        }
        v
    }

    #[test]
    fn stratified_sample_covers_all_subjects_with_floor() {
        let questions = pool();
        let sample = stratified_sample(&questions, 20, 7);
        assert_eq!(sample.len(), 20);
        let subjects: std::collections::HashSet<_> =
            sample.iter().map(|q| q.subject.clone()).collect();
        assert_eq!(
            subjects.len(),
            10,
            "every subject represented when n >= subject_count"
        );
    }

    #[test]
    fn stratified_sample_is_deterministic_per_seed() {
        let questions = pool();
        let a = stratified_sample(&questions, 100, 123);
        let b = stratified_sample(&questions, 100, 123);
        assert_eq!(a, b);
        let c = stratified_sample(&questions, 100, 124);
        assert_ne!(a, c, "different seed draws different questions");
    }

    #[test]
    fn stratified_sample_small_n_picks_distinct_subjects() {
        let questions = pool();
        let sample = stratified_sample(&questions, 5, 9);
        assert_eq!(sample.len(), 5);
        let subjects: std::collections::HashSet<_> =
            sample.iter().map(|q| q.subject.clone()).collect();
        assert_eq!(
            subjects.len(),
            5,
            "one question per distinct subject when n < subject_count"
        );
    }

    #[test]
    fn stratified_sample_clamps_and_handles_zero() {
        let questions = pool();
        assert!(stratified_sample(&questions, 0, 1).is_empty());
        assert_eq!(
            stratified_sample(&questions, 10_000, 1).len(),
            questions.len()
        );
        let sample = stratified_sample(&questions, questions.len(), 3);
        let ids: std::collections::HashSet<_> = sample.iter().map(|q| q.id.clone()).collect();
        assert_eq!(
            ids.len(),
            questions.len(),
            "full draw = whole pool, no duplicates"
        );
    }

    /// A synthetic pool with the given (subject, size) pairs, in order.
    fn uneven_pool(sizes: &[(&str, usize)]) -> Vec<MmluQuestion> {
        let mut questions = Vec::new();
        for (subject, count) in sizes {
            for i in 0..*count {
                questions.push(q(&format!("{subject}-{i:04}"), subject, (i % 4) as u8));
            }
        }
        questions
    }

    fn distinct_ids(questions: &[MmluQuestion]) -> std::collections::HashSet<String> {
        questions.iter().map(|q| q.id.clone()).collect()
    }

    #[test]
    fn stratified_sample_full_draw_of_the_embedded_pool_returns_every_question() {
        let questions = test_questions();
        let sample = stratified_sample(questions, questions.len(), 11);
        assert_eq!(
            sample.len(),
            questions.len(),
            "a full draw must return the whole pool"
        );
        assert_eq!(
            distinct_ids(&sample).len(),
            questions.len(),
            "a full draw returns every question exactly once"
        );
    }

    #[test]
    fn stratified_sample_near_full_embedded_draws_return_exactly_n() {
        // The allocation must stay exact all the way down from the full draw:
        // subject caps bind near the top of the range, where a proportional
        // quota can be clipped by a subject's size.
        let questions = test_questions();
        let total = questions.len();
        for n in [
            total,
            total - 1,
            total - 7,
            total - 13,
            total - 14,
            total - 100,
        ] {
            let sample = stratified_sample(questions, n, 5);
            assert_eq!(sample.len(), n, "n={n}");
            assert_eq!(distinct_ids(&sample).len(), n, "n={n} distinct");
        }
    }

    #[test]
    fn stratified_sample_full_uneven_draw_returns_exactly_n() {
        // Sizes [7,3,7,25]: the size-7 subjects clip their proportional
        // quota at their size; the leftover must still be placed exactly.
        let questions = uneven_pool(&[("a", 7), ("b", 3), ("c", 7), ("d", 25)]);
        let sample = stratified_sample(&questions, 42, 3);
        assert_eq!(
            sample.len(),
            42,
            "n=42 over a 42-question pool must return all of them"
        );
        assert_eq!(distinct_ids(&sample).len(), 42);
    }

    #[test]
    fn stratified_sample_partial_uneven_draws_return_exactly_n() {
        let questions = uneven_pool(&[("a", 7), ("b", 3), ("c", 7), ("d", 25)]);
        for n in [1usize, 3, 4, 20, 41] {
            let sample = stratified_sample(&questions, n, 3);
            assert_eq!(sample.len(), n, "n={n}");
            assert_eq!(distinct_ids(&sample).len(), n, "n={n} distinct");
        }
        // Subjects sitting at their floor from the start: a partial draw
        // must not lose units to a leftover pass that runs out of turns.
        let questions = uneven_pool(&[("a", 1), ("b", 1), ("c", 20)]);
        for n in [5usize, 15, 18, 21, 22] {
            let sample = stratified_sample(&questions, n, 3);
            assert_eq!(sample.len(), n, "n={n}");
            assert_eq!(distinct_ids(&sample).len(), n, "n={n} distinct");
        }
    }

    #[test]
    fn stratified_sample_respects_uneven_subject_sizes() {
        // One big subject (200) and two tiny ones (3 each).
        let mut questions = Vec::new();
        for i in 0..200 {
            questions.push(q(&format!("big-{i:04}"), "big", 0));
        }
        for s in ["tiny1", "tiny2"] {
            for i in 0..3 {
                questions.push(q(&format!("{s}-{i}"), s, 0));
            }
        }
        let sample = stratified_sample(&questions, 68, 5); // ~25% of 206
        let big = sample.iter().filter(|q| q.subject == "big").count();
        let t1 = sample.iter().filter(|q| q.subject == "tiny1").count();
        let t2 = sample.iter().filter(|q| q.subject == "tiny2").count();
        assert!(
            t1 >= 1 && t2 >= 1,
            "tiny subjects keep their floor: {t1}, {t2}"
        );
        assert!(
            big > 50,
            "big subject carries most of the allocation: {big}"
        );
        assert_eq!(sample.len(), 68);
    }
}
