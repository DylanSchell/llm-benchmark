//! MMLU (Measuring Massive Multitask Language Understanding) question pool,
//! sampling and grading, vendored as a library.
//!
//! The dataset is the frozen `cais/mmlu` release (MIT license, unchanged since
//! 2020). Unlike Exercism tracks, its content IS committed: see
//! `docs/adr/0001-commit-mmlu-dataset.md`. The committed JSONL is
//! load-bearing benchmark content — the hash verification test is the guard
//! against accidental edits.
//!
//! The frozen pure contract (question model, prompt builder, answer parser,
//! seeded stratified sampler) lives in this file; the dataset loading
//! (embedded JSONL, pool accessors, few-shot exemplars) lives in [`dataset`]
//! and is re-exported at the crate root: [`dataset()`], [`test_questions()`],
//! [`dev_questions()`], [`exemplars_for()`].

mod dataset;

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

/// Build the MMLU prompt for `question`.
///
/// Zero-shot when `exemplars` is empty; the paper-standard format otherwise:
/// a subject header, then each exemplar as a solved Q/A pair, then the target
/// question with lettered choices and a trailing `Answer:` the model completes.
/// The format is frozen: answer extraction (and any future prompt tuning) is
/// tuned against this exact shape.
pub fn build_prompt(question: &MmluQuestion, exemplars: &[&MmluQuestion]) -> String {
    let mut prompt = String::new();
    if let Some(first) = exemplars.first() {
        prompt.push_str(&format!(
            "The following are multiple choice questions (with answers) about {}.\n\n",
            first.subject
        ));
    }
    for ex in exemplars {
        prompt.push_str(&format!(
            "{}\nAnswer: {}\n\n",
            ex.question,
            ex.answer_letter()
        ));
    }
    prompt.push_str(&format!("{}\n", question.question));
    for (i, choice) in question.choices.iter().enumerate() {
        prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, choice));
    }
    prompt.push_str("Answer:");
    prompt
}

/// Extract the model's chosen letter from a chat-completion response.
///
/// Tolerant, in priority order (first match wins):
/// 1. the first standalone `A`–`D` token following the last `answer` marker
///    that has one (any case); tokens are split on non-alphanumerics, so
///    "The answer is (B) because…" and "Answer: C" both resolve, while a
///    letter embedded in a word ("complex") does not. The English article
///    "a" never counts, and every marker is scanned (not just the last), so
///    a stray "answer" inside a choice or explanation cannot steal the
///    letter that follows an earlier "Answer:";
/// 2. a lone `A`–`D` on the last non-empty line, optionally wrapped in
///    parentheses, brackets or markdown emphasis (`(D)`, `**D**`, `_D_`);
/// 3. a letter-led choice: an `A`–`D` opening the reply (optionally preceded
///    by emphasis/brackets), either as a standalone emphasized letter
///    (`**D**`, `**A** — recover …`) or immediately/after a space followed by
///    `.`, `)`, `:`, an em/en dash (`D.`, `D)`, `**B. abelian group**`).
///
/// Branches 2 and 3 stay deliberately narrow: a bare letter followed by a
/// space ("A and B") or prose that does not begin with a letter remains
/// unparseable. Returns `None` when no letter can be extracted — callers
/// count that as a wrong answer (correctness is a gate, never a weight).
pub fn parse_answer(response: &str) -> Option<u8> {
    // 1. The last "answer" marker whose tail holds a standalone A–D token.
    //    The English article "a" never counts (prose, not an answer). Every
    //    marker is scanned, not just the last: a later choice or explanation
    //    often contains the word "answer" (e.g. "insufficient information to
    //    answer this question") while the real answer follows an earlier
    //    "Answer:" — so the last *valid* marker wins.
    let mut found: Option<u8> = None;
    let lower = response.to_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("answer") {
        let idx = from + rel;
        let tail = &response[idx + "answer".len()..];
        for token in tail.split(|c: char| !c.is_alphanumeric()) {
            let mut chars = token.chars();
            if let (Some(first), None) = (chars.next(), chars.next()) {
                if first == 'a' {
                    continue; // standalone article, not an answer letter
                }
                let upper = first.to_ascii_uppercase() as u8;
                if (b'A'..=b'D').contains(&upper) {
                    found = Some(upper - b'A');
                    break; // first valid token after this marker
                }
            }
        }
        from = idx + 1;
    }
    if let Some(v) = found {
        return Some(v);
    }
    // 2. A lone letter on the last non-empty line, allowing wrapping
    //    parentheses/brackets/markdown emphasis.
    if let Some(line) = response.lines().rev().find(|l| !l.trim().is_empty()) {
        let cleaned = line
            .trim()
            .trim_start_matches(['(', '[', '*', '_'])
            .trim_end_matches([')', ']', '*', '_']);
        let mut chars = cleaned.chars();
        if let (Some(first), None) = (chars.next(), chars.next()) {
            let upper = first.to_ascii_uppercase() as u8;
            if (b'A'..=b'D').contains(&upper) {
                return Some(upper - b'A');
            }
        }
    }
    // 3. Letter-led choice: the reply opens with an A–D (optionally preceded by
    //    emphasis/brackets), either as a standalone emphasized letter ("**D**",
    //    "**A** — recover") or followed by a delimiter ("D.", "D)", "D:",
    //    "**B. abelian group**").
    let head = response.trim().trim_start_matches(['(', '[', '*', '_']);
    if let Some(first) = head.chars().next() {
        let upper = first.to_ascii_uppercase() as u8;
        if (b'A'..=b'D').contains(&upper) {
            let rest = &head[first.len_utf8()..];
            // (a) Standalone emphasized letter: the letter is closed by emphasis
            //     and what follows is not a word continuation ("**A** —", "**D**",
            //     "**D**\n" qualify; a bolded "**A**ward" does not).
            let standalone_emphasized = rest.starts_with(['*', '_'])
                && rest
                    .trim_start_matches(['*', '_'])
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric());
            // (b) Letter-led choice: a delimiter, optionally after a space.
            let letter_led = rest
                .trim_start_matches([' ', '\t'])
                .starts_with(['.', ')', ':', '—', '–']);
            if standalone_emphasized || letter_led {
                return Some(upper - b'A');
            }
        }
    }
    None
}

