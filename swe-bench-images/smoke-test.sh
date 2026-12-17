#!/usr/bin/env bash
# smoke-test.sh — run an agent (pi) against a SWE-bench task image and grade its solution.
#
# The end-to-end benchmark loop the final product needs. It:
#   1. starts a container from a SWE-bench task image (built by build-images.sh),
#   2. injects pi from the agent image (bun-compiled standalone — no Node needed),
#      mirroring how the runner image sources /opt/pi + /opt/agent-ext,
#   3. lets pi solve the exercise from the instance's problem_statement.md,
#   4. runs the official eval.sh (test.patch + pytest) against pi's edits,
#   5. grades with grade.py (the same grader as the golden check).
#
# This validates the WORKFLOW — "an injected agent solves the exercise in the task
# image and is graded" — not the model's benchmark capability (n=1 per run).
# Verified on astropy__astropy-6938: pi produced a fix whose test outcomes were
# identical to the gold patch (105 passed, 2 skipped) and was graded RESOLVED
# (F2P 2/2, P2P 11/11).
#
# Prerequisites (from build-images.sh, for the same instance):
#   work/contexts/<iid>/  with eval.sh, tests.json, problem_statement.md  (convert)
#   task image <NAME_PREFIX>.<iid>:<IMAGE_TAG>                            (build)
#   the agent image (AGENT_IMAGE) available locally or pullable
#
# Two pi-config details this encodes (both cost a failed run to discover):
#   - models.json must live in the AGENT dir (~/.pi/agent/), not the project .pi/,
#     which pi will not load from an untrusted directory.
#   - the built-in "openai" provider authenticates from OPENAI_API_KEY, so that
#     (and OPENAI_BASE_URL) are passed as container env, not just models.json.
#
# Usage:
#   ./smoke-test.sh [options] <instance-id>
#
# Options:
#   --agent-image IMG   agent image providing /opt/pi (default $AGENT_IMAGE)
#   --model MODEL       LLM model id pi uses (default $SMOKE_MODEL)
#   --base-url URL      OpenAI-compatible endpoint as seen from the container
#                       (default $SMOKE_BASE_URL)
#   --api-key KEY       API key (default $SMOKE_API_KEY; llama-swap ignores it)
#   --thinking LEVEL    pass pi --thinking LEVEL (off|minimal|low|medium|high|xhigh|max)
#   --work-dir DIR      pipeline work dir (default $WORK_DIR or ./work)
#   --pi-timeout SEC    timeout for the pi solve (default $SMOKE_PI_TIMEOUT)
#   --eval-timeout SEC  timeout for eval.sh (default $GOLDEN_EVAL_TIMEOUT)
#   --skip-solve        skip the pi run; extract/inject/eval/grade anyway (plumbing test)
#   --keep              keep the container + injected files after the run
#   --dry-run           validate prerequisites + print the plan; change nothing
#   -h, --help          show this help
#
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "${SCRIPT_DIR}/config/defaults.env"

