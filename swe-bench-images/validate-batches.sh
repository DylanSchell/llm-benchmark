#!/usr/bin/env bash
# validate-batches.sh — run validate-images.sh over the instance set in
# disk-safe batches, pruning each batch's images before the next one.
#
# Why batches: the Docker disk allocation is finite (~104 GiB on this host) and
# sweb.eval images are 3.5-7 GB each. Within a batch the images share their base
# layers, so a batch costs roughly one base + per-instance deltas; pulling the
# whole set at once would not fit, and pruning after every single image would
# re-download the shared base for each one. After a batch is graded we remove
# that batch's images (both the bare and the registry-qualified tag), so the
# next batch starts clean; the shared base is re-downloaded per batch, which is
# the price of the disk cap.
#
# Resume: work/validation-verdicts.tsv records one row per graded instance:
#     iid <TAB> oracle <TAB> negative <TAB> verdict <TAB> utc-timestamp
# Instances whose verdict is final (OK / FALSE-POSITIVE / MISMATCH) are skipped
# on re-run. ERROR rows (infrastructure: pull failed, container failed, no log)
# are retried on the next run. Delete the TSV to re-validate everything.
#
# A FALSE-POSITIVE (graded RESOLVED without the gold patch) or MISMATCH is a
# FINDING, not a crash: it is recorded and the campaign continues. The run
# exits non-zero if any instance is not OK, so the outcome is never silent.
#
# Usage:
#   ./validate-batches.sh [--batch-size N] [--jobs N] [--direction MODE] [--dry-run]
#
#   --batch-size N    instances per batch (default 10)
#   --jobs N          instances validated concurrently within a batch
#                     (default 4, passed through to validate-images.sh)
#   --direction MODE  both (default) | oracle | negative (passed through)
#   --dry-run         print the batch plan; change nothing
#
# Exit 0 only if every instance ended OK. Exit 3 = infrastructure failure
# (a whole batch produced no verdicts — daemon down, registry unreachable).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK_DIR="${WORK_DIR:-${SCRIPT_DIR}/work}"
INSTANCES_FILE="${WORK_DIR}/instances.txt"
VERDICTS_TSV="${WORK_DIR}/validation-verdicts.tsv"
BATCH_DIR="${WORK_DIR}/batches"
GOLD_JSON="${WORK_DIR}/logs/grade-golden.json"
NEG_JSON="${WORK_DIR}/logs/grade-negative.json"

BATCH_SIZE=10
DIRECTION="both"
JOBS=4
DRY_RUN=0

die()  { echo "error: $*" >&2; exit 1; }
log()  { echo "$(date -u '+%Y-%m-%dT%H:%M:%SZ') $*"; }

while [[ $# -gt 0 ]]; do
    case "$1" in
        --batch-size) BATCH_SIZE="${2:?--batch-size needs a value}"; shift 2 ;;
        --direction)  DIRECTION="${2:?--direction needs a value}"; shift 2 ;;
        --jobs)       JOBS="${2:?--jobs needs a value}"; shift 2 ;;
        --dry-run)    DRY_RUN=1; shift ;;
        -h|--help)    sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *)            die "unknown argument: $1" ;;
    esac
done
[[ "$BATCH_SIZE" =~ ^[1-9][0-9]*$ ]] || die "--batch-size must be a positive integer"
[[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "--jobs must be a positive integer"

[[ -f "$INSTANCES_FILE" ]] || die "no instance list at $INSTANCES_FILE (run build-images.sh select first)"
[[ -f "${SCRIPT_DIR}/validate-images.sh" ]] || die "validate-images.sh missing"

# ---- resume state -----------------------------------------------------------
declare -A FINAL_VERDICT=()
if [[ -f "$VERDICTS_TSV" ]]; then
    while IFS=$'\t' read -r iid oracle negative verdict ts; do
        [[ -z "${iid:-}" ]] && continue
        case "$verdict" in
            OK|FALSE-POSITIVE|MISMATCH) FINAL_VERDICT["$iid"]="$verdict" ;;
            ERROR) ;;  # retry
        esac
    done < "$VERDICTS_TSV"
fi

mapfile -t ALL < <(grep -vE '^\s*(#|$)' "$INSTANCES_FILE")
PENDING=()
for iid in "${ALL[@]}"; do
    [[ -n "${FINAL_VERDICT[$iid]:-}" ]] || PENDING+=("$iid")
done