/// Deterministic seeded RNG (SplitMix64). MMLU sampling must be reproducible
/// from a recorded seed, and the workspace has no RNG dependency — a 24-bit
/// state machine is all a stratified draw over ≤14k items needs.
#[derive(Debug, Clone)]
pub struct SeededRng(u64);

impl SeededRng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }

    /// Uniform index in `0..bound` (bound must be > 0).
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    /// Fisher–Yates shuffle in place.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// Draw `n` questions from `questions` using a stratified sample seeded by
/// `seed`.
///
/// - When `n >= subject_count`: at least one question per subject, then the
///   remainder allocated proportionally to subject size using the
///   largest-remainder method. Subject sizes are hard caps: a subject whose
///   quota is clipped by its size yields its share to the subjects with
///   spare room, so the allocation always sums to exactly `n`.
/// - When `n < subject_count`: pick `n` distinct subjects at random and take
///   one question from each.
///
/// Within each subject the draw is a seeded Fisher–Yates shuffle. The result
/// is deterministic for a given (`questions` order, `n`, `seed`). `n` is
/// clamped to `questions.len()`.
pub fn stratified_sample(questions: &[MmluQuestion], n: usize, seed: u64) -> Vec<MmluQuestion> {
    let n = n.min(questions.len());
    if n == 0 {
        return Vec::new();
    }
    let mut rng = SeededRng::new(seed);

    // Group indices by subject, preserving first-seen subject order.
    let mut subject_order: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        match subject_order.iter().position(|s| *s == q.subject) {
            Some(pos) => groups[pos].push(i),
            None => {
                subject_order.push(&q.subject);
                groups.push(vec![i]);
            }
        }
    }
    let subject_count = subject_order.len();

    let mut allocation = vec![0usize; subject_count];
    if n >= subject_count {
        // Floor of 1 per subject, remainder by largest-remainder proportion.
        for slot in allocation.iter_mut() {
            *slot = 1;
        }
        let remaining_target = n - subject_count;
        let total: usize = groups.iter().map(|g| g.len()).sum();
        let mut assigned = 0usize;
        let mut remainders: Vec<(usize, u128)> = Vec::new();
        for (s, group) in groups.iter().enumerate() {
            // Quotas are computed against the ORIGINAL target; the per-group
            // take is capped at the subject's size minus its guaranteed 1.
            let numer = remaining_target as u128 * group.len() as u128;
            let whole = (numer / total as u128) as usize;
            let take = whole.min(group.len() - 1);
            allocation[s] += take;
            assigned += take;
            remainders.push((s, numer % total as u128));
        }
        // Distribute any leftovers by largest fractional remainder,
        // water-filling in remainder order: passes repeat until every unit
        // is placed. One pass is not enough — a subject whose proportional
        // quota was clipped by its size can leave more leftover than there
        // are subjects with spare room, and the surplus belongs to whichever
        // subjects still have capacity, highest remainder first. Because the
        // pool holds at least `n` questions (`n` was clamped), spare capacity
        // always covers the leftover, so this terminates with the allocation
        // summing to exactly `n`.
        remainders.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut leftover = remaining_target - assigned;
        while leftover > 0 {
            let mut placed = false;
            for &(s, _) in &remainders {
                if leftover == 0 {
                    break;
                }
                if allocation[s] < groups[s].len() {
                    allocation[s] += 1;
                    leftover -= 1;
                    placed = true;
                }
            }
            debug_assert!(
                placed,
                "pool holds >= n questions, so spare capacity must cover the leftover"
            );
            if !placed {
                // Unreachable while n <= questions.len(); guards release builds.
                break;
            }
        }
    } else {
        // Fewer draws than subjects: pick n distinct subjects, one question each.
        let mut subject_idx: Vec<usize> = (0..subject_count).collect();
        rng.shuffle(&mut subject_idx);
        for s in subject_idx.into_iter().take(n) {
            allocation[s] = 1;
        }
    }

    let mut out = Vec::with_capacity(n);
    for (s, group) in groups.iter().enumerate() {
        let take = allocation[s];
        if take == 0 {
            continue;
        }
        let mut idx = group.clone();
        rng.shuffle(&mut idx);
        for i in idx.into_iter().take(take) {
            out.push(questions[i].clone());
        }
    }
    out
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