# --------------------------------------------------------------------------
# Helpers (mirror build-images.sh)
# --------------------------------------------------------------------------
_ts() { date -u +%Y-%m-%dT%H:%M:%SZ; }
log()  { printf '%s %s\n'  "$(_ts)" "$*" >&2; }
warn() { printf '%s WARN %s\n' "$(_ts)" "$*" >&2; }
err()  { printf '%s ERROR %s\n' "$(_ts)" "$*" >&2; }
die()  { err "$*"; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"; }

usage() {
  cat <<'USAGE'
smoke-test.sh — run an agent (pi) against a SWE-bench task image and grade its solution.

Usage: ./smoke-test.sh [options] <instance-id>

  --agent-image IMG   agent image providing /opt/pi (default $AGENT_IMAGE)
  --model MODEL       LLM model id pi uses (default $SMOKE_MODEL)
  --base-url URL      OpenAI-compatible endpoint as seen from the container
  --api-key KEY       API key (default $SMOKE_API_KEY; llama-swap ignores it)
  --thinking LEVEL    pass pi --thinking LEVEL
  --work-dir DIR      pipeline work dir (default ./work)
  --pi-timeout SEC    timeout for the pi solve (default $SMOKE_PI_TIMEOUT)
  --eval-timeout SEC  timeout for eval.sh (default $GOLDEN_EVAL_TIMEOUT)
  --skip-solve        skip the pi run; extract/inject/eval/grade anyway (plumbing test)
  --keep              keep the container + injected files after the run
  --dry-run           validate prerequisites + print the plan; change nothing
  -h, --help          show this help

Prereqs: work/contexts/<iid>/ (convert) + task image <NAME_PREFIX>.<iid>:<IMAGE_TAG> (build).
Exits 0 if the grade is RESOLVED, else 1.
USAGE
}

# --------------------------------------------------------------------------
# Options (flags win over config/defaults.env, which already applied env overrides)
# --------------------------------------------------------------------------
PI_TOOLS="read,bash,edit,write,grep,find,ls,codemode"   # matches pi.rs build_pi_command
EXT_PATH="/opt/agent-ext/lib/node_modules/@mrclrchtr/supi-bash-timeout/src/extension.ts"

IID=""
WORK_DIR_OPT=""; AGENT_IMAGE_OPT=""; MODEL_OPT=""; BASE_URL_OPT=""; API_KEY_OPT=""
PI_TIMEOUT_OPT=""; EVAL_TIMEOUT_OPT=""
DRY_RUN=0; KEEP=0; SKIP_SOLVE=0; THINKING=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --agent-image)  AGENT_IMAGE_OPT="${2:?--agent-image needs a value}"; shift 2 ;;
    --model)        MODEL_OPT="${2:?--model needs a value}"; shift 2 ;;
    --base-url)     BASE_URL_OPT="${2:?--base-url needs a value}"; shift 2 ;;
    --api-key)      API_KEY_OPT="${2:?--api-key needs a value}"; shift 2 ;;
    --thinking)     THINKING="${2:?--thinking needs a value}"; shift 2 ;;
    --work-dir)     WORK_DIR_OPT="${2:?--work-dir needs a value}"; shift 2 ;;
    --pi-timeout)   PI_TIMEOUT_OPT="${2:?--pi-timeout needs a value}"; shift 2 ;;
    --eval-timeout) EVAL_TIMEOUT_OPT="${2:?--eval-timeout needs a value}"; shift 2 ;;
    --skip-solve)   SKIP_SOLVE=1; shift ;;
    --keep)         KEEP=1; shift ;;
    --dry-run)      DRY_RUN=1; shift ;;
    -h|--help)      usage; exit 0 ;;
    --*)            die "unknown option: $1" ;;
    *)              [[ -z "$IID" ]] || die "unexpected argument: $1"; IID="$1"; shift ;;
  esac
done
[[ -n "$IID" ]] || { usage >&2; echo; die "instance-id is required"; }

AGENT_IMAGE="${AGENT_IMAGE_OPT:-${AGENT_IMAGE:-ghcr.io/dylanschell/llm-benchmark-agent:latest}}"
SMOKE_MODEL="${MODEL_OPT:-${SMOKE_MODEL:-splash-qwen4-35b}}"
SMOKE_BASE_URL="${BASE_URL_OPT:-${SMOKE_BASE_URL:-http://host.docker.internal:8080/v1}}"
SMOKE_API_KEY="${API_KEY_OPT:-${SMOKE_API_KEY:-placeholder-key}}"
SMOKE_PI_TIMEOUT="${PI_TIMEOUT_OPT:-${SMOKE_PI_TIMEOUT:-3600}}"
EVAL_TIMEOUT="${EVAL_TIMEOUT_OPT:-${GOLDEN_EVAL_TIMEOUT:-1800}}"
WORK_DIR="${WORK_DIR_OPT:-${WORK_DIR:-${SCRIPT_DIR}/work}}"

CONTEXTS_DIR="${WORK_DIR}/contexts"
CTX="${CONTEXTS_DIR}/${IID}"
LOGS_DIR="${WORK_DIR}/logs-smoke"
TASK_IMAGE="${NAME_PREFIX}.${IID}:${IMAGE_TAG}"
CNAME="smoke-${IID}"
INJECT=""; EXTRACT_ID=""

