#!/usr/bin/env python3
"""Grade golden-validation eval logs against each instance's tests.json.

Reads the eval log produced by the official eval.sh (run inside a container with
gold.patch applied) and decides, per instance, whether every FAIL_TO_PASS test
passed and no PASS_TO_PASS test regressed.

Runner output shapes handled (detected from the tests.json id format, not the
instance name, so it generalizes past the pilot's three repos):
  - sympy bin/test:  "<name> ok" / "<name> F" / "<name> E" / "<name> s"
                     (the final test line may carry a right-aligned [OK]/[FAIL])
  - pytest prefix:   "PASSED <nodeid>" / "FAILED <nodeid> - <message>"
                     (matplotlib -rA short summary)
  - pytest suffix:   "<nodeid> PASSED"  (astropy -vv console_output_style=classic)

Verdict (strict on purpose — these results feed the benchmark, so a FALSE
"RESOLVED" is the worst possible outcome):
  RESOLVED iff  the eval log contains the '>>>>> End Test Output' sentinel (it was
  not truncated/timed out)  AND  FAIL_TO_PASS is non-empty and every F2P test
  PASSED  AND  every P2P test is accounted for as PASSED or SKIPPED.
  A P2P test that is MISSING (not parsed / not run), FAILED, ERROR, XFAIL or
  XPASS makes the instance UNRESOLVED. Skips are tolerated; nothing else is.

Usage:
  grade.py --eval-dir DIR --tests-root DIR --instances-file FILE [--json OUT]
where DIR/eval contains <iid>.eval.log and DIR/tests contains <iid>/tests.json.
Exit 0 if all instances RESOLVED, else 1.
"""
import argparse
import json
import re
import sys
from pathlib import Path

# eval.sh emits ": '>>>>> End Test Output'" after the test command; under its
# `set -x` that line is echoed into the log. Absence => truncated or timed out.
END_SENTINEL = ">>>>> End Test Output"

# sympy bin/test PyTestReporter statuses -> normalized grade status. It writes
# "ok"/"F"/"E"/"s" and never the literal "FAIL".
SYMPY_STATUS = {"ok": "PASSED", "F": "FAILED", "E": "ERROR", "s": "SKIPPED"}


def grade_sympy(log, ids):
    """sympy bin/test: '<name> ok|F|E|s', optionally with a trailing [OK]/[FAIL]."""
    results = {}
    pat = re.compile(r"^(\S+)\s+(ok|F|E|s)\b")
    for line in log.splitlines():
        # leaving_filename() right-aligns a "[OK]"/"[FAIL]" marker on the last test
        # line; strip it (and its padding) before matching.
        s = re.sub(r"\s*\[(OK|FAIL)\]\s*$", "", line.strip())
        m = pat.match(s)
        if m:
            results[m.group(1)] = SYMPY_STATUS[m.group(2)]
    return {tid: results.get(tid, "MISSING") for tid in ids}


def grade_pytest(log, ids):
    """pytest: prefix 'PASSED <nodeid>[ - <message>]' or suffix '<nodeid> PASSED'."""
    idset = set(ids)
    results = {}
    pre = re.compile(r"^(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s+(.+?)\s*$")
    suf = re.compile(r"^(.+?)\s+(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s*$")
    for line in log.splitlines():
        s = line.strip()
        m = pre.match(s)
        if m:
            tid = m.group(2)
            if tid not in idset:
                # pytest 8.x appends " - <message>" to FAILED/ERROR summary lines;
                # recover the bare nodeid so the failure is not lost as MISSING.
                tid = tid.split(" - ", 1)[0]
            if tid in idset:
                results[tid] = m.group(1)
                continue
        m = suf.match(s)
        if m and m.group(1) in idset:
            results[m.group(1)] = m.group(2)
    return {tid: results.get(tid, "MISSING") for tid in ids}


def detect_runner(f2p, p2p):
    """pytest nodeids contain '::' or '/'; sympy bin/test names are bare."""
    ids = list(f2p) + list(p2p)
    if any(("::" in x) or ("/" in x) for x in ids):
        return "pytest"
    return "sympy"


