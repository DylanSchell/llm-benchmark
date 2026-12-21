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

The synthetic agent identity (`direct`) for MMLU runs: the benchmark harness
itself calls the model's OpenAI-compatible chat endpoint directly — no agent
CLI, no sandbox container. MMLU results measure the model, not an agent
harness, so every MMLU result belongs to `direct`.

## MMLU accuracy ranking

The dedicated MMLU view: models ranked by correctness rate over MMLU
questions, isolated from polyglot `/compare` and `/scoring` (whose metrics
are speed-oriented).