cleanup() {
  if [[ $KEEP -eq 0 ]]; then
    if [[ -n "$CNAME" ]];      then docker rm -f "$CNAME"      >/dev/null 2>&1 || true; fi
    if [[ -n "$EXTRACT_ID" ]]; then docker rm -f "$EXTRACT_ID" >/dev/null 2>&1 || true; fi
    if [[ -n "$INJECT" && -d "$INJECT" ]]; then rm -rf "$INJECT" || true; fi
  fi
}
trap cleanup EXIT

preflight() {
  need docker
  need python3
  [[ -d "$CTX" ]] || die "context dir not found: $CTX (run build-images.sh convert for $IID first)"
  local f
  for f in eval.sh tests.json problem_statement.md; do
    [[ -f "${CTX}/$f" ]] || die "context missing ${CTX}/$f"
  done
  docker image inspect "$TASK_IMAGE" >/dev/null 2>&1 \
    || die "task image not found: $TASK_IMAGE (run build-images.sh build for $IID first)"
  if ! docker image inspect "$AGENT_IMAGE" >/dev/null 2>&1; then
    warn "agent image $AGENT_IMAGE not present locally; docker will pull it"
  fi
}

if [[ $DRY_RUN -eq 1 ]]; then
  preflight
  log "DRY-RUN: prerequisites OK"
  log "DRY-RUN plan:"
  log "  instance:      $IID"
  log "  task image:    $TASK_IMAGE"
  log "  agent image:   $AGENT_IMAGE"
  log "  context:       $CTX"
  log "  container:     $CNAME"
  log "  model:         $SMOKE_MODEL @ $SMOKE_BASE_URL (provider key: openai)"
  log "  solve timeout: ${SMOKE_PI_TIMEOUT}s; eval timeout: ${EVAL_TIMEOUT}s"
  log "  logs:          $LOGS_DIR"
  log "DRY-RUN: nothing changed"
  exit 0
fi

preflight
mkdir -p "$LOGS_DIR"

# --------------------------------------------------------------------------
# 1. Extract pi + extensions from the agent image
# --------------------------------------------------------------------------
INJECT="$(mktemp -d)"
log "extracting pi from $AGENT_IMAGE"
EXTRACT_ID="$(docker create "$AGENT_IMAGE")"
docker cp "${EXTRACT_ID}:/opt/pi"        "${INJECT}/pi"
docker cp "${EXTRACT_ID}:/opt/agent-ext" "${INJECT}/agent-ext"
docker rm -f "$EXTRACT_ID" >/dev/null; EXTRACT_ID=""
[[ -x "${INJECT}/pi/pi" ]] || die "pi binary not found in $AGENT_IMAGE (expected /opt/pi/pi)"

# --------------------------------------------------------------------------
# 2. Start the task container + inject pi
# --------------------------------------------------------------------------
log "starting task container $CNAME from $TASK_IMAGE"
docker rm -f "$CNAME" >/dev/null 2>&1 || true
docker run -d --name "$CNAME" "$TASK_IMAGE" sleep infinity >/dev/null
log "injecting /opt/pi + /opt/agent-ext into $CNAME"
docker cp "${INJECT}/pi"        "${CNAME}:/opt/pi"
docker cp "${INJECT}/agent-ext" "${CNAME}:/opt/agent-ext"
PI_VER="$(docker exec "$CNAME" bash -lc 'PI_SKIP_VERSION_CHECK=1 /opt/pi/pi --version')" \
  || die "pi failed to run inside $CNAME after injection"
log "pi $PI_VER ready in container"

# --------------------------------------------------------------------------
# 3. Configure pi: models.json in the agent dir + the exercise prompt
# --------------------------------------------------------------------------
cat > "${INJECT}/models.json" <<EOF
{
  "providers": {
    "openai": {
      "baseUrl": "${SMOKE_BASE_URL}",
      "apiKey": "${SMOKE_API_KEY}",
      "api": "openai-completions",
      "models": [
        {"id": "${SMOKE_MODEL}", "contextWindow": 262144, "maxTokens": 65536}
      ]
    }
  }
}
EOF
docker cp "${INJECT}/models.json" "${CNAME}:/tmp/smoke-models.json"
docker exec "$CNAME" bash -lc 'mkdir -p "$HOME/.pi/agent" && cp /tmp/smoke-models.json "$HOME/.pi/agent/models.json"'