def grade_instance(iid, eval_dir, tests_root):
    """Return a result dict, or one carrying an 'error'/'note' key."""
    tj_path = tests_root / iid / "tests.json"
    log_path = eval_dir / f"{iid}.eval.log"
    if not tj_path.is_file():
        return {"iid": iid, "error": f"no tests.json at {tj_path}"}
    if not log_path.is_file():
        return {"iid": iid, "error": f"no eval log at {log_path}"}
    try:
        tj = json.loads(tj_path.read_text())
    except json.JSONDecodeError as e:
        return {"iid": iid, "error": f"bad tests.json: {e}"}

    f2p = tj.get("FAIL_TO_PASS")
    p2p = tj.get("PASS_TO_PASS")
    # A missing/empty FAIL_TO_PASS would make "all F2P passed" vacuously true
    # (0 == 0) and grade an untested instance RESOLVED. Require real lists.
    if not isinstance(f2p, list) or not isinstance(p2p, list) or not f2p or not p2p:
        return {"iid": iid,
                "error": "tests.json needs non-empty FAIL_TO_PASS and PASS_TO_PASS lists"}

    log = log_path.read_text(errors="replace")
    runner = detect_runner(f2p, p2p)
    grader = grade_sympy if runner == "sympy" else grade_pytest
    fres = grader(log, f2p)
    pres = grader(log, p2p)
    f_ok = sum(1 for v in fres.values() if v == "PASSED")
    f_fail = [k for k, v in fres.items() if v != "PASSED"]
    p_ok = sum(1 for v in pres.values() if v == "PASSED")
    p_skip = sum(1 for v in pres.values() if v == "SKIPPED")
    # P2P is acceptable only if PASSED or SKIPPED. MISSING (parse/truncation),
    # FAILED, ERROR, XFAIL and XPASS all mean "not cleanly resolved".
    p_bad = [k for k, v in pres.items() if v not in ("PASSED", "SKIPPED")]
    sentinel_ok = END_SENTINEL in log
    note = None if sentinel_ok else \
        f"eval log lacks '{END_SENTINEL}' sentinel (truncated or timed out)"
    resolved = sentinel_ok and f_ok == len(f2p) and not p_bad
    return {
        "iid": iid, "runner": runner, "note": note,
        "f2p_total": len(f2p), "f2p_ok": f_ok, "f2p_fail": f_fail,
        "p2p_total": len(p2p), "p2p_ok": p_ok, "p2p_skip": p_skip, "p2p_bad": p_bad,
        "verdict": "RESOLVED" if resolved else "UNRESOLVED",
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--eval-dir", required=True, help="dir containing <iid>.eval.log files")
    ap.add_argument("--tests-root", required=True, help="dir containing <iid>/tests.json")
    ap.add_argument("--instances-file", help="file with one instance ID per line")
    ap.add_argument("--ids", nargs="+", help="explicit instance IDs")
    ap.add_argument("--json", dest="json_out", help="write machine-readable results here")
    args = ap.parse_args()

    if args.ids:
        iids = args.ids
    elif args.instances_file:
        iids = [s.strip() for s in Path(args.instances_file).read_text().splitlines()
                if s.strip() and not s.strip().startswith("#")]
    else:
        sys.exit("error: provide --ids or --instances-file")

    eval_dir = Path(args.eval_dir)
    tests_root = Path(args.tests_root)
    rows = [grade_instance(iid, eval_dir, tests_root) for iid in iids]

    print(f"{'instance':40} {'runner':7} {'F2P':>9} {'P2P':>16} {'verdict':>11}")
    print("-" * 88)
    all_resolved = True
    for r in rows:
        if "error" in r:
            print(f"{r['iid']:40} {'-':7} {'-':>9} {'-':>16} {'ERROR':>11}")
            print(f"{'':40} error: {r['error']}")
            all_resolved = False
            continue
        fstr = f"{r['f2p_ok']}/{r['f2p_total']}" + (f" FAIL={r['f2p_fail']}" if r["f2p_fail"] else "")
        pstr = (f"{r['p2p_ok']}/{r['p2p_total']}"
                + (f" skip={r['p2p_skip']}" if r["p2p_skip"] else "")
                + (f" BAD={r['p2p_bad']}" if r["p2p_bad"] else ""))
        print(f"{r['iid']:40} {r['runner']:7} {fstr:>9} {pstr:>16} {r['verdict']:>11}")
        if r.get("note"):
            print(f"{'':40} note: {r['note']}")
        all_resolved = all_resolved and r["verdict"] == "RESOLVED"
    print("-" * 88)
    print(f"OVERALL: {'ALL RESOLVED' if all_resolved else 'SOME UNRESOLVED/ERROR'}")

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(rows, indent=2) + "\n")

    sys.exit(0 if all_resolved else 1)


if __name__ == "__main__":
    main()
