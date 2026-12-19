#!/usr/bin/env python3
"""Convert SWE-bench task-repo Dockerfiles for native arm64 builds.

Port of green-hand-shandong/swe-bench-lite-arm64 scripts/arm_convert.py (the
adaptation-log-verified recipe), adjusted for direct official-source builds:

  - official package sources (repo.anaconda.com, pypi.org) instead of TUNA mirrors
  - `defaults` channel kept: repo.anaconda.com/pkgs/main/linux-aarch64/repodata.json
    exists, so defaults + conda-forge can both serve aarch64
  - direct github clones instead of a local bare-mirror COPY (the task Dockerfiles
    clone the repo inside the build; nothing is COPYed from the build context)
  - freshness guards (TARGET_EPOCH / COMMIT_COUNT) removed -- required for live
    clones, since commits after base_commit exist by definition now

For each instance the WHOLE task dir is copied into the build context (so the
eval assets -- gold.patch, eval.sh, tests.json -- sit beside the Dockerfile for
golden validation), then the Dockerfile is rewritten from the ORIGINAL amd64
text (never from an already-converted file, so re-runs are idempotent).

Per-instance extra fixes live in config/extra-fixes.json (data, not code) so the
documented adaptations can grow without touching this script.

Usage:
  convert.py --tasks-root <repo>/tasks --contexts-dir <dir> --fixes <json> IID [IID ...]
"""
import argparse
import json
import re
import shutil
import sys
from pathlib import Path


def load_fixes(path):
    """Load {iid: [{old,new}, ...]} from JSON, ignoring '_' comment keys."""
    if not path:
        return {}
    data = json.loads(Path(path).read_text())
    return {k: v for k, v in data.items() if not k.startswith("_")}


def fixes_for(iid, fixes, target="Dockerfile"):
    """Fixes whose optional `file` field matches `target`.

    Entries without a `file` field target the Dockerfile, so every historical
    entry keeps working untouched. `eval.sh` runs the SAME editable install as
    the image build for pip-based repos (astroid), so a build-only fix would
    produce an image that builds but fails at grading time.
    """
    return [f for f in fixes.get(iid, []) if f.get("file", "Dockerfile") == target]


def apply_fixes(s, iid, fixes, notes, warnings, target="Dockerfile"):
    """Apply the per-instance documented fixes to text `s`."""
    for fix in fixes_for(iid, fixes, target):
        old, new = fix["old"], fix["new"]
        if old not in s:
            warnings.append(f"extra-fix anchor missing ({target}): {old!r}")
        s = s.replace(old, new)
    return s


def convert_text(s, iid, fixes, notes, warnings):
    """Apply the arm64 adaptation to Dockerfile text `s`. Mutates notes/warnings."""
    # 1. platform: the upstream Dockerfile pins `FROM --platform=linux/amd64`. We
    #    STRIP the flag rather than rewriting it to arm64: a constant --platform on
    #    FROM trips BuildKit's FromPlatformFlagConstDisallowed warning on every
    #    build. The arch is a property of the BUILD, not the base image, so
    #    build-images.sh passes `docker build --platform=linux/arm64` instead.
    #    (All 323 Lite Dockerfiles are single-stage with no `AS` aliases, so there
    #    is no per-stage platform ambiguity to resolve.)
    if "FROM --platform=linux/amd64" in s:
        s = s.replace("FROM --platform=linux/amd64 ", "FROM ")
        s = s.replace("FROM --platform=linux/amd64\n", "FROM\n")
        notes.append("platform->build-flag")
    else:
        warnings.append("no amd64 platform pin found")

    # 2. miniconda x86_64 -> aarch64 (same official anaconda URL, same version)
    s2 = re.sub(
        r"(https://repo\.anaconda\.com/miniconda/Miniconda3-[\w.\-]+)Linux-x86_64\.sh",
        r"\1Linux-aarch64.sh",
        s,
    )
    if s2 != s:
        notes.append("miniconda->aarch64")
        s = s2
    else:
        warnings.append("no x86_64 miniconda URL found")

    # 3/4. conda channels + environment.yml channels: UNCHANGED (defaults has
    #      linux-aarch64 repodata; conda-forge is appended by the original RUN).
    # 6.   pip index: UNCHANGED (pypi.org is canonical and reachable).
    # 7.   git clone: UNCHANGED (direct github; guards removed in step 8).

    # per-instance documented fixes (from config/extra-fixes.json)
    s = apply_fixes(s, iid, fixes, notes, warnings, "Dockerfile")

    # 5. conda build-pin relaxation: 3-part (=name=version=buildstring) -> 2-part,
    #    line-level (green-hand's lesson: never range-match across nested heredocs).
    #    `==` pip pins cannot match this regex (three \S+ separated by single =
    #    chars cannot align with ==), so pip sections are untouched.
    def fix_line(m):
        parts = m.group(2).split("=")
        if len(parts) >= 2:
            return f"{m.group(1)}{parts[0]}={'='.join(parts[1:2])}"
        return m.group(0)

    s, n_relax = re.subn(r"^(  - )(\S+=\S+=\S+)$", fix_line, s, flags=re.M)
    notes.append(f"pins relaxed: {n_relax}")

    # 8. freshness guards -- green-hand's three regexes ...
    s = re.sub(
        r"\nAFTER_TIMESTAMP=.*?COMMIT_COUNT=.*?\[ \"\$COMMIT_COUNT\" -eq 0 \] \|\| exit 1\n",
        "\n", s, flags=re.S)
    s = re.sub(r"\nTARGET_TIMESTAMP=.*?TARGET_EPOCH=.*?\n", "\n", s, flags=re.S)
    s = re.sub(r"\nfor tag in .*?git tag -d.*?\n", "\n", s, flags=re.S)
    # ... plus a safety net: any leftover guard assignment line would abort the
    # build under `set -u` (undefined variable) or fail the stale-commit check.
    s, n_net = re.subn(
        r"^(TARGET_TIMESTAMP|TARGET_EPOCH|AFTER_TIMESTAMP|COMMIT_COUNT)=.*\n?",
        "", s, flags=re.M)
    s = s.replace('[ "$COMMIT_COUNT" -eq 0 ] || exit 1\n', "")
    notes.append(f"guard lines removed: regexes+net({n_net})")

    # 9. COPY mirror injection: N/A (direct-clone mode, nothing to COPY).
    return s


