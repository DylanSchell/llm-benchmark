#!/usr/bin/env python3
"""Derive aarch64-missing conda package removals for SWE-bench Lite instances and
record them in config/extra-fixes.json (data, not code), so convert.py applies them
and the fixes survive context regeneration.

Adapted from green-hand-shandong/swe-bench-lite-arm64 scripts/fix-env-missing.py.
Two deliberate differences from the original:

  1. OUTPUT TARGET. green-hand edits Dockerfile.<iid> in place; that is lost every
     time convert.py rewrites work/contexts/<iid>/Dockerfile from the original task.
     We instead emit {old, new} removal entries into extra-fixes.json, which
     convert_text() applies to the ORIGINAL text before pin relaxation. The fixes
     are therefore data: auditable, diffable, and idempotent across re-converts.

  2. CHANNELS. green-hand's solver pulls miniconda from the Tsinghua (TUNA) mirror.
     This pipeline builds from official sources only (repo.anaconda.com, pypi.org),
     so the solver uses the official aarch64 miniconda installer. Solve results are
     channel-dependent; deriving against the channels we actually build with is the
     only way the recorded removals are guaranteed to fix OUR builds.

The removal algorithm is unchanged: trial-solve the instance's environment.yml in a
throwaway container, parse PackagesNotFoundError for the exact packages conda cannot
find, drop those lines from the env, and retry (bounded rounds) until it solves.

Usage:
  solve-missing.py --tasks-root work/tasks/tasks --fixes config/extra-fixes.json \
      [--contexts-dir work/contexts] [--rounds 3] [--dry-run] IID [IID ...]

Requires: docker (arm64 host), the instance's converted context OR its original task
Dockerfile (the env heredoc is identical in both modulo pin relaxation).
"""
import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

# Official aarch64 miniconda -- same installer convert.py swaps into the Dockerfile.
MC_INSTALL = (
    "apt-get update -qq >/dev/null 2>&1;"
    " apt-get install -y -qq wget bzip2 >/dev/null 2>&1;"
    " wget -q https://repo.anaconda.com/miniconda/Miniconda3-py311_23.11.0-2-Linux-aarch64.sh -O /tmp/mc.sh;"
    " bash /tmp/mc.sh -b -p /opt/mc >/dev/null 2>&1"
)
SOLVER_IMAGE = "python:3.12-slim-bookworm"
SOLVE_TIMEOUT = 500   # seconds for one conda env create inside the container
RUN_TIMEOUT = 700     # docker run wall-clock cap

# Matches the inner environment.yml heredoc written by the task Dockerfile.
# Identical shape to green-hand's regex; our converter preserves the heredoc.
ENV_RE = re.compile(
    r"cat <<'EOF_\w+'[^\n]*\n(.*?)\nprefix: /opt/miniconda3/envs/testbed\n", re.S)


def extract_env(dockerfile_text):
    m = ENV_RE.search(dockerfile_text)
    return m.group(1) if m else None


def trial_solve(env_text):
    """Run conda env create in a throwaway container. Return (solved, missing_pkgs).

    ``missing_pkgs`` are the bare package names (no version) that conda could not
    satisfy, drawn from EITHER failure class our channels produce:

      * ``PackagesNotFoundError`` -- the package/version is absent from the channels.
      * ``LibMambaUnsatisfiableError`` / ``nothing provides requested X`` -- the
        package exists but its version constraint cannot be met on linux-aarch64.

    green-hand's original parsed only the first class. On the official channels we
    build with, the dominant failure is the second (e.g. sklearn's
    ``nothing provides requested pyqt 5.9.2``), so parsing only PackagesNotFound
    would derive zero removals and report a false "solved". We therefore extract
    requested/required package names from both.

    Success is detected strictly: the environment must actually be created (the
    "Executing transaction ... done" / activation-hint footer), NOT merely the
    presence of the substring "done" -- conda prints
    "Collecting package metadata ... done" before a solve that then fails, which
    made a lenient substring check false-positive.
    """
    with tempfile.NamedTemporaryFile("w", suffix=".yml", delete=False) as fh:
        fh.write(env_text)
        env_path = fh.name
    try:
        cmd = [
            "docker", "run", "--rm",
            "-v", f"{env_path}:/root/environment.yml:ro",
            SOLVER_IMAGE, "bash", "-c",
            MC_INSTALL + f"; timeout {SOLVE_TIMEOUT} /opt/mc/bin/conda env create "
                         f"-f /root/environment.yml 2>&1; echo CONDA_EXIT=$?",
        ]
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=RUN_TIMEOUT)
        out = r.stdout
    finally:
        Path(env_path).unlink(missing_ok=True)

    # Strict success: conda prints "CONDA_EXIT=0" only when env create succeeded.
    # Fall back to the activation footer for older conda that lacks our echo.
    solved = bool(re.search(r"CONDA_EXIT=0\b", out)) or (
        "To activate this environment" in out and "Unsatisfiable" not in out
        and "PackagesNotFound" not in out)
    if solved:
        return True, []

    missing = set()
    # Class 1: PackagesNotFoundError block -- "  - pkg=version" lines.
    in_block = False
    for line in out.splitlines():
        if "PackagesNotFoundError" in line:
            in_block = True
            continue
        if in_block:
            if line.startswith("  - "):
                missing.add(line.strip().split("=")[0])
            elif line.strip() and not line.startswith("  - "):
                in_block = False
    # Class 2: "nothing provides requested X" / "needed by" lines (UnsatisfiableError).
    for m in re.finditer(r"nothing provides requested (\S+?)[\s*]", out):
        missing.add(m.group(1))
    for m in re.finditer(r"nothing provides (\S+?)\s+needed by", out):
        missing.add(m.group(1))
    # Class 2b: "package X-Y requires ..." -- the conflicting package itself is the
    # one to drop (e.g. "package libntlm-1.8-... requires libgcc >=15").
    for m in re.finditer(r"package (\S+?)-\S+\s+requires", out):
        missing.add(m.group(1))
    # Class 2c: top-level "|- pkg VERSION** is not installable because there are no
    # viable options" -- packages with NO viable aarch64 build at all. These carry no
    # "requires" clause (the failure is absence, not conflict), so 2a/2b miss them;
    # sklearn's libgfortran4/libopenblas/libxml2/pillow all surface this way.
    for m in re.finditer(r"[|\u251c\u2514]\S*\s+(\S+?)\s+\S+\*\*\s+is not installable", out):
        missing.add(m.group(1))

    return False, sorted(missing)


