//! Generic machinery for the QA benchmark categories: the deterministic
//! seeded RNG, the stratified sampler, the answer-letter extractor, the
//! letter-format prompt builder and the [`QaItem`] dispatch surface,
//! generalized out of `benchmark-mmlu`. The MMLU crate re-exports these
//! items unchanged, so every existing
//! `benchmark_mmlu::{SeededRng, stratified_sample, parse_answer, build_prompt}`
//! call site keeps working; the GPQA, MMLU-Pro and AIME datasets build on the
//! same primitives.
//!
//! The move is behavior-preserving: for MMLU (four choices, the frozen
//! dataset order) every draw and every parse result is identical to the
//! pre-move implementation — the MMLU crate's unit tests are the proof and
//! pass unmodified.
//!
//! Two prompt abstractions live here, and only the letter format is shared
//! machinery: [`QaPromptItem`] + [`build_prompt`] are the LETTER-FORMAT
//! (MMLU-family) sub-abstraction — GPQA and AIME use zero-shot CoT prompts
//! and will not implement [`QaPromptItem`]; MMLU-Pro's 5-shot CoT exemplars
//! get their own renderer when the dataset lands (plan stage 3). The
//! category-parameterized surface the executor, scheduler and ranking speak
//! is [`QaItem`] + [`qa_build_prompt`] + [`grade`].

pub mod aime;
pub mod gpqa;
pub mod mmlupro;

use aime::AimeQuestion;
use gpqa::GpqaQuestion;
use mmlupro::MmluProQuestion;

/// A question-like item that can enter a QA pool. The stratified sampler only
/// needs a stable per-item identifier and the key it stratifies over
/// (MMLU: subject; GPQA: domain; MMLU-Pro: category; AIME: year).
pub trait QaPoolItem {
    /// Stable pool-wide identifier (e.g. `college_biology-0042`).
    fn id(&self) -> &str;
    /// The stratification group the item belongs to.
    fn group(&self) -> &str;
}

/// The accessor surface the LETTER-FORMAT (MMLU-family) prompt builder
/// [`build_prompt`] needs from a question-like item: question text, choices,
/// the correct letter and the subject header for the few-shot preamble.
///
/// A sub-abstraction of one prompt family, not the QA prompt surface:
/// `MmluQuestion` implements it in `benchmark-mmlu` and the format is frozen
/// (golden tests). GPQA and AIME use zero-shot CoT prompts and will not
/// implement this trait; MMLU-Pro's 5-shot CoT exemplars get their own
/// renderer when the dataset lands (plan stage 3). The
/// category-parameterized surface is [`QaItem`] + [`qa_build_prompt`].
pub trait QaPromptItem {
    /// The question text as it appears in the prompt.
    fn question_text(&self) -> &str;
    /// The answer choices, in display order (A, B, C, ...).
    fn choices(&self) -> &[String];
    /// The correct choice's letter (`A`…`D` for MMLU).
    fn answer_letter(&self) -> char;
    /// The subject the few-shot header names ("The following are multiple
    /// choice questions (with answers) about {subject}.").
    fn subject_header(&self) -> &str;
}

/// Build the letter-format (MMLU-family) prompt for `question`: zero-shot
/// when `exemplars` is empty; the paper-standard format otherwise — a
/// subject header, then each exemplar as a solved Q/A pair, then the target
/// question with lettered choices and a trailing `Answer:` the model
/// completes. The format is frozen: answer extraction (and any future prompt
/// tuning) is tuned against this exact shape.
///
/// This is the MMLU-family sub-abstraction (see [`QaPromptItem`]); the
/// category-parameterized entry point is [`qa_build_prompt`].
///
/// Choices render as `A.`, `B.`, …: the alphabet is the ceiling. A pool with
/// more than 26 choices would render symbols where [`parse_letter`] clamps
/// its accepted range at 26 (`n_choices.min(26)`), breaking the
/// render/parse symmetry — the debug assertion below rejects that shape;
/// every real pool is far below (MMLU 4, MMLU-Pro ≤ 10).
pub fn build_prompt<T: QaPromptItem>(question: &T, exemplars: &[&T]) -> String {
    debug_assert!(
        question.choices().len() <= 26,
        "the letter format renders A..Z only; above 26 choices the render \
         breaks the symmetry with parse_letter's min(26) clamp"
    );
    let mut prompt = String::new();
    if let Some(first) = exemplars.first() {
        prompt.push_str(&format!(
            "The following are multiple choice questions (with answers) about {}.\n\n",
            first.subject_header()
        ));
    }
    for ex in exemplars {
        prompt.push_str(&format!(
            "{}\nAnswer: {}\n\n",
            ex.question_text(),
            ex.answer_letter()
        ));
    }
    prompt.push_str(&format!("{}\n", question.question_text()));
    for (i, choice) in question.choices().iter().enumerate() {
        prompt.push_str(&format!("{}. {}\n", (b'A' + i as u8) as char, choice));
    }
    prompt.push_str("Answer:");
    prompt
}

