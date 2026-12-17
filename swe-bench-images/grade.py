#!/usr/bin/env python3
"""Grade golden-validation eval logs against each instance's tests.json.

Reads the eval log produced by the official eval.sh (run inside a container with
gold.patch applied) and decides, per instance, whether every FAIL_TO_PASS test
passed. PASS_TO_PASS is reported for completeness (a P2P regression is flagged).

Runner output shapes handled (detected from the tests.json id format, not the
instance name, so it generalizes past the pilot's three repos):
  - sympy bin/test:  "<name> ok" / "<name> FAIL"        (bare test names)
  - pytest prefix:   "PASSED <nodeid>"                  (matplotlib -rA summary)
  - pytest suffix:   "<nodeid> PASSED"                  (astropy -vv classic style)

Verdict: RESOLVED iff every FAIL_TO_PASS test passed AND no PASS_TO_PASS test
FAILED/ERRORED. Skips are tolerated (a root-user chmod skip is expected).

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

PYSTAT = {"PASSED", "FAILED", "SKIPPED", "ERROR", "XPASS", "XFAIL"}


def grade_sympy(log, ids):
    """sympy bin/test: lines like 'test__aresame ok' or 'test_foo FAIL'."""
    results = {}
    pat = re.compile(r"^(\S+)\s+(ok|FAIL)\s*$")
    for line in log.splitlines():
        m = pat.match(line.strip())
        if m:
            results[m.group(1)] = m.group(2)
    out = {}
    for tid in ids:
        r = results.get(tid)
        out[tid] = "PASSED" if r == "ok" else ("FAILED" if r == "FAIL" else "MISSING")
    return out


def grade_pytest(log, ids):
    """pytest: prefix 'PASSED <nodeid>' or suffix '<nodeid> PASSED'."""
    idset = set(ids)
    results = {}
    pre = re.compile(r"^(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s+(.+?)\s*$")
    suf = re.compile(r"^(.+?)\s+(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s*$")
    for line in log.splitlines():
        s = line.strip()
        m = pre.match(s)
        if m and m.group(2) in idset:
            results[m.group(2)] = m.group(1)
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
    """Return a result dict, or one carrying an 'error' key."""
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
    f2p = tj.get("FAIL_TO_PASS", [])
    p2p = tj.get("PASS_TO_PASS", [])
    log = log_path.read_text(errors="replace")
    runner = detect_runner(f2p, p2p)
    grader = grade_sympy if runner == "sympy" else grade_pytest
    fres = grader(log, f2p)
    pres = grader(log, p2p)
    f_ok = sum(1 for v in fres.values() if v == "PASSED")
    f_fail = [k for k, v in fres.items() if v != "PASSED"]
    p_ok = sum(1 for v in pres.values() if v == "PASSED")
    p_skip = sum(1 for v in pres.values() if v == "SKIPPED")
    p_fail = [k for k, v in pres.items() if v in ("FAILED", "ERROR")]
    resolved = (f_ok == len(f2p)) and not p_fail
    return {
        "iid": iid, "runner": runner,
        "f2p_total": len(f2p), "f2p_ok": f_ok, "f2p_fail": f_fail,
        "p2p_total": len(p2p), "p2p_ok": p_ok, "p2p_skip": p_skip, "p2p_fail": p_fail,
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
                + (f" FAIL={r['p2p_fail']}" if r["p2p_fail"] else ""))
        print(f"{r['iid']:40} {r['runner']:7} {fstr:>9} {pstr:>16} {r['verdict']:>11}")
        all_resolved = all_resolved and r["verdict"] == "RESOLVED"
    print("-" * 88)
    print(f"OVERALL: {'ALL RESOLVED' if all_resolved else 'SOME UNRESOLVED/ERROR'}")

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(rows, indent=2) + "\n")

    sys.exit(0 if all_resolved else 1)


if __name__ == "__main__":
    main()
