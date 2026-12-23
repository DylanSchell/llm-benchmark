#!/usr/bin/env bash
#
# Watch a Forgejo pull request's CI to a terminal state.
# Written for `watch_create_poll`; see ../SKILL.md for why this shape.
#
# THE CONTRACT — read this before changing anything below:
#
#   exit 0 -> SILENCE. Nothing about this run is delivered to the session.
#   exit 1 -> NOTIFY.  This run's stdout is delivered.
#
# A poll watch notifies ONLY on a non-zero exit code. So "tell me when CI
# finishes" has to exit 1 in BOTH directions -- all-green and any-failure.
# Exiting 0 on success is the exact bug that made a fully green run invisible
# while the script cheerfully printed "ALL GREEN" into a stdout nobody reads.
#
# Corollaries, each of which also caused a real failure:
#
#   * An uncaught ruby exception exits 1. That turns a transient API blip into a
#     notification containing nothing. Every failure path below exits 0.
#   * Never let the first element of a list stand for "the thing I meant".
#     Select by the key you mean. An earlier check read `head -1` of a version
#     list and declared "did not move" about the wrong family.
#   * Bound the API page size generously. With too small a limit, finished runs
#     scroll out of the window and the watch silently stops seeing them.
#   * Diagnostics go to stderr, which is captured to the watch log and never
#     delivered. Only the report goes to stdout.
#   * Secrets: capture the helper's stdout into a variable. Never in argv, never
#     echoed -- the helper's stdout IS the credential.
#
# ALWAYS run the self-test before trusting a change to this script:
#
#   ./watch-pr-ci.sh --self-test
#
set -uo pipefail

PROG="${0##*/}"
REPO="${FORGEJO_REPO:-dylan/llm-benchmark}"
BASE="${FORGEJO_BASE_URL:-https://forgejo.schell.io}"
TOKEN_HELPER="${FORGEJO_TOKEN_HELPER:-$HOME/.pi/agent/credentials/forgejo-token.sh}"
PAGE_LIMIT="${FORGEJO_PAGE_LIMIT:-25}"   # generous; see the scroll-out note above

silent() { printf '%s\n' "$*" >&2; exit 0; }   # diagnostic, then SILENCE

usage() {
  cat >&2 <<EOF
usage: $PROG <pr-number> [--repo OWNER/REPO] [--base URL] [--self-test]

  <pr-number>     pull request to watch, e.g. 31
  --repo          default ${REPO}
  --base          default ${BASE}
  --self-test     run the exit-code matrix offline, then exit

Exit codes -- the contract:
  0   still running / unknown PR / API unavailable   -> watch stays SILENT
  1   CI reached a terminal state, green or red      -> watch NOTIFIES
  2   bad usage
EOF
  exit 2
}

# ---------------------------------------------------------------------------
# decide: read a tasks payload on stdin, print the report on stdout, pick the
# exit code.
#
# The live path and --self-test both call THIS function, so the self-test
# exercises the shipped logic instead of a copy that can drift from it. That
# distinction is the whole point: a self-test over a reimplementation proves
# nothing.
#
# $1 = head_branch to select (e.g. "#31")   $2 = page limit
# ---------------------------------------------------------------------------
decide() {
  ruby -rjson -e '
    branch = ARGV[0]
    limit  = ARGV[1]

    begin
      doc = JSON.parse(STDIN.read)
    rescue StandardError => e
      warn "unparseable API response (#{e.class}); staying silent"
      exit 0
    end

    # Select by the key we mean. Never the first element of the list.
    runs = (doc["workflow_runs"] || []).select { |r| r["head_branch"].to_s == branch }

    if runs.empty?
      warn "no runs for #{branch} in the last #{limit} tasks; staying silent"
      exit 0
    end

    terminal = %w[success failure cancelled killed blocked timeout]
    status_of = ->(r) { r["status"].to_s }

    # An empty/absent status is malformed data, NOT "still in flight". Treating
    # it as in-flight means the watch polls silently forever and never reports --
    # the invisible-success bug again. Surface it instead; an unexpected status
    # string we merely do not recognise stays in-flight, which is the safe
    # reading for a status Forgejo may have added since this script was written.
    #
    # NOTE FOR EDITORS: the whole ruby program below sits inside single quotes
    # in the shell, so an apostrophe in any comment here (do not write "dont" or
    # "it is" -- use "do not" / "it is") terminates the string early and breaks
    # the script with a confusing syntax error pointing at an innocent line.
    live = runs.reject { |r| status_of.call(r).empty? || terminal.include?(status_of.call(r)) }
    if live.any?
      warn "still running: #{live.map { |r| r["name"] }.join(", ")}"
      exit 0
    end

    bad = runs.reject { |r| status_of.call(r) == "success" }
    if bad.empty?
      puts "CI finished -- ALL GREEN (#{runs.length} run#{runs.length == 1 ? "" : "s"})"
    else
      puts "CI finished -- #{bad.length} of #{runs.length} run(s) DID NOT SUCCEED"
    end
    runs.sort_by { |r| r["id"].to_i }.each do |r|
      mark = status_of.call(r) == "success" ? "ok" : "FAIL"
      printf("  %-7s %-5s %-18s %s\n", r["id"], mark, r["name"], r["status"])
    end
    bad.each { |r| puts "  -> inspect run #{r["id"]} (#{r["name"]})" }

    exit 1   # terminal, EITHER way: this is the moment to notify
  ' "$1" "$2"
}