/// Extract the model's chosen letter from a chat-completion response,
/// restricted to the `n_choices` letters `A`..(`A` + n_choices) (MMLU passes
/// 4 → A–D; MMLU-Pro passes the question's actual choice count, up to 10 →
/// A–J).
///
/// Tolerant, in priority order (first match wins):
/// 1. the first standalone letter of the range following the last `answer`
///    marker that has one (any case); tokens are split on non-alphanumerics,
///    so "The answer is (B) because…" and "Answer: C" both resolve, while a
///    letter embedded in a word ("complex") does not. The English article
///    "a" never counts, and every marker is scanned (not just the last), so
///    a stray "answer" inside a choice or explanation cannot steal the
///    letter that follows an earlier "Answer:";
/// 2. a lone letter of the range on the last non-empty line, optionally
///    wrapped in parentheses, brackets or markdown emphasis (`(D)`,
///    `**D**`, `_D_`);
/// 3. a letter-led choice: a letter of the range opening the reply
///    (optionally preceded by emphasis/brackets), either as a standalone
///    emphasized letter (`**D**`, `**A** — recover …`) or immediately/after a
///    space followed by `.`, `)`, `:`, an em/en dash (`D.`, `D)`,
///    `**B. abelian group**`).
///
/// Branches 2 and 3 stay deliberately narrow: a bare letter followed by a
/// space ("A and B") or prose that does not begin with a letter remains
/// unparseable. Returns `None` when no letter can be extracted — callers
/// count that as a wrong answer (correctness is a gate, never a weight).
pub fn parse_letter(response: &str, n_choices: usize) -> Option<u8> {
    // The accepted letter range: A up to (but excluding) A + n_choices.
    // Clamped at 26 so the arithmetic cannot overflow — every letter of the
    // alphabet is valid once n_choices reaches 26.
    let range = b'A'..(b'A' + n_choices.min(26) as u8);
    // 1. The last "answer" marker whose tail holds a standalone letter of
    //    the range. The English article "a" never counts (prose, not an
    //    answer). Every marker is scanned, not just the last: a later choice
    //    or explanation often contains the word "answer" (e.g. "insufficient
    //    information to answer this question") while the real answer follows
    //    an earlier "Answer:" — so the last *valid* marker wins.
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
                if range.contains(&upper) {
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
    // 2. A lone letter of the range on the last non-empty line, allowing
    //    wrapping parentheses/brackets/markdown emphasis.
    if let Some(line) = response.lines().rev().find(|l| !l.trim().is_empty()) {
        let cleaned = line
            .trim()
            .trim_start_matches(['(', '[', '*', '_'])
            .trim_end_matches([')', ']', '*', '_']);
        let mut chars = cleaned.chars();
        if let (Some(first), None) = (chars.next(), chars.next()) {
            let upper = first.to_ascii_uppercase() as u8;
            if range.contains(&upper) {
                return Some(upper - b'A');
            }
        }
    }
    // 3. Letter-led choice: the reply opens with a letter of the range
    //    (optionally preceded by emphasis/brackets), either as a standalone
    //    emphasized letter ("**D**", "**A** — recover") or followed by a
    //    delimiter ("D.", "D)", "D:", "**B. abelian group**").
    let head = response.trim().trim_start_matches(['(', '[', '*', '_']);
    if let Some(first) = head.chars().next() {
        let upper = first.to_ascii_uppercase() as u8;
        if range.contains(&upper) {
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

/// Extract the model's chosen letter from a chat-completion response for the
/// MMLU A–D format: a thin wrapper around [`parse_letter`] with
/// `n_choices = 4`.
pub fn parse_answer(response: &str) -> Option<u8> {
    parse_letter(response, 4)
}

/// Extract the model's final integer answer from an AIME chat-completion
/// response. AIME answers are integers in `0..=999` by definition; an
/// unparseable reply is counted wrong downstream, so this never clamps or
/// guesses — it only returns a value it is confident about.
///
/// Priority order (first match wins), per the AIME grading section of
/// `docs/specs/qa-benchmarks.md`:
/// 1. a `\boxed{N}` / `\boxed N` value — the competition convention models
///    mimic (leading zeros are accepted: `\boxed{0463}` = 463);
/// 2. the first standalone integer after the last `answer` marker — mirrors
///    [`parse_letter`]'s marker scan: every marker is scanned and the last
///    *valid* one wins, so a stray "answer" inside an explanation cannot steal
///    the real answer. A marker is the standalone word `answer`
///    (case-insensitive); `answer` embedded in a larger word ("answers",
///    "unanswered") does not create a marker;
/// 3. the last standalone integer on the last non-empty line.
///
/// Every candidate must be a standalone integer in `0..=999`; an out-of-range
/// value is unparseable (→ wrong later), never clamped. Returns `None` when no
/// integer can be extracted.
pub fn parse_integer_answer(response: &str) -> Option<u16> {
    let lower = response.to_lowercase();
    // 1. \boxed{N} / \boxed N — the competition convention.
    if let Some(digits) = first_boxed_digits(&lower) {
        return integer_in_range(digits_to_magnitude(digits));
    }
    // 2. The first standalone integer after the last valid "answer" marker.
    if let Some(v) = last_marker_magnitude(&lower) {
        return integer_in_range(v);
    }
    // 3. The last standalone integer on the last non-empty line.
    if let Some(v) = last_line_magnitude(response) {
        return integer_in_range(v);
    }
    None
}

/// Whether a parsed AIME answer belongs to the problem's accepted-answer set.
/// AIME problems sometimes accept secondary answers (`all_answers` covers the
/// ambiguity — e.g. both 46 and 102 accepted); a usually-singleton accepted
/// answer is just a one-element set. An empty set accepts nothing. Callers
/// (a future `grade()`) use this to decide correctness from the value
/// [`parse_integer_answer`] extracted.
pub fn answer_accepted(parsed: u16, accepted: &[u16]) -> bool {
    accepted.contains(&parsed)
}

// =============================================================================
// QaItem dispatch surface
// =============================================================================

/// An MMLU question on the [`QaItem`] dispatch surface: the fields the
/// executor, the scheduler and the verdict formatter need, without the
/// dataset's own type.
///
/// `benchmark-mmlu`'s `MmluQuestion` stays the dataset's type (the committed
/// pool lives there — ADR-0001 — and the dependency direction is one-way:
/// `benchmark-mmlu` → `benchmark-qa`, never the reverse). `benchmark-mmlu`
/// provides `From<&MmluQuestion> for MmluItem`, so the executor and the
/// scheduler convert at the boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmluItem {
    /// Stable pool-wide identifier, `{subject}-{index}` (e.g.
    /// `college_biology-0042`): the queue item's exercise and the result's
    /// exercise name.
    pub id: String,
    /// Subject slug (e.g. `college_biology`): the stratification group and
    /// the result's language/group.
    pub subject: String,
    /// The question text.
    pub question: String,
    /// The four answer choices, in display order (A, B, C, D).
    pub choices: Vec<String>,
    /// The correct choice index: 0 = A … 3 = D.
    pub answer: u8,
}

impl MmluItem {
    /// The correct letter: `A`…`D`.
    pub fn answer_letter(&self) -> char {
        (b'A' + self.answer) as char
    }
}

impl QaPoolItem for MmluItem {
    fn id(&self) -> &str {
        &self.id
    }
    fn group(&self) -> &str {
        &self.subject
    }
}

impl QaPromptItem for MmluItem {
    fn question_text(&self) -> &str {
        &self.question
    }
    fn choices(&self) -> &[String] {
        &self.choices
    }
    fn answer_letter(&self) -> char {
        MmluItem::answer_letter(self)
    }
    fn subject_header(&self) -> &str {
        &self.subject
    }
}

/// One QA question on the category-parameterized dispatch surface the
/// executor, the scheduler and the ranking speak.
///
/// MMLU, GPQA, MMLU-Pro and AIME are live — no placeholder variants for
/// datasets that do not exist yet. MMLU's pool accessor stays
/// `benchmark_mmlu::test_questions()` (the committed dataset lives in
/// `benchmark-mmlu`, ADR-0001, and `benchmark-qa` cannot import it); GPQA's
/// pool is the embedded bundle's [`gpqa::gpqa_questions`] — the full 198
/// questions, never sampled at runtime (the choice shuffle is frozen at build
/// time and pinned by `qa.lock.yaml`); MMLU-Pro's pool is the embedded
/// bundle's [`mmlupro::mmlupro_questions`] — the full 12,032 test questions
/// (the validation split stays the exemplar source and is never queued);
/// AIME's pool is the embedded bundle's [`aime::aime_questions`] — the full
/// 1,020 problems (15 truncated statements excluded per the pinned operator
/// decision; the denominator is recorded in `qa.lock.yaml`), never sampled at
/// runtime (year-subset selection is the scheduler's job).
pub enum QaItem {
    /// An MMLU question (four choices, letter grading).
    Mmlu(MmluItem),
    /// A GPQA Diamond question (four choices, letter grading; the zero-shot
    /// CoT prompt of [`gpqa::build_gpqa_prompt`]). The variant carries the
    /// dataset type directly: `GpqaQuestion` lives in this crate (the
    /// embedded pool), so — unlike `MmluItem`, whose source type lives in
    /// `benchmark-mmlu` and converts via its own `From` impl — there is no
    /// cross-crate mapping to make at the boundary.
    Gpqa(GpqaQuestion),
    /// An MMLU-Pro question (3–10 choices, letter grading; the 0-shot / 5-shot
    /// CoT prompts of [`mmlupro::build_mmlupro_zero_shot_prompt`] /
    /// [`mmlupro::build_mmlupro_few_shot_prompt`]). Like `Gpqa`, the variant
    /// carries the dataset type directly: `MmluProQuestion` lives in this
    /// crate (the embedded pool), so there is no cross-crate mapping.
    Mmlupro(MmluProQuestion),
    /// An AIME problem (integer answer 0–999, set-membership grading; the
    /// zero-shot CoT prompt of [`aime::build_aime_prompt`]). Like `Gpqa` and
    /// `Mmlupro`, the variant carries the dataset type directly:
    /// `AimeQuestion` lives in this crate (the embedded pool), so there is no
    /// cross-crate mapping.
    Aime(AimeQuestion),
}

impl QaPoolItem for QaItem {
    fn id(&self) -> &str {
        match self {
            QaItem::Mmlu(q) => q.id(),
            QaItem::Gpqa(q) => q.id(),
            QaItem::Mmlupro(q) => q.id(),
            QaItem::Aime(q) => q.id(),
        }
    }
    fn group(&self) -> &str {
        match self {
            QaItem::Mmlu(q) => q.group(),
            QaItem::Gpqa(q) => q.group(),
            QaItem::Mmlupro(q) => q.group(),
            QaItem::Aime(q) => q.group(),
        }
    }
}

/// The value [`grade`] extracted from a reply.
///
/// The raw reply never leaves [`grade`] — only the parsed value does (repo
/// invariant: prompts and raw replies are never logged or persisted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaParsed {
    /// A choice letter, as its 0-based index (A = 0).
    Letter(u8),
    /// An integer answer in `0..=999` (AIME), as [`parse_integer_answer`]
    /// extracted it.
    Integer(u16),
}

/// What one question accepts as correct — the value a verdict names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaExpected {
    /// One letter (0-based index): the letter-format family.
    Letter(u8),
    /// One integer (AIME): the value the verdict names. Multi-answer
    /// problems accept a set — [`answer_accepted`] membership decides
    /// correctness (e.g. 2022 AIME II #8 accepts both 80 and 81); the
    /// verdict still names one value.
    Integer(u16),
}

/// The outcome of grading one reply against one question.
///
/// Carries the parsed value for verdict formatting; an unparseable reply is
/// a grade outcome (counted wrong downstream), never an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QaGrade {
    /// The parsed value is the question's expected one.
    Correct {
        /// The value the reply parsed to (an AIME verdict names it even
        /// when correct).
        parsed: QaParsed,
        expected: QaExpected,
    },
    /// The reply parsed to a value that is not the expected one.
    Wrong {
        parsed: QaParsed,
        expected: QaExpected,
    },
    /// The reply carried no parseable answer — counted wrong downstream.
    Unparseable { expected: QaExpected },
}

