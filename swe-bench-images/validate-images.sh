#!/usr/bin/env bash
# validate-images.sh — prove the grader discriminates, in BOTH directions.
#
# Running the gold patch and seeing RESOLVED proves almost nothing on its own:
# a grader that returns RESOLVED unconditionally would pass that test too. So
# each instance is run twice against the SAME image:
#
#   oracle    apply gold.patch, then eval.sh   -> expect RESOLVED
#   negative  run eval.sh with NO patch        -> expect UNRESOLVED
#
# eval.sh applies the TEST patch itself, so the negative run executes the very
# same tests against the unmodified (still buggy) tree. FAIL_TO_PASS is by
# definition supposed to fail there. A negative run that comes back RESOLVED is
# a FALSE POSITIVE — the worst possible outcome for a benchmark, since it would
# silently credit models that solved nothing — so it is reported loudly and
# fails the run rather than being folded into a count.
#
# Both directions are graded by grade.py, the same strict grader the golden
# check uses, so the two verdicts are directly comparable.
#
# Usage:
#   ./validate-images.sh [options] [IID ...]
#
# Options:
#   --direction MODE    both (default) | oracle | negative
#   --instances FILE    instance list, one IID per line
#   --eval-timeout SEC  per eval.sh run (default GOLDEN_EVAL_TIMEOUT)
#   --jobs N            validate N instances concurrently (default 1)
#   --pull              pull missing images from REGISTRY instead of skipping
#   --keep              keep containers after the run for inspection
#   --dry-run           validate prerequisites and print the plan; change nothing
#   -h, --help          show this help
#
# Exit 0 only if every instance produced the expected verdict in every direction.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=config/defaults.env
source "${SCRIPT_DIR}/config/defaults.env"

WORK_DIR="${WORK_DIR:-${SCRIPT_DIR}/work}"
LOGS_DIR="${WORK_DIR}/logs"
CONTEXTS_DIR="${WORK_DIR}/contexts"
INSTANCES_FILE="${WORK_DIR}/instances.txt"
GOLD_DIR="${LOGS_DIR}/golden"
NEG_DIR="${LOGS_DIR}/negative"

DIRECTION="both"
EVAL_TIMEOUT="${GOLDEN_EVAL_TIMEOUT:-1800}"
JOBS=1
PULL=0
KEEP=0
DRY_RUN=0
INSTANCES=()

die()  { echo "error: $*" >&2; exit 1; }
warn() { echo "warn: $*" >&2; }
log()  { echo "$(date -u '+%Y-%m-%dT%H:%M:%SZ') $*"; }

usage() { sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --direction)    DIRECTION="${2:?--direction needs a value}"; shift 2 ;;
        --instances)    INST_FILE="${2:?--instances needs a file}"; shift 2 ;;
        --eval-timeout) EVAL_TIMEOUT="${2:?--eval-timeout needs a value}"; shift 2 ;;
        --jobs)         JOBS="${2:?--jobs needs a value}"; shift 2 ;;
        --pull)         PULL=1; shift ;;
        --keep)         KEEP=1; shift ;;
        --dry-run)      DRY_RUN=1; shift ;;
        -h|--help)      usage; exit 0 ;;
        -*)             die "unknown option: $1" ;;
        *)              INSTANCES+=("$1"); shift ;;
    esac
done

case "$DIRECTION" in
    both|oracle|negative) ;;
    *) die "--direction must be one of: both, oracle, negative" ;;
