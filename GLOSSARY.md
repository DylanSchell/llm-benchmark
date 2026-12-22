# Glossary

## MMLU

Measuring Massive Multitask Language Understanding: a frozen, MIT-licensed
multiple-choice benchmark (57 subjects, ≥100 questions each). In this
repository it is one benchmark category alongside polyglot, aoc2015 and sweb.

## MMLU question pool

The full MMLU test split (14,042 questions) embedded in the repository. It is
the source of every question the MMLU category can run; runs draw from it
rather than carrying their own copies.

## MMLU question

A single multiple-choice item from the pool (question text, four choices
A–D, one correct letter). It is the unit that is queued, run and scored in
the MMLU category — one question, one run, one result.

## MMLU exemplar

A solved MMLU question drawn from the dev split (5 per subject), used only to
build few-shot prompts. Dev rows are used only as prompt exemplars: they are
not added to or sampled from the test question pool, and are never run or
scored. Upstream question text may duplicate across subjects, and split-local
IDs must not be treated as globally unique.

## MMLU shots

The number of exemplars placed before a question in the prompt: 0 (zero-shot)
or 5 (the paper-standard 5-shot). Selected per run on the run page.

## Direct agent

The synthetic agent identity (`direct`) for the QA categories (MMLU, GPQA
Diamond, MMLU-Pro, AIME): the benchmark harness itself calls the model's
OpenAI-compatible chat endpoint directly — no agent CLI, no sandbox
container. QA results measure the model, not an agent harness, so every QA
result belongs to `direct`.

## MMLU accuracy ranking

The dedicated MMLU view: models ranked by correctness rate over MMLU
questions, isolated from polyglot `/compare` and `/scoring` (whose metrics
are speed-oriented).

## QA categories

The four correctness-only benchmark categories that run on the direct
completion path — `mmlu`, `gpqa`, `mmlupro`, `aime` (`AgentResult::is_qa()`):
graded inline by correctness alone, each ranked on its own accuracy page,
and excluded from the Exercism `/compare` and `/scoring` views.

## GPQA Diamond

A frozen 198-question graduate-level multiple-choice benchmark (A–D choices
across Biology, Chemistry, Physics; CC-BY-4.0 data). In this repository it is
one benchmark category (`gpqa`), run via the direct endpoint under `direct`.
The choice shuffle is frozen at build time (pinned in `qa.lock.yaml`), so a
run draws nothing at runtime.

## MMLU-Pro

A frozen 12,032-question multiple-choice benchmark extending MMLU to 3–10
options over 14 categories. Its license is recorded MIT, with a binding
stemez attribution caveat surfaced distinctly on its ranking page. In this
repository it is one benchmark category (`mmlupro`), run via the direct
endpoint under `direct`, in zero-shot or five-shot CoT mode.

## AIME

The American Invitational Mathematics Examination problems from 1983–2025:
1,020 problems with integer answers (0–999), AIME I/II sittings. MAA material
with no open license — research/internal use only. In this repository it is
one benchmark category (`aime`), run via the direct endpoint under `direct`.

## qa_* result fields

The additive, optional result fields the three QA categories beyond MMLU
record: `qa_graded` (carries a grading verdict), `qa_shots` (MMLU-Pro's 0/5-
shot mode; 0 for GPQA and AIME, which sample nothing), `qa_seed` (in the
schema but never recorded — no QA category draws at runtime), and `qa_year`/
`qa_part` (AIME's competition year and sitting). MMLU keeps its own
`mmlu_graded`/`mmlu_shots`/`mmlu_seed` fields.