impl QaGrade {
    /// Whether the reply graded correct.
    pub fn is_correct(&self) -> bool {
        matches!(self, QaGrade::Correct { .. })
    }

    /// The value the reply parsed to, or `None` for an unparseable reply.
    pub fn parsed(&self) -> Option<QaParsed> {
        match self {
            QaGrade::Correct { parsed, .. } | QaGrade::Wrong { parsed, .. } => Some(*parsed),
            QaGrade::Unparseable { .. } => None,
        }
    }
}

/// Build the prompt for one QA item — the category-parameterized entry point
/// over the per-category prompt formats.
///
/// MMLU (the letter-format family): `exemplars` are the subject's dev-split
/// questions in dataset order (empty = zero-shot); the frozen letter format
/// comes from [`build_prompt`]. The exemplars are an input because MMLU's
/// dev split lives in `benchmark-mmlu` (committed dataset, ADR-0001) and
/// `benchmark-qa` cannot import it — the caller fetches them
/// (`benchmark_mmlu::exemplars_for`) and converts. `shots` is the recorded
/// few-shot count; the format follows the exemplars actually supplied, which
/// is exactly how today's MMLU path behaves (its exemplar fetch is
/// shot-counted, so `shots = 0` and an empty slice travel together).
///
/// GPQA: the zero-shot CoT format of [`gpqa::build_gpqa_prompt`], always —
/// `shots` is ignored (the recorded count is 0) and the exemplar slice must
/// be empty (the debug assertion enforces it): GPQA samples nothing at
/// runtime, so no exemplars exist to pass.
///
/// MMLU-Pro: the 0-shot / 5-shot CoT formats of
/// [`mmlupro::build_mmlupro_zero_shot_prompt`] /
/// [`mmlupro::build_mmlupro_few_shot_prompt`]. `shots` selects the format
/// (0 = zero-shot; > 0 = few-shot), but the exemplars are NOT taken from the
/// `exemplars` slice — MMLU-Pro draws them from the embedded validation split
/// by category ([`mmlupro::exemplars_for`]), so the slice must be empty (the
/// debug assertion enforces it).
///
/// AIME: the zero-shot CoT format of [`aime::build_aime_prompt`], always —
/// `shots` is ignored (the recorded count is 0) and the exemplar slice must
/// be empty (the debug assertion enforces it): AIME samples nothing at
/// runtime, so no exemplars exist to pass.
pub fn qa_build_prompt(item: &QaItem, shots: u8, exemplars: &[&MmluItem]) -> String {
    match item {
        QaItem::Mmlu(q) => {
            if shots == 0 || exemplars.is_empty() {
                build_prompt(q, &[])
            } else {
                build_prompt(q, exemplars)
            }
        }
        QaItem::Gpqa(q) => {
            debug_assert!(
                exemplars.is_empty(),
                "GPQA is zero-shot CoT: the MMLU letter-format exemplar slice \n\
                 must be empty for the Gpqa variant"
            );
            gpqa::build_gpqa_prompt(q)
        }
        QaItem::Mmlupro(q) => {
            debug_assert!(
                exemplars.is_empty(),
                "MMLU-Pro draws its 5-shot exemplars from the embedded \n\
                 validation split by category, not from the MMLU letter-format \n\
                 exemplar slice: the slice must be empty for the Mmlupro variant"
            );
            if shots == 0 {
                mmlupro::build_mmlupro_zero_shot_prompt(q)
            } else {
                let drawn = mmlupro::exemplars_for(&q.category, shots as usize);
                if drawn.is_empty() {
                    mmlupro::build_mmlupro_zero_shot_prompt(q)
                } else {
                    mmlupro::build_mmlupro_few_shot_prompt(q, &drawn)
                }
            }
        }
        QaItem::Aime(q) => {
            debug_assert!(
                exemplars.is_empty(),
                "AIME is zero-shot CoT: the MMLU letter-format exemplar slice \n\
                 must be empty for the Aime variant"
            );
            aime::build_aime_prompt(q)
        }
    }
}