esac
[[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "--jobs must be a positive integer"

# ---- instance list ----------------------------------------------------------
if [[ ${#INSTANCES[@]} -eq 0 && -n "${INST_FILE:-}" ]]; then
    [[ -f "$INST_FILE" ]] || die "no such instance file: $INST_FILE"
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%%$'\r'}"
        [[ -z "${line// }" ]] && continue
        [[ "$line" =~ ^[[:space:]]*# ]] && continue
        INSTANCES+=("$line")
    done < "$INST_FILE"
fi
[[ ${#INSTANCES[@]} -gt 0 ]] || die "no instances given (pass IIDs or --instances FILE)"
# Grading consumes --instances-file: it must be the same list that ran, never
# a stale work/instances.txt -- a rebuild once overwrote that file with one
# row and graded runs of other instances as UNKNOWN (2026-12-18).
if [[ -n "${INST_FILE:-}" ]]; then
    INSTANCES_FILE="$INST_FILE"
else
    INSTANCES_FILE="${WORK_DIR}/instances.run.txt"
    printf '%s\n' "${INSTANCES[@]}" > "$INSTANCES_FILE"
fi

command -v docker >/dev/null 2>&1 || die "docker is required"
command -v python3 >/dev/null 2>&1 || die "python3 is required"

local_tag()  { printf '%s' "${NAME_PREFIX}.$1:${IMAGE_TAG}"; }
remote_tag() { printf '%s/%s' "$REGISTRY" "$(local_tag "$1")"; }

# ---- prerequisites ----------------------------------------------------------
missing=0
for iid in "${INSTANCES[@]}"; do
    ctx="${CONTEXTS_DIR}/${iid}"
    if [[ ! -f "${ctx}/eval.sh" || ! -f "${ctx}/tests.json" ]]; then
        warn "[${iid}] context incomplete at ${ctx} (need eval.sh + tests.json) -- run convert"
        missing=1; continue
    fi
    if [[ ! -f "${ctx}/gold.patch" ]]; then
        warn "[${iid}] no gold.patch -- oracle direction will be skipped"
    fi
    if ! docker image inspect "$(local_tag "$iid")" >/dev/null 2>&1; then
        if [[ $PULL -eq 1 ]]; then
            log "[${iid}] pulling $(remote_tag "$iid")"
        else
            warn "[${iid}] image not local (use --pull to fetch) -- skipping"
            missing=1
        fi
    fi
done
[[ $missing -eq 1 && $DRY_RUN -eq 0 ]] && warn "some instances will be skipped"

if [[ $DRY_RUN -eq 1 ]]; then
    log "DRY-RUN: ${#INSTANCES[@]} instance(s), direction=${DIRECTION}, timeout=${EVAL_TIMEOUT}s"
    for iid in "${INSTANCES[@]}"; do echo "  ${iid}"; done
    exit 0
fi

mkdir -p "$GOLD_DIR" "$NEG_DIR"

# ---- one eval run -----------------------------------------------------------
# apply_gold=1 -> git apply gold.patch first (the oracle direction).
# The container is created fresh per direction so the oracle run can never
# contaminate the negative run's /testbed.
run_eval() {
    local iid="$1" apply_gold="$2" outlog="$3" cname="$4"
    local tag rc=0
    tag="$(local_tag "$iid")"
    if ! docker image inspect "$tag" >/dev/null 2>&1; then
        [[ $PULL -eq 1 ]] || { warn "[${iid}] no local image"; return 2; }
        log "[${iid}] pulling $(remote_tag "$iid")"
        docker pull "$(remote_tag "$iid")" >/dev/null || { warn "[${iid}] pull failed"; return 2; }
        # A pull only creates the registry-qualified reference; everything
        # below (and docker run) uses the bare local name, so tag it.
        docker tag "$(remote_tag "$iid")" "$tag" >/dev/null || {
            warn "[${iid}] tagging pulled image failed"; return 2; }
    fi

    docker rm -f "$cname" >/dev/null 2>&1 || true
    # EXTRA_RUN_ARGS: extra docker-run args at container creation, e.g.
    # --add-host httpbin.org:host-gateway for hermetic mock-httpbin runs.
    # Word-split on purpose; empty/unset expands to nothing.
    if ! docker run -d --name "$cname" ${EXTRA_RUN_ARGS:-} "$tag" sleep infinity >/dev/null; then
        warn "[${iid}] container start failed"; return 2
    fi

    if [[ $apply_gold -eq 1 ]]; then
        docker cp "${CONTEXTS_DIR}/${iid}/gold.patch" "${cname}":/tmp/gold.patch >/dev/null || {
            docker rm -f "$cname" >/dev/null 2>&1 || true; return 2; }
        if ! docker exec "$cname" bash -c 'cd /testbed && git apply /tmp/gold.patch' \
                > "${LOGS_DIR}/${iid}.patch.log" 2>&1; then
            warn "[${iid}] gold.patch did not apply (see ${iid}.patch.log)"
            docker rm -f "$cname" >/dev/null 2>&1 || true
            return 2
        fi
    fi

    docker cp "${CONTEXTS_DIR}/${iid}/eval.sh" "${cname}":/tmp/eval.sh >/dev/null || {
        docker rm -f "$cname" >/dev/null 2>&1 || true; return 2; }

    local start end
    start=$(date +%s)
    # A failing eval is the EXPECTED result for the negative direction, so never
    # let eval's exit status abort the script.
    set +e
    if command -v timeout >/dev/null 2>&1; then
        timeout "$EVAL_TIMEOUT" docker exec "$cname" bash /tmp/eval.sh > "$outlog" 2>&1
        rc=$?
    else
        docker exec "$cname" bash /tmp/eval.sh > "$outlog" 2>&1
        rc=$?
    fi
    set -e
    end=$(date +%s)
    log "[${iid}] $([[ $apply_gold -eq 1 ]] && echo oracle || echo negative) \
rc=${rc} elapsed=$((end-start))s lines=$(wc -l < "$outlog" 2>/dev/null | tr -d ' ')"

    [[ $KEEP -eq 1 ]] || docker rm -f "$cname" >/dev/null 2>&1 || true
    return 0
}

grade_dir() {
    local dir="$1" out="$2"
    # grade.py exits 1 whenever any graded row is not RESOLVED -- expected
    # here: the negative direction SHOULD be UNRESOLVED, and instances outside
    # this run legitimately have no log. We only need the JSON (written before
    # the exit), so tolerate the status; under `set -e` a bare non-zero return
    # would kill the script right after the golden grade, before the negative
    # grade ever runs (this is how the 2026-12-17/18 runs lost grade-negative).
    python3 "${SCRIPT_DIR}/grade.py" \
        --eval-dir "$dir" --tests-root "$CONTEXTS_DIR" \
        --instances-file "$INSTANCES_FILE" --json "$out" > /dev/null 2>&1 || true
}

verdict_of() {
    # verdict_of JSON_FILE IID -> RESOLVED / UNRESOLVED / UNKNOWN
    python3 - "$1" "$2" <<'PY' 2>/dev/null || echo UNKNOWN
import json,sys
try:
    data=json.load(open(sys.argv[1]))
    for r in data:
        if r.get("iid")==sys.argv[2]:
            print(r.get("verdict","UNKNOWN")); break
    else:
        print("UNKNOWN")
except Exception:
    print("UNKNOWN")
PY
}

# ---- run --------------------------------------------------------------------
# One worker per instance: both directions back-to-back (a fresh container per
# direction, so the oracle run can never contaminate the negative run's
# /testbed). Instances run concurrently, capped at --jobs: evals are short and
# mostly single-threaded, and per-instance log files keep failure attribution
# clean under concurrency. JOBS=1 reproduces sequential behaviour.
run_instance() {
    local iid="$1"
    if [[ "$DIRECTION" != "negative" ]]; then
        run_eval "$iid" 1 "${GOLD_DIR}/${iid}.eval.log" "val-gold-${iid}" || true
    fi
    if [[ "$DIRECTION" != "oracle" ]]; then
        run_eval "$iid" 0 "${NEG_DIR}/${iid}.eval.log" "val-neg-${iid}" || true
    fi
}

for iid in "${INSTANCES[@]}"; do
    while [[ $(jobs -rp | wc -l) -ge $JOBS ]]; do wait -n 2>/dev/null || true; done
    run_instance "$iid" &
done
wait || true

grade_dir "$GOLD_DIR" "${LOGS_DIR}/grade-golden.json"
grade_dir "$NEG_DIR"  "${LOGS_DIR}/grade-negative.json"

# ---- report -----------------------------------------------------------------
printf '\n%-40s %-12s %-12s %s\n' INSTANCE ORACLE NEGATIVE VERDICT
printf '%s\n' "------------------------------------------------------------------------------------"

fail=0
for iid in "${INSTANCES[@]}"; do
    o="n/a"; n="n/a"; v="SKIP"
    if [[ "$DIRECTION" != "negative" ]]; then
        o="$(verdict_of "${LOGS_DIR}/grade-golden.json" "$iid")"
    fi
    if [[ "$DIRECTION" != "oracle" ]]; then
        n="$(verdict_of "${LOGS_DIR}/grade-negative.json" "$iid")"
    fi

    if [[ "$DIRECTION" == "both" ]]; then
        if [[ "$o" == "RESOLVED" && "$n" == "UNRESOLVED" ]]; then
            v="OK"
        elif [[ "$n" == "RESOLVED" ]]; then
            v="FALSE-POSITIVE"; fail=1     # graded resolved WITHOUT the fix
        else
            v="MISMATCH"; fail=1           # gold patch did not produce RESOLVED
        fi
    elif [[ "$DIRECTION" == "oracle" ]]; then
        [[ "$o" == "RESOLVED" ]] && v="OK" || { v="NOT-RESOLVED"; fail=1; }
    else
        [[ "$n" == "UNRESOLVED" ]] && v="OK" || { v="FALSE-POSITIVE"; fail=1; }
    fi
    printf '%-40s %-12s %-12s %s\n' "$iid" "$o" "$n" "$v"
done

echo
if [[ $fail -eq 0 ]]; then
    log "validation PASSED"
else
    log "validation FAILED -- see verdicts above"
fi
exit $fail