REPO="${IID%%__*}"
{
  echo "You are fixing a bug in the ${REPO} repository located at /testbed."
  echo
  cat "${CTX}/problem_statement.md"
  cat <<'EOF'

===

Rules:
- Work only within /testbed. The conda environment named "testbed" has the project's dependencies installed; run `source /opt/miniconda3/bin/activate testbed` to get a python that has them.
- Read the relevant source code before editing. Make the minimal change that fixes the bug.
- Do NOT modify, add, or delete any test files; the grading harness applies its own test patch separately.
- You may run targeted commands to check your understanding, but do not run the full test suite.
- Stop as soon as you believe the bug is fixed.
EOF
} > "${INJECT}/prompt.txt"
docker cp "${INJECT}/prompt.txt" "${CNAME}:/tmp/smoke-prompt.txt"

# --------------------------------------------------------------------------
# 4. Run pi to solve (unless --skip-solve)
# --------------------------------------------------------------------------
PI_LOG="${LOGS_DIR}/${IID}.pi.jsonl"
EXT_FLAG=""
if docker exec "$CNAME" bash -lc "test -f '${EXT_PATH}'"; then
  EXT_FLAG="--extension ${EXT_PATH}"
else
  warn "bash-timeout extension not found at ${EXT_PATH}; running pi without it"
fi

if [[ $SKIP_SOLVE -eq 1 ]]; then
  log "--skip-solve: not running pi; grading the repo as-is"
else
  PI_CMD="/opt/pi/pi --mode json --tools ${PI_TOOLS} --provider openai --model ${SMOKE_MODEL}"
  if [[ -n "$THINKING" ]]; then PI_CMD+=" --thinking ${THINKING}"; fi
  if [[ -n "$EXT_FLAG" ]]; then PI_CMD+=" ${EXT_FLAG}"; fi
  PI_CMD+=' "$(cat /tmp/smoke-prompt.txt)"'
  log "running pi (model=$SMOKE_MODEL endpoint=$SMOKE_BASE_URL); solve timeout ${SMOKE_PI_TIMEOUT}s"
  PI_RC=0
  timeout "$SMOKE_PI_TIMEOUT" docker exec -w /testbed \
    -e OPENAI_API_KEY="$SMOKE_API_KEY" \
    -e OPENAI_BASE_URL="$SMOKE_BASE_URL" \
    -e PI_SKIP_VERSION_CHECK=1 \
    "$CNAME" bash -lc "$PI_CMD" > "$PI_LOG" 2>&1 || PI_RC=$?
  if [[ $PI_RC -ne 0 ]]; then warn "pi exited rc=$PI_RC (trace: $PI_LOG) — grading the repo as-is"; fi
  log "pi trace: $PI_LOG"
fi

log "pi's changes to /testbed:"
docker exec "$CNAME" git -C /testbed diff --stat 2>/dev/null | sed 's/^/  /' || true

# --------------------------------------------------------------------------
# 5. Run the official eval.sh against pi's edits + grade
# --------------------------------------------------------------------------
EVAL_LOG="${LOGS_DIR}/${IID}.eval.log"
docker cp "${CTX}/eval.sh" "${CNAME}:/tmp/smoke-eval.sh"
log "running eval.sh (test.patch + pytest) — timeout ${EVAL_TIMEOUT}s"
EVAL_RC=0
timeout "$EVAL_TIMEOUT" docker exec -w /testbed "$CNAME" bash /tmp/smoke-eval.sh > "$EVAL_LOG" 2>&1 || EVAL_RC=$?
log "eval rc=$EVAL_RC lines=$(wc -l < "$EVAL_LOG" 2>/dev/null || echo 0)"

log "grading:"
GRADE_RC=0
python3 "${SCRIPT_DIR}/grade.py" \
  --eval-dir "$LOGS_DIR" --tests-root "$CONTEXTS_DIR" \
  --ids "$IID" --json "${LOGS_DIR}/${IID}.grade.json" || GRADE_RC=$?

if [[ $KEEP -eq 1 ]]; then
  log "--keep: container $CNAME + injection dir $INJECT retained"
fi
log "smoke test done (grade exit=$GRADE_RC; 0=RESOLVED)"
exit "$GRADE_RC"
