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
    Truncated parametrize ids in tests.json (whitespace-cut by the upstream
    extractor, e.g. "test_x[ACCEPTS:") resolve by prefix against the log's
    full nodeids, worst status across matching variants.
  - django runtests.py (unittest -v2): "test_x (mod.Cls) ... ok|FAIL|ERROR|skipped …"
                     Tests with a docstring print it on its own status line
                     ("<docstring first line> ... ok") — and SWE-bench's django
                     tests.json lists exactly those docstring lines (and subTest
                     descriptions) as ids, so both shapes resolve directly.
                     subTest results print as "test_x (mod.Cls) [desc] …"; the
                     parent test's status is the worst of its subtest statuses.
                     Detection: any tests.json id of the form "test_x (…)".

Verdict (strict on purpose — these results feed the benchmark, so a FALSE
"RESOLVED" is the worst possible outcome):
  RESOLVED iff  the eval log contains the '>>>>> End Test Output' sentinel (it was
  not truncated/timed out)  AND  FAIL_TO_PASS is non-empty and every F2P test
  PASSED  AND  no P2P test is FAILED, ERROR, XFAIL or XPASS.
  P2P ids that are MISSING (not observed in the log) are TOLERATED but listed
  in the note: pytest's grouped skip lines ("SKIPPED [N] loc: reason") carry no
  node id and eval.sh's -rA (no -v) emits no per-test skip lines, so tests the
  official image also skips -- e.g. matplotlib SVG-comparison tests, which need
  an SVG renderer the official environment.yml does not provide (verified
  against the pinned task recipes: no xvfb/pytest-mpl/SVG renderer anywhere in
  the official Dockerfile/eval.sh/environment.yml) -- are unattributable and
  would flag faithful images forever. F2P strictness is untouched, so broken
  images (e.g. whole-module collection errors, where F2P tests never run)
  still come back UNRESOLVED.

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

# pytest colorizes status lines depending on the instance's pytest/plugin
# config (astropy 5.3.dev emits \x1b[32mPASSED\x1b[0m with bold nodeids, while
# other instances in the same repo are plain). Strip CSI sequences before
# parsing so every runner sees clean text -- a colored "PASSED" that fails
# the ^PASSED regex grades as MISSING, i.e. a false UNRESOLVED.
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")

# sympy bin/test PyTestReporter statuses -> normalized grade status. It writes
# "ok"/"F"/"E"/"s" and never the literal "FAIL".
SYMPY_STATUS = {"ok": "PASSED", "F": "FAILED", "E": "ERROR", "s": "SKIPPED"}

# unittest verbose (django runtests.py) status token -> normalized grade status.
UNITSTATUS_PREFIX = (
    ("unexpected success", "XPASS"),
    ("expected failure", "XFAIL"),
    ("skipped", "SKIPPED"),
)


def _unit_status(token):
    """Map a unittest verbose status token to the normalized grade status."""
    t = token.strip()
    if t == "ok":
        return "PASSED"
    if t == "FAIL":
        return "FAILED"
    if t == "ERROR":
        return "ERROR"
    for prefix, norm in UNITSTATUS_PREFIX:
        if t.startswith(prefix):
            return norm
    return None


# Severity ranking for aggregating subTest results into a parent test status.
# Worst-of: any ERROR/FAIL anywhere in a test's lines makes the test not-clean.
_STATUS_RANK = {"PASSED": 0, "SKIPPED": 1, "XFAIL": 2, "XPASS": 2,
                "FAILED": 3, "ERROR": 4}

_DJ_PROPER = re.compile(r"^(test_\w+) \(([^)\s]+)\)")
_DJ_STATUS = re.compile(r"\.\.\.\s+(unexpected success.*|expected failure.*"
                        r"|skipped.*|ok|FAIL|ERROR)\s*$")
_DJ_FAILHDR = re.compile(r"^(FAIL|ERROR):\s+(test_\w+) \(([^)\s]+)\)")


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