/// Grade one reply against one question — the dispatch surface's grader.
///
/// MMLU, GPQA and MMLU-Pro: the letter family — [`parse_letter`] bounded by
/// the question's choice count (MMLU and GPQA are four choices → A–D,
/// identical to the frozen `parse_answer` path for MMLU; MMLU-Pro is 3–10 →
/// A–J); an unparseable reply is [`QaGrade::Unparseable`], counted wrong
/// downstream. Each grades the recorded answer index as a letter — no LLM
/// judge, no retry.
///
/// AIME: the integer family — [`parse_integer_answer`] extracts the value
/// (boxed-first priority, the last valid `answer` marker, the last non-empty
/// line; candidates must be standalone integers in `0..=999`, never clamped —
/// `\boxed{1234}` is an unparseable committed answer, no fall-through), and
/// correctness is [`answer_accepted`] set membership in the problem's
/// accepted-answer set (AIME multi-answer problems accept e.g. 2022 AIME II
/// #8 [80, 81]); the verdict names the first accepted answer (upstream order
/// preserved). Unparseable = wrong, like every family.
pub fn grade(item: &QaItem, reply: &str) -> QaGrade {
    match item {
        QaItem::Mmlu(q) => grade_letter(q.answer, q.choices.len(), reply),
        QaItem::Gpqa(q) => grade_letter(q.answer, q.choices.len(), reply),
        QaItem::Mmlupro(q) => grade_letter(q.answer_index, q.options.len(), reply),
        QaItem::Aime(q) => grade_integer(&q.accepted_answers, reply),
    }
}

/// The letter-family grading the MMLU, GPQA and MMLU-Pro variants share:
/// [`parse_letter`] bounded by the question's choice count (MMLU and GPQA are
/// four choices → A–D; MMLU-Pro is 3–10 → A–J); an unparseable reply is
/// [`QaGrade::Unparseable`], counted wrong downstream. A behavior-preserving
/// factoring of the MMLU arm's former inline match — every MMLU outcome is
/// identical.
fn grade_letter(answer: u8, n_choices: usize, reply: &str) -> QaGrade {
    let expected = QaExpected::Letter(answer);
    match parse_letter(reply, n_choices) {
        Some(letter) if letter == answer => QaGrade::Correct {
            parsed: QaParsed::Letter(letter),
            expected,
        },
        Some(letter) => QaGrade::Wrong {
            parsed: QaParsed::Letter(letter),
            expected,
        },
        None => QaGrade::Unparseable { expected },
    }
}

/// The integer-family grading the AIME variant uses: [`parse_integer_answer`]
/// extracts the value from the reply (boxed-first priority, the last valid
/// `answer` marker, the last non-empty line; candidates must be standalone
/// integers in `0..=999` — an out-of-range value is unparseable, never
/// clamped), and correctness is [`answer_accepted`] set membership in the
/// problem's accepted-answer set (the multi-answer problem 2022 AIME II #8
/// accepts both 80 and 81).
///
/// The verdict names the FIRST accepted answer (`QaExpected::Integer` carries
/// one value; upstream order is preserved, so the first is the canonical one)
/// — for a correct multi-answer reply the parsed value is recorded in
/// [`QaGrade::Correct`] and the verdict formatter names IT.
///
/// An empty accepted set accepts nothing and names no value: the pool's
/// load-time guard ([`aime::validate`]) rejects it, so the `expect` is
/// unreachable for any question that came from [`aime::aime_questions`] — a
/// hand-constructed empty-set fixture is a programming error and fails loudly
/// rather than grading silently.
fn grade_integer(accepted: &[u16], reply: &str) -> QaGrade {
    let expected = QaExpected::Integer(
        accepted
            .first()
            .copied()
            .expect("AIME questions carry a non-empty accepted_answers set (load-time guard)"),
    );
    match parse_integer_answer(reply) {
        Some(value) if answer_accepted(value, accepted) => QaGrade::Correct {
            parsed: QaParsed::Integer(value),
            expected,
        },
        Some(value) => QaGrade::Wrong {
            parsed: QaParsed::Integer(value),
            expected,
        },
        None => QaGrade::Unparseable { expected },
    }
}

/// Standalone integer tokens in `s`: split on non-alphanumerics (mirroring
/// [`parse_letter`]'s tokenisation), keeping tokens that are entirely ASCII
/// digits.
fn standalone_integer_tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()))
}

/// Parse a run of ASCII digits into a magnitude, saturating above `u16` so an
/// arbitrarily long digit run cannot panic; values above 999 are rejected by
/// [`integer_in_range`].
fn digits_to_magnitude(s: &str) -> u64 {
    let mut v: u64 = 0;
    for c in s.chars() {
        v = v
            .saturating_mul(10)
            .saturating_add(c.to_digit(10).unwrap_or(0) as u64);
    }
    v
}

/// AIME answers are integers in `0..=999` by definition. An out-of-range
/// candidate is unparseable (counted wrong later), never clamped.
fn integer_in_range(v: u64) -> Option<u16> {
    if v <= 999 {
        Some(v as u16)
    } else {
        None
    }
}

/// The payload of the first `\boxed` that holds a run of digits:
/// `\boxed{463}` → `463`, `\boxed 463` → `463`. Returns `None` when no
/// `\boxed` carries a digit payload, so the caller can fall through.
fn first_boxed_digits(lower: &str) -> Option<&str> {
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("\\boxed") {
        let start = from + rel + "\\boxed".len();
        let rest = lower[start..].trim_start_matches([' ', '\t']);
        let payload: &str = if let Some(inner) = rest.strip_prefix('{') {
            match inner.find('}') {
                Some(end) => &inner[..end],
                None => "", // unclosed brace: no usable payload here
            }
        } else {
            // `\boxed N` form: the leading digit run.
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            &rest[..end]
        };
        if !payload.is_empty() && payload.chars().all(|c| c.is_ascii_digit()) {
            return Some(payload);
        }
        from = start;
    }
    None
}