def convert_one(iid, tasks_root, contexts_dir, fixes, force=False):
    src_dir = tasks_root / iid
    src_df = src_dir / "Dockerfile"
    if not src_df.is_file():
        raise SystemExit(f"error: no source Dockerfile for {iid} at {src_df}")

    ctx_dir = contexts_dir / iid
    # Copy the whole task dir (assets for golden validation) into the context.
    if ctx_dir.exists():
        if force:
            shutil.rmtree(ctx_dir)
        # dirs_exist_ok merges/overwrites so re-runs refresh assets in place.
        shutil.copytree(src_dir, ctx_dir, dirs_exist_ok=True)
    else:
        shutil.copytree(src_dir, ctx_dir)

    notes, warnings = [], []
    orig = src_df.read_text(errors="replace")
    converted = convert_text(orig, iid, fixes, notes, warnings)
    (ctx_dir / "Dockerfile").write_text(converted)

    # eval.sh gets its OWN pass over eval-targeted fixes. It is copied verbatim
    # above, so without this the grading-time install would still carry whatever
    # the image build had to work around (e.g. astroid's PEP 660 backend).
    eval_src = ctx_dir / "eval.sh"
    eval_changed = False
    if eval_src.is_file() and fixes_for(iid, fixes, "eval.sh"):
        eval_orig = eval_src.read_text(errors="replace")
        eval_new = apply_fixes(eval_orig, iid, fixes, notes, warnings, "eval.sh")
        if eval_new != eval_orig:
            eval_src.write_text(eval_new)
            eval_changed = True
            notes.append("eval.sh patched")

    if converted == orig and not eval_changed:
        warnings.append("no changes applied -- inspect manually")

    status = "OK" if not warnings else "WARN"
    print(f"[{iid}] {status}: {'; '.join(notes)}")
    for w in warnings:
        print(f"[{iid}]   warn: {w}", file=sys.stderr)
    return converted != orig, warnings


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tasks-root", required=True, help="path to <task-repo>/tasks (dir of <iid>/ subdirs)")
    ap.add_argument("--contexts-dir", required=True, help="output dir; one <iid>/ context per instance")
    ap.add_argument("--fixes", help="path to config/extra-fixes.json")
    ap.add_argument("--force", action="store_true", help="delete and re-copy an existing context first")
    ap.add_argument("--strict", action="store_true", help="treat warnings (missing anchor, no platform pin, no change) as errors")
    ap.add_argument("iids", nargs="+", help="instance IDs to convert")
    args = ap.parse_args()

    tasks_root = Path(args.tasks_root)
    contexts_dir = Path(args.contexts_dir)
    contexts_dir.mkdir(parents=True, exist_ok=True)
    if not tasks_root.is_dir():
        sys.exit(f"error: --tasks-root not a directory: {tasks_root}")
    fixes = load_fixes(args.fixes)

    changed_any = False
    strict_fail = False
    for iid in args.iids:
        try:
            changed, warnings = convert_one(iid, tasks_root, contexts_dir, fixes, args.force)
        except SystemExit as e:
            sys.exit(str(e))
        changed_any = changed_any or changed
        if warnings:
            strict_fail = True

    if args.strict and strict_fail:
        sys.exit("error: --strict set and one or more instances produced warnings")
    if not changed_any and not strict_fail:
        print("warning: no Dockerfile was modified for any instance", file=sys.stderr)


if __name__ == "__main__":
    main()