def _record_worst(store, tid, status):
    # Only real nodeids (contain '::' or a path '/') are recorded: some
    # tests.json files carry extractor garbage -- pytest progress markers like
    # '[100%]' or '[' captured as ids by the upstream extraction (seen in
    # pytest-dev__pytest-5227). Recording/prefix-matching those would let a
    # bare '[' match arbitrary log entries; garbage ids simply resolve to
    # MISSING (tolerated-with-note like unattributable skips).
    if ("::" not in tid) and ("/" not in tid):
        return
    prev = store.get(tid)
    if prev is None or _STATUS_RANK[status] > _STATUS_RANK[prev]:
        store[tid] = status


def grade_pytest(log, ids):
    """pytest: prefix 'PASSED <nodeid>[ - <message>]' or suffix '<nodeid> PASSED'.

    Status lines are collected for EVERY nodeid (not just listed ids), then
    listed ids resolve in two steps:
      1. exact nodeid match;
      2. prefix match for TRUNCATED parametrize ids -- SWE-bench's test-id
         extraction split nodeids on whitespace, so "test_x[ACCEPTS: [ '-' |
         ...]-...]" is stored as "test_x[ACCEPTS:" (cut at the first space
         inside the brackets; 14 matplotlib/marshmallow instances in the
         pinned Lite set). Every log variant sharing the prefix contributes,
         worst status wins (strict: one failed variant fails the id).
    Unresolvable ids come back MISSING.
    """
    statuses = {}
    pre = re.compile(r"^(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\s+(.+?)\s*$")
    suf = re.compile(r"^(.+?)\s+(PASSED|FAILED|SKIPPED|ERROR|XPASS|XFAIL)\b")
    for line in log.splitlines():
        s = line.strip()
        m = pre.match(s)
        if m:
            # pytest 8.x appends " - <message>" to FAILED/ERROR summary lines;
            # recover the bare nodeid so the failure is not lost as MISSING.
            _record_worst(statuses, m.group(2).split(" - ", 1)[0], m.group(1))
            continue
        m = suf.match(s)
        if m:
            # \b, not $: per-test skip lines carry a trailing "(reason)".
            _record_worst(statuses, m.group(1), m.group(2))
    out = {}
    for tid in ids:
        if tid in statuses:
            out[tid] = statuses[tid]
            continue
        if (("::" in tid) or ("/" in tid)) and "[" in tid \
                and tid.count("[") > tid.count("]"):
            matches = [st for nid, st in statuses.items() if nid.startswith(tid)]
            if matches:
                out[tid] = max(matches, key=lambda s: _STATUS_RANK[s])
                continue
        out[tid] = "MISSING"
    return out