/// The magnitude of the first standalone integer after the last `answer`
/// marker that is followed by one (scan every marker; the last valid one wins
/// — the same semantics as [`parse_letter`]). A marker is the standalone word
/// `answer` (case-insensitive, non-alphanumeric on both sides); `answer`
/// embedded in a larger word ("answers", "unanswered") does not create a
/// marker. Returns `None` when no marker has an integer after it.
fn last_marker_magnitude(lower: &str) -> Option<u64> {
    let bytes = lower.as_bytes();
    let needle = b"answer";
    let mut found: Option<u64> = None;
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after = i + needle.len();
            let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                if let Some(tok) = standalone_integer_tokens(&lower[after..]).next() {
                    found = Some(digits_to_magnitude(tok));
                }
            }
        }
        i += 1;
    }
    found
}

/// The magnitude of the last standalone integer on the last non-empty line.
fn last_line_magnitude(response: &str) -> Option<u64> {
    let line = response.lines().rev().find(|l| !l.trim().is_empty())?;
    standalone_integer_tokens(line)
        .last()
        .map(digits_to_magnitude)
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

    /// The next raw SplitMix64 state output. Public so the determinism
    /// guarantee is testable from any crate; sampling itself goes through
    /// [`SeededRng::below`] and [`SeededRng::shuffle`].
    pub fn next_u64(&mut self) -> u64 {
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
/// - When `n >= group_count`: at least one question per group, then the
///   remainder allocated proportionally to group size using the
///   largest-remainder method. Group sizes are hard caps: a group whose
///   quota is clipped by its size yields its share to the groups with
///   spare room, so the allocation always sums to exactly `n`.
/// - When `n < group_count`: pick `n` distinct groups at random and take
///   one question from each.
///
/// Within each group the draw is a seeded Fisher–Yates shuffle. The result
/// is deterministic for a given (`questions` order, `n`, `seed`). `n` is
/// clamped to `questions.len()`.
pub fn stratified_sample<T: QaPoolItem + Clone>(questions: &[T], n: usize, seed: u64) -> Vec<T> {
    let n = n.min(questions.len());
    if n == 0 {
        return Vec::new();
    }
    let mut rng = SeededRng::new(seed);

    // Group indices by group key, preserving first-seen group order.
    let mut group_order: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        match group_order.iter().position(|g| *g == q.group()) {
            Some(pos) => groups[pos].push(i),
            None => {
                group_order.push(q.group());
                groups.push(vec![i]);
            }
        }
    }
    let group_count = group_order.len();

    let mut allocation = vec![0usize; group_count];
    if n >= group_count {
        // Floor of 1 per group, remainder by largest-remainder proportion.
        for slot in allocation.iter_mut() {
            *slot = 1;
        }
        let remaining_target = n - group_count;
        let total: usize = groups.iter().map(|g| g.len()).sum();
        let mut assigned = 0usize;
        let mut remainders: Vec<(usize, u128)> = Vec::new();
        for (s, group) in groups.iter().enumerate() {
            // Quotas are computed against the ORIGINAL target; the per-group
            // take is capped at the group's size minus its guaranteed 1.
            let numer = remaining_target as u128 * group.len() as u128;
            let whole = (numer / total as u128) as usize;
            let take = whole.min(group.len() - 1);
            allocation[s] += take;
            assigned += take;
            remainders.push((s, numer % total as u128));
        }
        // Distribute any leftovers by largest fractional remainder,
        // water-filling in remainder order: passes repeat until every unit
        // is placed. One pass is not enough — a group whose proportional
        // quota was clipped by its size can leave more leftover than there
        // are groups with spare room, and the surplus belongs to whichever
        // groups still have capacity, highest remainder first. Because the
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
        // Fewer draws than groups: pick n distinct groups, one question each.
        let mut group_idx: Vec<usize> = (0..group_count).collect();
        rng.shuffle(&mut group_idx);
        for s in group_idx.into_iter().take(n) {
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

    /// Minimal pool item for exercising the generic machinery without an
    /// MMLU-specific fixture (MmluQuestion lives in `benchmark-mmlu`, which
    /// depends on this crate, not the other way round).
    #[derive(Debug, Clone, PartialEq)]
    struct Item {
        id: String,
        group: &'static str,
    }

    impl QaPoolItem for Item {
        fn id(&self) -> &str {
            &self.id
        }
        fn group(&self) -> &str {
            self.group
        }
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

    /// 10 groups × 50 items — the same shape as the MMLU sampler fixtures,
    /// which cover the real pool in `benchmark-mmlu`.
    fn pool() -> Vec<Item> {
        const GROUPS: [&str; 10] = [
            "subj0", "subj1", "subj2", "subj3", "subj4", "subj5", "subj6", "subj7", "subj8",
            "subj9",
        ];
        (0..10)
            .flat_map(|s| {
                (0..50).map(move |i| Item {
                    id: format!("{}-{i:04}", GROUPS[s]),
                    group: GROUPS[s],
                })
            })
            .collect()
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
    fn stratified_sample_covers_all_groups_with_floor() {
        let questions = pool();
        let sample = stratified_sample(&questions, 20, 7);
        assert_eq!(sample.len(), 20);
        let groups: std::collections::HashSet<_> = sample.iter().map(|q| q.group).collect();
        assert_eq!(
            groups.len(),
            10,
            "every group represented when n >= group_count"
        );
    }

    #[test]
    fn stratified_sample_small_n_picks_distinct_groups() {
        let questions = pool();
        let sample = stratified_sample(&questions, 5, 9);
        assert_eq!(sample.len(), 5);
        let groups: std::collections::HashSet<_> = sample.iter().map(|q| q.group).collect();
        assert_eq!(
            groups.len(),
            5,
            "one question per distinct group when n < group_count"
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

    /// The 4-letter wrapper must be exactly the A–D path of the generalized
    /// parser — the MMLU parser regression tests (in `benchmark-mmlu`) are
    /// the full proof; these guard the wiring itself.
    #[test]
    fn parse_answer_is_parse_letter_at_four_choices() {
        assert_eq!(parse_answer("The answer is (B) because..."), Some(1));
        assert_eq!(parse_answer("Answer: C"), Some(2));
        assert_eq!(parse_answer("D. Descends from heaven"), Some(3));
        assert_eq!(parse_answer("E"), None); // outside A–D
    }

    /// The accepted letter range follows `n_choices` (A..(A + n_choices)) in
    /// every extraction branch.
    #[test]
    fn parse_letter_bounds_follow_n_choices() {
        // Lone-letter branch.
        assert_eq!(parse_letter("D", 4), Some(3));
        assert_eq!(parse_letter("E", 4), None);
        assert_eq!(parse_letter("E", 5), Some(4));
        assert_eq!(parse_letter("J", 10), Some(9));
        assert_eq!(parse_letter("K", 10), None);
        // Marker branch.
        assert_eq!(parse_letter("The answer is J.", 4), None);
        assert_eq!(parse_letter("The answer is J.", 10), Some(9));
        // Letter-led branch.
        assert_eq!(parse_letter("J) all of the above", 4), None);
        assert_eq!(parse_letter("J) all of the above", 10), Some(9));
    }

    /// MMLU-Pro preview: the generalized range extends to E–J
    /// (`n_choices = 10`). Each shape mirrors a real-reply form from the MMLU
    /// parser regression suite, lifted to the ten-letter range.
    #[test]
    fn parse_letter_covers_e_to_j_shapes() {
        // "Answer: J" — marker branch.
        assert_eq!(parse_letter("Answer: J", 10), Some(9));
        // Bold, letter-led choice — MMLU's "**B. abelian group**" shape at J.
        assert_eq!(
            parse_letter(
                "**J. quadratic**\n\nThe discriminant decides the root count.",
                10
            ),
            Some(9)
        );
        // "J)" delimiter form.
        assert_eq!(parse_letter("J) none of the above", 10), Some(9));
        // Standalone emphasized letter.
        assert_eq!(parse_letter("**J**", 10), Some(9));
        // Lowercase letter-led choice.
        assert_eq!(parse_letter("j. the Riemann hypothesis", 10), Some(9));
    }

    /// The English article "a" is never an answer letter, even where A is in
    /// range (`n_choices = 10`) — the MMLU article-a rule carries over.
    #[test]
    fn parse_letter_article_a_not_an_answer_at_ten_choices() {
        assert_eq!(
            parse_letter("The answer is a well-established theorem", 10),
            None
        );
        // A genuine lowercase answer letter is still read (only "a" is skipped).
        assert_eq!(parse_letter("The answer is j.", 10), Some(9));
    }

    /// Range boundaries: letters outside `A..(A + n_choices)` are rejected, and
    /// the `min(26)` clamp keeps the alphabet as the ceiling without overflow.
    #[test]
    fn parse_letter_range_boundaries_and_alphabet_clamp() {
        // J is out of range at n_choices = 4 (MMLU A–D).
        assert_eq!(parse_letter("Answer: J", 4), None);
        // At n_choices = 26 the whole alphabet is valid; Z is the last letter.
        assert_eq!(parse_letter("The answer is Z.", 26), Some(25));
        // The min(26) clamp: an absurd n_choices cannot overflow or extend past
        // Z — Z is still the last accepted letter.
        assert_eq!(parse_letter("The answer is Z.", usize::MAX), Some(25));
        // Just below the alphabet: at n_choices = 25, Z (index 25) is excluded.
        assert_eq!(parse_letter("The answer is Z.", 25), None);
    }

    /// `\boxed{N}` and `\boxed N` — the competition convention models mimic —
    /// take priority. Leading zeros are accepted (`\boxed{0463}` = 463).
    #[test]
    fn parse_integer_answer_reads_boxed() {
        assert_eq!(parse_integer_answer(r"\boxed{463}"), Some(463));
        assert_eq!(
            parse_integer_answer(r"the final result is \boxed 463"),
            Some(463)
        );
        // Leading zeros: a padded answer is still the integer 463.
        assert_eq!(parse_integer_answer(r"\boxed{0463}"), Some(463));
        // Boxed wins over an earlier stray number and over any marker text.
        assert_eq!(
            parse_integer_answer(r"We compute 42 first, then \boxed{463}."),
            Some(463)
        );
    }

    /// The first standalone integer after the last `answer` marker.
    #[test]
    fn parse_integer_answer_reads_answer_marker() {
        assert_eq!(parse_integer_answer("The answer is 463"), Some(463));
        assert_eq!(parse_integer_answer("blah\nAnswer: 463\n"), Some(463));
        // Last valid marker wins.
        assert_eq!(
            parse_integer_answer("The answer is 463 ... wait, the answer is 464"),
            Some(464)
        );
        // "answers" (plural) is not a marker: a stray plural after the real
        // "answer is 47" must not steal it.
        assert_eq!(
            parse_integer_answer("The answer is 47. These answers are not 46."),
            Some(47)
        );
        // A stray "answer" with no integer after it must not steal the real one.
        assert_eq!(
            parse_integer_answer(
                "Final answer: 463. There is not enough information to answer this question."
            ),
            Some(463)
        );
    }

    /// Chain-of-thought replies: many intermediate integers, the final answer
    /// last — via the marker, or via the last non-empty line when there is no
    /// marker.
    #[test]
    fn parse_integer_answer_reads_cot_tail() {
        // Marker present: the integer after "answer" is the final one.
        assert_eq!(
            parse_integer_answer(
                "First, 2 × 3 = 6. Then 6 + 7 = 13. Finally, 13 × 2 = 26.\n\nThe answer is 26."
            ),
            Some(26)
        );
        // No marker: the last standalone integer on the last non-empty line.
        assert_eq!(
            parse_integer_answer("First, 2 × 3 = 6. Then 6 + 7 = 13. Finally, 13 × 2 = 26."),
            Some(26)
        );
    }

    /// An integer wrapped in emphasis/markdown near the tail resolves (the
    /// token split strips the decoration).
    #[test]
    fn parse_integer_answer_reads_emphasized_tail() {
        assert_eq!(
            parse_integer_answer("After simplifying, the answer is **463**."),
            Some(463)
        );
        assert_eq!(
            parse_integer_answer("Thus we conclude\n\n**463**"),
            Some(463)
        );
    }

    /// Out-of-range values are unparseable (→ wrong later), never clamped:
    /// AIME answers are 0–999 by definition.
    #[test]
    fn parse_integer_answer_rejects_out_of_range() {
        assert_eq!(parse_integer_answer(r"\boxed{1234}"), None);
        assert_eq!(parse_integer_answer("The answer is 1234"), None);
        assert_eq!(parse_integer_answer("The value is 1000."), None);
    }

    /// No integer anywhere → unparseable.
    #[test]
    fn parse_integer_answer_none_when_no_integer() {
        assert_eq!(parse_integer_answer(""), None);
        assert_eq!(parse_integer_answer("I do not know."), None);
        assert_eq!(parse_integer_answer("   \n  \n"), None);
    }

    /// Accepted-set membership: AIME problems sometimes accept secondary
    /// answers (`all_answers`). The future integer `grade()` dispatch wires
    /// this in.
    #[test]
    fn answer_accepted_set_membership() {
        // Singleton set.
        assert!(answer_accepted(463, &[463]));
        assert!(!answer_accepted(462, &[463]));
        // Multi-answer set accepts every accepted value.
        assert!(answer_accepted(46, &[46, 102]));
        assert!(answer_accepted(102, &[46, 102]));
        assert!(!answer_accepted(47, &[46, 102]));
        // Empty accepted set accepts nothing.
        assert!(!answer_accepted(463, &[]));
    }

    // ------------------------------------------------------------------
    // QaItem dispatch surface
    // ------------------------------------------------------------------

    /// A dispatch-surface MMLU item with the given answer index.
    fn mmlu_dispatch_item(answer: u8) -> MmluItem {
        MmluItem {
            id: "college_biology-0042".to_string(),
            subject: "college_biology".to_string(),
            question: "Question college_biology-0042?".to_string(),
            choices: vec!["a1".into(), "b2".into(), "c3".into(), "d4".into()],
            answer,
        }
    }

    /// The MMLU item carries the pool and prompt accessor behavior the
    /// dispatch surface builds on.
    #[test]
    fn mmlu_item_pool_and_prompt_accessors() {
        let item = mmlu_dispatch_item(2);
        assert_eq!(QaPoolItem::id(&item), "college_biology-0042");
        assert_eq!(QaPoolItem::group(&item), "college_biology");
        assert_eq!(item.answer_letter(), 'C');
        // The prompt surface sees the same values.
        assert_eq!(
            QaPromptItem::question_text(&item),
            "Question college_biology-0042?"
        );
        assert_eq!(QaPromptItem::choices(&item), item.choices.as_slice());
        assert_eq!(QaPromptItem::answer_letter(&item), 'C');
        assert_eq!(QaPromptItem::subject_header(&item), "college_biology");
        // The dispatch item exposes the pool identity too.
        let qa_item = QaItem::Mmlu(item);
        assert_eq!(QaPoolItem::id(&qa_item), "college_biology-0042");
        assert_eq!(QaPoolItem::group(&qa_item), "college_biology");
    }

    /// grade(): the MMLU letter grading — the same three outcomes the MMLU
    /// execution path grades with, through the dispatch surface.
    #[test]
    fn grade_mmlu_letter_grading() {
        let item = QaItem::Mmlu(mmlu_dispatch_item(1)); // expected B

        let correct = grade(&item, "The answer is (B) because...");
        assert!(correct.is_correct());
        assert_eq!(correct.parsed(), Some(QaParsed::Letter(1)));
        assert_eq!(
            correct,
            QaGrade::Correct {
                parsed: QaParsed::Letter(1),
                expected: QaExpected::Letter(1),
            }
        );

        let wrong = grade(&item, "Answer: D");
        assert!(!wrong.is_correct());
        assert_eq!(wrong.parsed(), Some(QaParsed::Letter(3)));
        assert_eq!(
            wrong,
            QaGrade::Wrong {
                parsed: QaParsed::Letter(3),
                expected: QaExpected::Letter(1),
            }
        );

        let unparseable = grade(&item, "I do not know.");
        assert!(!unparseable.is_correct());
        assert_eq!(unparseable.parsed(), None);
        assert_eq!(
            unparseable,
            QaGrade::Unparseable {
                expected: QaExpected::Letter(1),
            }
        );
    }

    /// The grading bound follows the item's choice count (4 for MMLU): a
    /// letter outside A–D is unparseable, exactly like the frozen
    /// `parse_answer` path.
    #[test]
    fn grade_mmlu_rejects_out_of_range_letters() {
        let item = QaItem::Mmlu(mmlu_dispatch_item(0));
        assert!(!grade(&item, "Answer: E").is_correct());
        assert_eq!(grade(&item, "Answer: E").parsed(), None);
    }

    /// qa_build_prompt() reproduces the frozen letter format byte-for-byte
    /// at both shot counts — the dispatch surface adds no prompt drift.
    #[test]
    fn qa_build_prompt_matches_the_frozen_letter_format() {
        let question = mmlu_dispatch_item(2);
        let item = QaItem::Mmlu(question.clone());

        // Zero-shot: no exemplars, no header.
        assert_eq!(qa_build_prompt(&item, 0, &[]), build_prompt(&question, &[]));

        // Five-shot: the generic builder over the same exemplars.
        let exemplars: Vec<MmluItem> = (0..5)
            .map(|i| MmluItem {
                id: format!("college_biology-000{i}"),
                subject: "college_biology".to_string(),
                question: format!("Exemplar question {i}?"),
                choices: vec!["a1".into(), "b2".into(), "c3".into(), "d4".into()],
                answer: 1,
            })
            .collect();
        let refs: Vec<&MmluItem> = exemplars.iter().collect();
        assert_eq!(
            qa_build_prompt(&item, 5, &refs),
            build_prompt(&question, &refs)
        );

        // The shot count gates the format: shots = 0 is zero-shot even if a
        // caller hands over exemplars (the executor never does — its
        // exemplar fetch is shot-counted too).
        assert_eq!(
            qa_build_prompt(&item, 0, &refs),
            build_prompt(&question, &[])
        );
    }

    /// `\boxed{1234}` is a committed answer: out of range it is unparseable
    /// with no fall-through to a later marker or line, wherever the box sits
    /// (the AIME integer contract the future grade() dispatch honors).
    #[test]
    fn boxed_out_of_range_is_committed_no_fall_through() {
        assert_eq!(
            parse_integer_answer(r"\boxed{1234} but the answer is 5"),
            None
        );
        assert_eq!(
            parse_integer_answer("the answer is 5 ... \\boxed{1000}"),
            None
        );
    }

    /// The AIME multi-answer acceptance the future integer grade() uses:
    /// set membership, e.g. 2022 AIME II #8 accepts both 80 and 81.
    #[test]
    fn aime_multi_answer_acceptance_example() {
        assert!(answer_accepted(80, &[80, 81]));
        assert!(answer_accepted(81, &[80, 81]));
        assert!(!answer_accepted(82, &[80, 81]));
    }

    /// Build a sampler fixture from (group, size) pairs, ids `{group}-{index:04}`.
    fn golden_pool(spec: &[(&'static str, usize)]) -> Vec<Item> {
        let mut v = Vec::new();
        for (group, size) in spec {
            for i in 0..*size {
                v.push(Item {
                    id: format!("{}-{i:04}", group),
                    group,
                });
            }
        }
        v
    }

    fn draw_ids(pool: &[Item], n: usize, seed: u64) -> Vec<String> {
        stratified_sample(pool, n, seed)
            .iter()
            .map(|q| q.id.clone())
            .collect()
    }

    /// Equivalence goldens: the generalized `stratified_sample` must reproduce
    /// the PRE-MOVE implementation (commit `88c268f`, `benchmark-mmlu`)
    /// bit-for-bit. These id-sequences were generated by running the old
    /// `stratified_sample` over these exact pools in a throwaway harness kept
    /// outside the repo, and are pinned here as the regression guard for the
    /// intricate allocation logic (floor-1, largest-remainder, water-filling)
    /// in any future refactor. The pre-existing exact-sum tests in
    /// `benchmark-mmlu` cover the same scenarios through the old concrete
    /// `&[MmluQuestion]` path; these goldens cover the generic `QaPoolItem`
    /// path.
    #[test]
    fn stratified_sample_matches_pre_move_goldens() {
        // Uneven group sizes — proportional largest-remainder + clipping.
        let uneven = golden_pool(&[("g0", 10), ("g1", 7), ("g2", 5), ("g3", 3), ("g4", 2)]);
        assert_eq!(
            draw_ids(&uneven, 27, 2024),
            vec![
                "g0-0009", "g0-0000", "g0-0006", "g0-0003", "g0-0004", "g0-0002", "g0-0005",
                "g0-0007", "g0-0008", "g0-0001", "g1-0004", "g1-0002", "g1-0001", "g1-0006",
                "g1-0000", "g1-0005", "g1-0003", "g2-0002", "g2-0003", "g2-0000", "g2-0004",
                "g2-0001", "g3-0001", "g3-0002", "g3-0000", "g4-0001", "g4-0000"
            ]
        );
        assert_eq!(
            draw_ids(&uneven, 26, 2024),
            vec![
                "g0-0009", "g0-0000", "g0-0006", "g0-0003", "g0-0004", "g0-0002", "g0-0005",
                "g0-0007", "g0-0008", "g1-0004", "g1-0002", "g1-0001", "g1-0006", "g1-0000",
                "g1-0005", "g1-0003", "g2-0002", "g2-0003", "g2-0000", "g2-0004", "g2-0001",
                "g3-0001", "g3-0002", "g3-0000", "g4-0001", "g4-0000"
            ]
        );
        assert_eq!(
            draw_ids(&uneven, 15, 2024),
            vec![
                "g0-0009", "g0-0000", "g0-0006", "g0-0003", "g0-0004", "g1-0004", "g1-0002",
                "g1-0001", "g2-0002", "g2-0003", "g2-0000", "g3-0001", "g3-0002", "g4-0001",
                "g4-0000"
            ]
        );
        assert_eq!(
            draw_ids(&uneven, 5, 2024),
            vec!["g0-0009", "g1-0004", "g2-0002", "g3-0001", "g4-0001"]
        );
        assert_eq!(draw_ids(&uneven, 1, 2024), vec!["g3-0000"]);
        // Uniform groups.
        let uniform = golden_pool(&[("g0", 6), ("g1", 6), ("g2", 6), ("g3", 6)]);
        assert_eq!(
            draw_ids(&uniform, 24, 2024),
            vec![
                "g0-0004", "g0-0000", "g0-0005", "g0-0003", "g0-0002", "g0-0001", "g1-0000",
                "g1-0003", "g1-0004", "g1-0002", "g1-0005", "g1-0001", "g2-0004", "g2-0002",
                "g2-0001", "g2-0003", "g2-0000", "g2-0005", "g3-0000", "g3-0004", "g3-0002",
                "g3-0003", "g3-0001", "g3-0005"
            ]
        );
        assert_eq!(
            draw_ids(&uniform, 12, 2024),
            vec![
                "g0-0004", "g0-0000", "g0-0005", "g1-0000", "g1-0003", "g1-0004", "g2-0004",
                "g2-0002", "g2-0001", "g3-0000", "g3-0004", "g3-0002"
            ]
        );
        assert_eq!(
            draw_ids(&uniform, 3, 2024),
            vec!["g0-0005", "g2-0005", "g3-0002"]
        );
        assert_eq!(draw_ids(&uniform, 1, 2024), vec!["g0-0005"]);
        // Many small groups — the n < group_count path.
        let many = golden_pool(&[
            ("g0", 2),
            ("g1", 2),
            ("g2", 2),
            ("g3", 2),
            ("g4", 2),
            ("g5", 2),
            ("g6", 2),
            ("g7", 2),
        ]);
        assert_eq!(
            draw_ids(&many, 16, 2024),
            vec![
                "g0-0000", "g0-0001", "g1-0001", "g1-0000", "g2-0000", "g2-0001", "g3-0000",
                "g3-0001", "g4-0001", "g4-0000", "g5-0000", "g5-0001", "g6-0000", "g6-0001",
                "g7-0001", "g7-0000"
            ]
        );
        assert_eq!(
            draw_ids(&many, 5, 2024),
            vec!["g1-0001", "g2-0001", "g4-0000", "g6-0000", "g7-0000"]
        );
        assert_eq!(draw_ids(&many, 2, 2024), vec!["g4-0001", "g7-0001"]);
        assert_eq!(draw_ids(&many, 1, 2024), vec!["g4-0001"]);
        // Single group.
        let single = golden_pool(&[("g0", 8)]);
        assert_eq!(
            draw_ids(&single, 8, 2024),
            vec![
                "g0-0004", "g0-0007", "g0-0001", "g0-0002", "g0-0006", "g0-0003", "g0-0000",
                "g0-0005"
            ]
        );
        assert_eq!(
            draw_ids(&single, 4, 2024),
            vec!["g0-0004", "g0-0007", "g0-0001", "g0-0002"]
        );
        assert_eq!(draw_ids(&single, 1, 2024), vec!["g0-0004"]);
        // Size-1 groups force clipping (take capped at len-1 = 0) → water-filling.
        let tiny = golden_pool(&[("g0", 5), ("g1", 1), ("g2", 3), ("g3", 1)]);
        assert_eq!(
            draw_ids(&tiny, 10, 2024),
            vec![
                "g0-0003", "g0-0004", "g0-0000", "g0-0002", "g0-0001", "g1-0000", "g2-0000",
                "g2-0001", "g2-0002", "g3-0000"
            ]
        );
        assert_eq!(
            draw_ids(&tiny, 8, 2024),
            vec![
                "g0-0003", "g0-0004", "g0-0000", "g1-0000", "g2-0000", "g2-0001", "g2-0002",
                "g3-0000"
            ]
        );
        assert_eq!(
            draw_ids(&tiny, 4, 2024),
            vec!["g0-0003", "g1-0000", "g2-0000", "g3-0000"]
        );
        assert_eq!(draw_ids(&tiny, 2, 2024), vec!["g0-0004", "g3-0000"]);
    }
}