def derive_removals(iid, tasks_root, contexts_dir, rounds):
    """Iteratively solve+remove until the env solves. Return (removals, status).

    removals: list of (exact_line_in_original, pkg) tuples discovered.
    status: 'solved' | 'still-failing' | 'no-env' | 'solve-crash'
    """
    # Prefer the converted context (post pin-relaxation) so we solve what we build.
    ctx_df = Path(contexts_dir) / iid / "Dockerfile"
    src_df = Path(tasks_root) / iid / "Dockerfile"
    df_path = ctx_df if ctx_df.is_file() else src_df
    if not df_path.is_file():
        return [], "no-env"

    original = df_path.read_text(errors="replace")
    env = extract_env(original)
    if env is None:
        return [], "no-env"

    # Work against a mutable copy of the env text; track which ORIGINAL lines to remove.
    # We remove by package name using the same line-level regex green-hand uses, but we
    # record the concrete original line so extra-fixes.json can do an exact replace.
    working = env
    discovered = {}   # pkg -> exact line text (with trailing \n) present in original
    for _ in range(rounds):
        solved, missing = trial_solve(working)
        if solved:
            return sorted(discovered.values(), key=lambda x: x), "solved"
        if not missing:
            return sorted(discovered.values(), key=lambda x: x), "solve-crash"
        for pkg in missing:
            base = pkg.split("=")[0]
            # Remove from the working env (conda dep line and pip line).
            working = re.sub(rf"^  - {re.escape(base)}=.*\n", "", working, flags=re.M)
            working = re.sub(r"^      - {re.escape(base)}==.*\n", "", working, flags=re.M)
            # Find the EXACT conda line in the ORIGINAL text (pre-relaxation, 3-part pin)
            # so the extra-fixes entry matches what convert_text sees.
            if base not in discovered:
                m = re.search(rf"^(  - {re.escape(base)}=\S+)\n", original, flags=re.M)
                if m:
                    discovered[base] = m.group(1) + "\n"
    return sorted(discovered.values(), key=lambda x: x), "still-failing"


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tasks-root", required=True)
    ap.add_argument("--fixes", required=True, help="path to config/extra-fixes.json")
    ap.add_argument("--contexts-dir", default="work/contexts")
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--dry-run", action="store_true",
                    help="derive removals and print them; do not write extra-fixes.json")
    ap.add_argument("iids", nargs="+")
    args = ap.parse_args()

    fixes_path = Path(args.fixes)
    data = json.loads(fixes_path.read_text()) if fixes_path.is_file() else {}

    why_default = ("Derived by solve-missing.py (adapted from green-hand "
                   "fix-env-missing.py): conda cannot resolve this package on "
                   "linux-aarch64 against the official channels we build with "
                   "(PackagesNotFoundError). Removed so the env solves; verify no "
                   "F2P/P2P test imports it.")

    changed = 0
    for iid in args.iids:
        removals, status = derive_removals(iid, args.tasks_root, args.contexts_dir,
                                           args.rounds)
        print(f"[{iid}] status={status} removals={len(removals)}", file=sys.stderr)
        for line in removals:
            print(f"    - {line.strip()!r}", file=sys.stderr)
        if status in ("solved", "still-failing") and removals:
            existing = {f.get("old") for f in data.get(iid, [])}
            entries = data.setdefault(iid, [])
            for line in removals:
                if line in existing:
                    continue
                entries.append({"old": line, "new": "", "why": why_default})
                changed += 1
        if status == "still-failing":
            print(f"[{iid}] WARNING: still failing after {args.rounds} rounds",
                  file=sys.stderr)

    if not args.dry_run:
        fixes_path.write_text(json.dumps(data, indent=2) + "\n")
        print(f"wrote {changed} new removal entries to {fixes_path}", file=sys.stderr)
    else:
        print(f"[dry-run] would write {changed} entries", file=sys.stderr)


if __name__ == "__main__":
    main()