def grade_django(log, ids):
    """django runtests.py (unittest -v2): per-test and docstring/subTest lines.

    Ids in tests.json are either "test_x (mod.Cls)" (proper), the first line of
    a test docstring, or a subTest description — all three shapes appear on the
    log's status lines ("... ok|FAIL|ERROR|skipped ..."), so each id resolves
    directly. A test with subTests aggregates to the worst subTest status.
    Unresolvable ids come back MISSING (strict: counts against RESOLVED).

    Log shapes (verified against real eval logs, e.g. django__django-11133):
      test_x (cls) ... ok                      no docstring, status inline
      test_x (cls)\n<docstring> ... ok          docstring: status rides its line
      test_x (cls) ... <stdout noise>\nok        unittest writes description+' ... '
                                              to stderr; django's setup prints to
                                              stdout; with 2>&1 the flush can land
                                              between them, orphaning the status
                                              onto a later line. A test id line
                                              without an inline status stays
                                              PENDING until the next status line.
      test_x (cls) [desc] ... ok               subTest result (only on failure
                                              does unittest emit '[...]' lines;
                                              FAIL:/ERROR: headers carry the
                                              parent id and are parsed too)
    """
    idset = set(ids)
    by_proper = {}    # "test_x (mod.Cls)" -> worst status seen
    by_doc = {}       # docstring first line / subTest desc -> worst status

    def record(store, key, status):
        if status is None:
            return
        prev = store.get(key)
        if prev is None or _STATUS_RANK[status] > _STATUS_RANK[prev]:
            store[key] = status

    pending = None      # proper id whose status line has not been seen yet
    pending_doc = None  # its docstring, when the status line was orphaned
    for line in log.splitlines():
        # FAIL:/ERROR: traceback headers (also catch subTest failures whose
        # parent line scrolled by; the header carries the proper id).
        m = _DJ_FAILHDR.match(line)
        if m:
            kind = "FAILED" if m.group(1) == "FAIL" else "ERROR"
            record(by_proper, f"{m.group(2)} ({m.group(3)})", kind)
            continue
        m = _DJ_PROPER.match(line)
        if m:
            proper = f"{m.group(1)} ({m.group(2)})"
            rest = line[m.end():]
            # subTest line: "... [desc] ... STATUS" — desc feeds by_doc too.
            sub = re.match(r"\s*\[(.*)\]\s*\.\.\.\s*(.+?)\s*$", rest)
            if sub:
                st = _unit_status(sub.group(2))
                record(by_proper, proper, st)
                if sub.group(1) in idset:
                    record(by_doc, sub.group(1), st)
                pending = None
                continue
            st_m = _DJ_STATUS.search(rest)
            if st_m:
                record(by_proper, proper, _unit_status(st_m.group(1)))
                pending = None
                continue
            # No inline status: either "... <noise>" with the status orphaned
            # by interleaved stdout, or a bare id line whose docstring follows.
            # Either way the next status line resolves it.
            stripped = rest.strip()
            pending = proper if (stripped == "" or stripped.startswith("...")) else None
            pending_doc = None
            continue
        # Non-test line: a status line (docstring or orphaned status token)?
        st_m = _DJ_STATUS.search(line)
        if st_m:
            st = _unit_status(st_m.group(1))
            text = line[:st_m.start()].strip()
            if text and text in idset:
                record(by_doc, text, st)
            if pending:
                # Docstring-line shape: the status also belongs to the pending
                # proper id (tests.json may list either form for the same test).
                record(by_proper, pending, st)
                pending = None
                pending_doc = None
            continue
        m = re.match(r"^(.+?)\s*\.\.\.\s", line)
        if m and pending:
            # "<docstring> ... <noise>": the status was orphaned by interleaved
            # stdout (e.g. django__django-14580's "#24155 - Tests ordering of
            # imports. ... Testing against Django installed..."). Remember the
            # docstring so the orphaned status below resolves both ids; noise
            # texts simply never match an id and are dropped at resolution.
            pending_doc = m.group(1).strip()
            continue
        stripped = line.strip()
        if pending and (stripped in ("ok", "FAIL", "ERROR")
                        or stripped.startswith(("skipped", "expected failure",
                                                "unexpected success"))):
            st = _unit_status(stripped)
            record(by_proper, pending, st)
            if pending_doc and pending_doc in idset:
                record(by_doc, pending_doc, st)
            pending = None
            pending_doc = None
        # else: interleaved stdout noise ("Importing application ...", system
        # checks, locale-gen "... done", ...) — never a status we act on.

    out = {}
    for tid in ids:
        if tid in by_proper:
            out[tid] = by_proper[tid]
        elif tid in by_doc:
            out[tid] = by_doc[tid]
        else:
            out[tid] = "MISSING"
    return out