log "total=${#ALL[@]} already-final=${#FINAL_VERDICT[@]} pending=${#PENDING[@]} batch-size=${BATCH_SIZE}"
[[ ${#PENDING[@]} -gt 0 ]] || { log "nothing to do -- all instances have final verdicts"; exit 0; }

# ---- batch plan -------------------------------------------------------------
BATCHES=()
batch_file=()
mkdir -p "$BATCH_DIR"
i=0
while [[ $i -lt ${#PENDING[@]} ]]; do
    f="${BATCH_DIR}/batch-$(printf '%03d' $((i / BATCH_SIZE))).txt"
    : > "$f"
    j=0
    while [[ $((i + j)) -lt ${#PENDING[@]} && $j -lt $BATCH_SIZE ]]; do
        echo "${PENDING[$((i + j))]}" >> "$f"
        j=$((j + 1))
    done
    BATCHES+=("$f")
    batch_file+=("$f")
    i=$((i + BATCH_SIZE))
done

if [[ $DRY_RUN -eq 1 ]]; then
    for f in "${BATCHES[@]}"; do
        echo "== $f ($(wc -l < "$f" | tr -d ' ') instances)"
        sed 's/^/   /' "$f"
    done
    exit 0
fi

# ---- helpers ----------------------------------------------------------------
local_tag()  { printf 'sweb.eval.arm64.%s:latest' "$1"; }
remote_tag() { printf 'registry.schell.io/sweb.eval.arm64.%s:latest' "$1"; }

# verdict_for IID -> "oracle<TAB>negative<TAB>verdict" (from the grade JSONs)
verdict_for() {
    python3 - "$1" "$GOLD_JSON" "$NEG_JSON" <<'PY'
import json, sys
iid, gold_path, neg_path = sys.argv[1], sys.argv[2], sys.argv[3]

def lookup(path):
    try:
        rows = json.load(open(path))
    except Exception:
        return None
    for r in rows:
        if r.get("iid") == iid:
            return r
    return None

g, n = lookup(gold_path), lookup(neg_path)

def v_of(r):
    return r.get("verdict", "ERROR") if isinstance(r, dict) else "ERROR"

o, ng = v_of(g), v_of(n)
if o == "ERROR" or ng == "ERROR":
    print(f"{o}\t{ng}\tERROR")
elif ng == "RESOLVED":
    print(f"{o}\t{ng}\tFALSE-POSITIVE")
elif o == "RESOLVED" and ng == "UNRESOLVED":
    print(f"{o}\t{ng}\tOK")
else:
    print(f"{o}\t{ng}\tMISMATCH")
PY
}

prune_batch_images() {
    local f="$1" iid tags rc=0
    while IFS= read -r iid; do
        [[ -z "$iid" ]] && continue
        tags="$(local_tag "$iid") $(remote_tag "$iid")"
        # shellcheck disable=SC2086
        docker rmi $tags >/dev/null 2>&1 || rc=1   # absent tags are fine
    done < "$f"
    return 0
}

# ---- run --------------------------------------------------------------------
# Drop stale validation containers first (a killed previous run may have
# left val-gold-*/val-neg-* behind; they pin images and waste disk).
stale=$(docker ps -a --format '{{.Names}}' | grep -E '^val-(gold|neg)-' || true)
if [[ -n "$stale" ]]; then
    log "removing stale validation containers: $(echo "$stale" | tr '\n' ' ')"
    # shellcheck disable=SC2086
    echo "$stale" | xargs docker rm -f >/dev/null
fi

total_batches=${#BATCHES[@]}
bno=0
for f in "${BATCHES[@]}"; do
    bno=$((bno + 1))
    n_inst=$(wc -l < "$f" | tr -d ' ')
    log "batch ${bno}/${total_batches}: ${n_inst} instance(s) -- $(tr '\n' ' ' < "$f")"

    set +e
    "${SCRIPT_DIR}/validate-images.sh" --direction "$DIRECTION" --pull \
        --jobs "$JOBS" --instances "$f"
    vrc=$?
    set -e
    log "batch ${bno}/${total_batches}: validate-images.sh rc=${vrc}"

    # Record verdicts for this batch.
    ok=0; fp=0; mm=0; er=0
    while IFS= read -r iid; do
        [[ -z "$iid" ]] && continue
        IFS=$'\t' read -r ov nv v < <(verdict_for "$iid")
        printf '%s\t%s\t%s\t%s\t%s\n' "$iid" "$ov" "$nv" "$v" \
            "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" >> "$VERDICTS_TSV"
        case "$v" in OK) ok=$((ok+1)) ;; FALSE-POSITIVE) fp=$((fp+1)) ;;
                     MISMATCH) mm=$((mm+1)) ;; ERROR) er=$((er+1)) ;; esac
    done < "$f"
    log "batch ${bno}/${total_batches}: OK=${ok} FALSE-POSITIVE=${fp} MISMATCH=${mm} ERROR=${er}"

    # Infrastructure failure: nothing in the batch was graded at all.
    if [[ $((ok + fp + mm)) -eq 0 ]]; then
        log "ERROR: batch ${bno} produced no verdicts -- aborting (daemon down? registry unreachable?)"
        docker system df || true
        exit 3
    fi

    prune_batch_images "$f"
    log "batch ${bno}/${total_batches}: pruned images"
    docker system df | sed 's/^/    /'
done

# ---- final summary ----------------------------------------------------------
# Multiple passes append rows; the last row per instance is its current state.
echo
log "=== campaign summary ==="
python3 - "$VERDICTS_TSV" <<'PY'
import sys, collections
last = {}
for line in open(sys.argv[1]):
    p = line.rstrip("\n").split("\t")
    if len(p) >= 4:
        last[p[0]] = p
c = collections.Counter(p[3] for p in last.values())
for v, n in sorted(c.items(), key=lambda kv: -kv[1]):
    print(f"  {v:14} {n}")
for p in sorted(last.values(), key=lambda p: p[0]):
    if p[3] != "OK":
        print(f"  non-OK: {p[0]} oracle={p[1]} negative={p[2]} -> {p[3]}")
print(f"TOTAL unique={len(last)} OK={c.get('OK', 0)} non-OK={len(last) - c.get('OK', 0)}")
sys.exit(0 if len(last) == c.get("OK", 0) else 1)
PY