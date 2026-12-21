#!/usr/bin/env python3
"""One-shot converter: cais/mmlu parquet splits -> committed JSONL + manifest.

Regenerates `crates/benchmark-mmlu/data/{test,dev}.jsonl` and
`crates/benchmark-mmlu/data/manifest.json` from the frozen upstream parquet
files. This is NOT part of the build; run it manually only when deliberately
re-pinning the dataset. The committed JSONL is load-bearing benchmark content
(see docs/adr/0001-commit-mmlu-dataset.md) and is guarded by the sha256
verification test in `src/dataset.rs` — any regeneration changes benchmark
content and must be reviewed as such.

Upstream: https://huggingface.co/datasets/cais/mmlu (MIT, frozen since 2020).
Download the pinned files, e.g. (revision from the manifest):

    curl -L -o test.parquet \
      "https://huggingface.co/datasets/cais/mmlu/resolve/<revision>/all/test-00000-of-00001.parquet"
    curl -L -o dev.parquet \
      "https://huggingface.co/datasets/cais/mmlu/resolve/<revision>/all/dev-00000-of-00001.parquet"

Usage:
    uv run --with pyarrow python3 scripts/to_jsonl.py \
        --test test.parquet --dev dev.parquet \
        [--revision <upstream-commit>] [--out data/]
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import pathlib
import sys

# Frozen defaults; override with --revision when re-pinning upstream.
DEFAULT_REVISION = "c30699e8356da336a370243923dbaf21066bb9fe"

EXPECTED = {
    "test": {"questions": 14_042, "subjects": 57},
    "dev": {"questions": 285, "subjects": 57, "per_subject": 5},
}

ID_INDEX_WIDTH = 4  # largest upstream subject (professional_law) has 1,534 questions


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def convert(parquet_path: pathlib.Path, split: str) -> tuple[list[dict], dict[str, int]]:
    """Read one parquet split, validate it, and return (rows, subject_counts)."""
    import pyarrow.parquet as pq

    table = pq.read_table(parquet_path)
    cols = table.column_names
    if cols != ["question", "subject", "choices", "answer"]:
        sys.exit(f"{split}: unexpected parquet columns {cols}")

    data = table.to_pylist()
    per_subject: collections.Counter[str] = collections.Counter()
    seen_ids: set[str] = set()
    rows: list[dict] = []
    for row in data:
        subject = row["subject"]
        question = row["question"]
        choices = row["choices"]
        answer = row["answer"]
        if not subject or not subject.strip():
            sys.exit(f"{split}: empty subject in row {row!r}")
        if not isinstance(question, str) or not question.strip():
            sys.exit(f"{split}: empty question in subject {subject!r}")
        if not isinstance(choices, list) or len(choices) != 4:
            sys.exit(f"{split}: subject {subject!r} has {choices!r}, expected 4 choices")
        if any(not isinstance(c, str) or not c.strip() for c in choices):
            sys.exit(f"{split}: empty choice in subject {subject!r}: {choices!r}")
        if not isinstance(answer, int) or isinstance(answer, bool) or not 0 <= answer <= 3:
            sys.exit(f"{split}: bad answer {answer!r} in subject {subject!r}")
        index = per_subject[subject]
        per_subject[subject] += 1
        qid = f"{subject}-{index:0{ID_INDEX_WIDTH}d}"
        if qid in seen_ids:
            sys.exit(f"{split}: duplicate id {qid}")
        seen_ids.add(qid)
        rows.append(
            {
                "id": qid,
                "subject": subject,
                "question": question,
                "choices": choices,
                "answer": answer,
            }
        )

    exp = EXPECTED[split]
    if len(rows) != exp["questions"]:
        sys.exit(f"{split}: expected {exp['questions']} questions, got {len(rows)}")
    if len(per_subject) != exp["subjects"]:
        sys.exit(f"{split}: expected {exp['subjects']} subjects, got {len(per_subject)}")
    if max(per_subject.values()) >= 10 ** ID_INDEX_WIDTH:
        sys.exit(f"{split}: subject larger than {ID_INDEX_WIDTH}-digit index space")
    if "per_subject" in exp:
        bad = {s: n for s, n in per_subject.items() if n != exp["per_subject"]}
        if bad:
            sys.exit(f"{split}: subjects without exactly {exp['per_subject']} questions: {bad}")
    return rows, dict(per_subject)


def write_jsonl(rows: list[dict], path: pathlib.Path) -> None:
    with path.open("w", encoding="utf-8", newline="\n") as f:
        for row in rows:
            f.write(json.dumps(row, ensure_ascii=False, separators=(",", ":")))
            f.write("\n")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--test", required=True, type=pathlib.Path)
    ap.add_argument("--dev", required=True, type=pathlib.Path)
    ap.add_argument("--revision", default=DEFAULT_REVISION)
    ap.add_argument(
        "--out",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parent.parent / "data",
    )
    args = ap.parse_args()

    out: pathlib.Path = args.out
    out.mkdir(parents=True, exist_ok=True)

    test_rows, test_counts = convert(args.test, "test")
    dev_rows, dev_counts = convert(args.dev, "dev")

    test_path = out / "test.jsonl"
    dev_path = out / "dev.jsonl"
    write_jsonl(test_rows, test_path)
    write_jsonl(dev_rows, dev_path)

    # Informational: dev and test are distinct questions upstream; report any
    # question-text overlap so a future re-pin cannot silently introduce it.
    test_texts = {r["question"] for r in test_rows}
    overlap = sum(1 for r in dev_rows if r["question"] in test_texts)

    manifest = {
        "schema": 1,
        "dataset": "cais/mmlu",
        "license": "MIT",
        "note": (
            "Frozen upstream dataset (unchanged since 2020). Regenerate with "
            "scripts/to_jsonl.py; the sha256 verification test in src/dataset.rs "
            "guards these files against accidental edits."
        ),
        "upstream": {
            "repository": "https://huggingface.co/datasets/cais/mmlu",
            "revision": args.revision,
            "test": {
                "path": "all/test-00000-of-00001.parquet",
                "sha256": sha256_file(args.test),
            },
            "dev": {
                "path": "all/dev-00000-of-00001.parquet",
                "sha256": sha256_file(args.dev),
            },
        },
        "id_scheme": (
            "{subject}-{index:04}: the question's 0-based position within its "
            "subject, in upstream parquet row order. Unique within a split; "
            "test and dev count independently (dev questions are never queued)."
        ),
        "committed": {
            "test": {
                "file": "test.jsonl",
                "sha256": sha256_file(test_path),
                "questions": len(test_rows),
                "subjects": len(test_counts),
            },
            "dev": {
                "file": "dev.jsonl",
                "sha256": sha256_file(dev_path),
                "questions": len(dev_rows),
                "subjects": len(dev_counts),
                "exemplars_per_subject": EXPECTED["dev"]["per_subject"],
            },
        },
        "converter": "scripts/to_jsonl.py",
    }
    manifest_path = out / "manifest.json"
    manifest_path.write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8", newline="\n"
    )

    print(f"wrote {test_path} ({len(test_rows)} questions, {len(test_counts)} subjects)")
    print(f"wrote {dev_path} ({len(dev_rows)} questions, {len(dev_counts)} subjects)")
    print(f"wrote {manifest_path}")
    print(f"dev/test question-text overlap: {overlap}")


if __name__ == "__main__":
    main()