self_test() {
  local pass=0 fail=0
  # name, expected_exit, payload
  run_case() {
    local name="$1" want="$2" payload="$3" got
    printf '%s' "$payload" | decide "#31" 25 >/dev/null 2>&1
    got=$?
    if [ "$got" -eq "$want" ]; then
      printf '  ok    exit %s  %s\n' "$got" "$name"; pass=$((pass + 1))
    else
      printf '  FAIL  exit %s (want %s)  %s\n' "$got" "$want" "$name"; fail=$((fail + 1))
    fi
  }

  printf 'self-test: exit-code contract\n'
  run_case "all green -> MUST notify" 1 \
    '{"workflow_runs":[{"id":1661,"name":"docker-inputs","status":"success","head_branch":"#31"},{"id":1662,"name":"lint","status":"success","head_branch":"#31"},{"id":1663,"name":"build","status":"success","head_branch":"#31"}]}'
  run_case "one failure -> MUST notify" 1 \
    '{"workflow_runs":[{"id":1662,"name":"lint","status":"success","head_branch":"#31"},{"id":1663,"name":"build","status":"failure","head_branch":"#31"}]}'
  run_case "cancelled -> MUST notify" 1 \
    '{"workflow_runs":[{"id":1663,"name":"build","status":"cancelled","head_branch":"#31"}]}'
  run_case "still running -> MUST stay silent" 0 \
    '{"workflow_runs":[{"id":1663,"name":"build","status":"running","head_branch":"#31"}]}'
  run_case "queued -> MUST stay silent" 0 \
    '{"workflow_runs":[{"id":1663,"name":"build","status":"waiting","head_branch":"#31"}]}'
  run_case "no runs yet -> MUST stay silent" 0 '{"workflow_runs":[]}'
  run_case "other PR only -> MUST stay silent" 0 \
    '{"workflow_runs":[{"id":1660,"name":"images","status":"success","head_branch":"main"}]}'
  run_case "unparseable body -> MUST stay silent" 0 'page not found'
  run_case "empty body -> MUST stay silent" 0 ''
  run_case "null runs -> MUST stay silent" 0 '{}'
  run_case "status null -> MUST notify (terminal, not success)" 1 \
    '{"workflow_runs":[{"id":1,"name":"lint","status":null,"head_branch":"#31"}]}'
  # Regression guard for the selection bug: the #31 runs must be picked out even
  # when they are NOT first, and runs on other branches must be ignored.
  run_case "selects by branch, not position" 1 \
    '{"workflow_runs":[{"id":1660,"name":"images","status":"success","head_branch":"main"},{"id":1661,"name":"docker-inputs","status":"success","head_branch":"#31"},{"id":1662,"name":"lint","status":"success","head_branch":"#7"},{"id":1663,"name":"build","status":"success","head_branch":"#31"}]}'

  printf '\n%d passed, %d failed\n' "$pass" "$fail"
  [ "$fail" -eq 0 ]
}

# ---------------------------------------------------------------------------

pr=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) REPO="${2:?--repo needs a value}"; shift 2 ;;
    --base) BASE="${2:?--base needs a value}"; shift 2 ;;
    --self-test) self_test; exit $? ;;
    -h|--help) usage ;;
    -*) printf 'unknown option: %s\n' "$1" >&2; usage ;;
    *) [ -z "$pr" ] || { printf 'unexpected extra argument: %s\n' "$1" >&2; usage; }; pr="$1"; shift ;;
  esac
done

[ -n "$pr" ] || usage
case "$pr" in
  ''|*[!0-9]*) printf 'PR number must be numeric, got: %s\n' "$pr" >&2; exit 2 ;;
esac

[ -x "$TOKEN_HELPER" ] || silent "token helper not executable: $TOKEN_HELPER"
tok="$("$TOKEN_HELPER" 2>/dev/null)" || silent "token helper failed"
[ -n "$tok" ] || silent "token helper returned nothing"

body=$(curl -s --max-time 60 -H "Authorization: token $tok" \
  "$BASE/api/v1/repos/$REPO/actions/tasks?limit=$PAGE_LIMIT" 2>/dev/null)
unset tok

[ -n "$body" ] || silent "empty response from the Forgejo API"
printf '%s' "$body" | decide "#$pr" "$PAGE_LIMIT"
exit $?