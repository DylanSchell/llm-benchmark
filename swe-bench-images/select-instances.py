#!/usr/bin/env python3
"""Resolve a set of SWE-bench instance IDs for the image pipeline.

Selection sources (mutually exclusive, checked in this priority order):
  --ids a b c        explicit instance IDs
  --instances FILE   file with one instance ID per line ('#' comments allowed)
  --dataset NAME     expand a dataset to its member instances by scanning the
                     task repo's tasks/*/task.yaml `datasets:` field. NAME is a
                     friendly alias (lite, verified, full/bench) or a full
                     datasets[] string (SWE-bench/SWE-bench_Lite).

Dataset membership is read from the task repo itself -- the single source of
truth -- so there is no HuggingFace download and no parquet/pandas dependency.
Stdlib only: the `datasets:` field is a simple YAML block list, parsed
line-by-line (the system python3 here has no pyyaml).

Output: one instance ID per line on stdout; the count goes to stderr.
"""
import argparse
import sys
from pathlib import Path

# Friendly alias -> the exact string that appears in task.yaml datasets[].
DATASET_ALIASES = {
    "lite": "SWE-bench/SWE-bench_Lite",
    "verified": "SWE-bench/SWE-bench_Verified",
    "full": "SWE-bench/SWE-bench",
    "bench": "SWE-bench/SWE-bench",
}


def parse_datasets(text):
    """Return the datasets[] list from a task.yaml body (line-based, no pyyaml).

    Handles the block form::

        datasets:
        - SWE-bench/SWE-bench
        - SWE-bench/SWE-bench_Lite

    and, defensively, an inline form ``datasets: [a, b]``.
    """
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if not line.startswith("datasets:"):
            continue
        rest = line[len("datasets:"):].strip()
        if rest.startswith("["):
            items = []
            for part in rest.strip("[]").split(","):
                part = part.strip().strip("'\"")
                if part:
                    items.append(part)
            return items
        items = []
        for j in range(i + 1, len(lines)):
            lj = lines[j]
            if lj.startswith("- "):
                items.append(lj[2:].strip().strip("'\""))
            else:
                break
        return items
    return []


def select_from_dataset(tasks_root, dataset):
    ds = DATASET_ALIASES.get(dataset.lower(), dataset)
    iids = []
    for task_dir in sorted(p for p in tasks_root.iterdir() if p.is_dir()):
        ty = task_dir / "task.yaml"
        if not ty.is_file():
            continue
        if ds in parse_datasets(ty.read_text(errors="replace")):
            iids.append(task_dir.name)
    if not iids:
        sys.stderr.write(
            f"error: dataset {ds!r} matched no instances under {tasks_root}\n"
            f"       (is the task repo fetched? does {tasks_root} exist?)\n"
        )
        sys.exit(2)
    return iids


def select_from_file(path):
    iids = []
    for line in Path(path).read_text().splitlines():
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        iids.append(s)
    return iids


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--ids", nargs="+", help="explicit instance IDs")
    src.add_argument("--instances", help="file with one instance ID per line")
    src.add_argument("--dataset", help="dataset alias (lite/verified/full) or full datasets[] string")
    ap.add_argument("--tasks-root", required=True, help="path to <task-repo>/tasks (the dir of <iid>/ subdirs)")
    ap.add_argument("--out", help="also write the resolved IDs to this file")
    args = ap.parse_args()

    tasks_root = Path(args.tasks_root)
    if args.ids:
        iids = args.ids
    elif args.instances:
        iids = select_from_file(args.instances)
    else:
        if not tasks_root.is_dir():
            sys.stderr.write(f"error: --tasks-root not a directory: {tasks_root}\n")
            sys.exit(2)
        iids = select_from_dataset(tasks_root, args.dataset)

    if not iids:
        sys.stderr.write("error: resolved zero instances\n")
        sys.exit(2)

    for iid in iids:
        print(iid)
    if args.out:
        Path(args.out).write_text("\n".join(iids) + "\n")
    sys.stderr.write(f"resolved {len(iids)} instance(s)\n")


if __name__ == "__main__":
    main()