def detect_runner(f2p, p2p):
    """pytest nodeids contain '::' or '/'; django ids look like "test_x (Cls)";
    sympy bin/test names are bare dotted paths."""
    ids = list(f2p) + list(p2p)
    if any(_DJ_PROPER.match(x) for x in ids):
        return "django"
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
    # (0 == 0) and grade an untested instance RESOLVED — require a real list.
    # An EMPTY PASS_TO_PASS is legitimate upstream (8 instances in the pinned
    # Lite set, e.g. django__django-13321): the task curator found no stable
    # regression tests, and the official harness grades those with nothing to
    # check on the P2P side. Keep them, but say so in the note.
    if not isinstance(f2p, list) or not isinstance(p2p, list) or not f2p:
        return {"iid": iid,
                "error": "tests.json needs a non-empty FAIL_TO_PASS list"}

    # Per-arch P2P override (config/p2p-overrides.json): platform-sensitive
    # tests that fail IDENTICALLY before and after the golden patch on this
    # architecture do not meet the P2P definition ("passes both pre- and
    # post-patch"), so they are removed here -- a recorded data fix, not a
    # grader tolerance. Upstream precedent: green-hand-shandong/swe-bench-lite-
    # arm64 dropped the same matplotlib image-comparison tests from P2P.
    # F2P lists are never touched; an id listed but absent from P2P is an error.
    ovr_note = None
    ov_path = Path(__file__).resolve().parent / "config" / "p2p-overrides.json"
    if ov_path.is_file():
        try:
            ov_all = json.loads(ov_path.read_text())
        except json.JSONDecodeError as e:
            return {"iid": iid, "error": f"bad config/p2p-overrides.json: {e}"}
        ov = ov_all.get(iid)
        if isinstance(ov, dict):
            removed = ov.get("remove_p2p", [])
            miss = [x for x in removed if x not in p2p]
            if miss:
                return {"iid": iid, "error":
                        f"p2p-overrides.json lists id(s) absent from P2P: {miss}"}
            rs = set(removed)
            p2p = [x for x in p2p if x not in rs]
            ovr_note = (f"P2P override removed {len(removed)} platform-sensitive "
                        f"test(s), see config/p2p-overrides.json: "
                        + ", ".join(removed))

    log = ANSI_RE.sub("", log_path.read_text(errors="replace"))
    runner = detect_runner(f2p, p2p)
    grader = {"sympy": grade_sympy, "pytest": grade_pytest,
              "django": grade_django}[runner]
    fres = grader(log, f2p)
    pres = grader(log, p2p)
    f_ok = sum(1 for v in fres.values() if v == "PASSED")
    f_fail = [k for k, v in fres.items() if v != "PASSED"]
    p_ok = sum(1 for v in pres.values() if v == "PASSED")
    p_skip = sum(1 for v in pres.values() if v == "SKIPPED")
    # P2P FAILED/ERROR/XFAIL/XPASS block RESOLVED. MISSING P2P ids do not --
    # they are tolerated-with-note (see module docstring: unattributable
    # upstream skips). A missing F2P test still fails the instance (f_ok <
    # len(f2p)), so silently-broken images remain UNRESOLVED.
    p_bad = [k for k, v in pres.items()
             if v not in ("PASSED", "SKIPPED", "MISSING")]
    p_missing = [k for k, v in pres.items() if v == "MISSING"]
    sentinel_ok = END_SENTINEL in log
    note = None if sentinel_ok else \
        f"eval log lacks '{END_SENTINEL}' sentinel (truncated or timed out)"
    if not p2p:
        note = (note + "; " if note else "") + \
            "empty PASS_TO_PASS (upstream task definition) -- no regression check"
    if p_missing:
        shown = ", ".join(p_missing[:8])
        if len(p_missing) > 8:
            shown += f" (+{len(p_missing) - 8} more)"
        note = (note + "; " if note else "") + \
            f"{len(p_missing)} P2P id(s) not observed in log -- tolerated as " + \
            f"upstream skips (verify not silent breakage): {shown}"
    if runner == "django":
        # Cross-check the runtests.py summary: a FAILED summary with every
        # listed id still passing means an UNLISTED module test failed — the
        # verdict stays strict, the note tells the reviewer where to look.
        m = re.search(r"^Ran (\d+) tests?", log, re.M)
        ran = m.group(1) if m else "?"
        if re.search(r"^FAILED \(", log, re.M):
            det = re.search(r"^FAILED \(([^)]*)\)", log, re.M).group(1)
            note = (note + "; " if note else "") + \
                f"runtests summary FAILED ({det}); Ran {ran} tests"
        elif re.search(r"^OK\b", log, re.M):
            pass  # clean summary; nothing to add
        else:
            note = (note + "; " if note else "") + \
                f"no runtests.py summary line found (Ran {ran}?)"
    if ovr_note:
        note = (note + "; " if note else "") + ovr_note
    resolved = sentinel_ok and f_ok == len(f2p) and not p_bad
    return {
        "iid": iid, "runner": runner, "note": note,
        "f2p_total": len(f2p), "f2p_ok": f_ok, "f2p_fail": f_fail,
        "p2p_total": len(p2p), "p2p_ok": p_ok, "p2p_skip": p_skip,
        "p2p_bad": p_bad, "p2p_missing": p_missing,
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
