#!/usr/bin/env bash
# Inventory the pushed SWE-bench arm64 images in the registry.
#
# The stock docker-distribution registry is API-only (no UI), and listing is
# awkward by hand: `_catalog` is capped (n>~1000 returns HTTP 400), emits no
# Link/`last` pagination header, and mixes benchmark images with unrelated ones
# (`test/hello`, ...). This script answers the question actually asked during a
# build campaign: what is done, what is missing, per repo.
#
# Registry state is the ground truth, NOT work/manifest.jsonl: concurrent build
# jobs append to that file without locking, which interleaves and truncates
# lines (unparseable JSON). `--skip-done` consults the registry for the same
# reason.
#
# Usage:
#   ./list-images.sh                 # per-repo done/total + missing detail
#   ./list-images.sh --missing       # just the instance ids still to build
#   ./list-images.sh --by-repo       # repo counts only
#   ./list-images.sh --all           # every repo in the registry, incl. non-benchmark
#   ./list-images.sh --check IID...  # probe the registry for specific instances
#
# Read-only: only GETs the v2 API. Never pushes, deletes or mutates anything.

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/config/defaults.env"

# config/defaults.env stores REGISTRY without a scheme (it is also fed to `docker`
# and `docker manifest`, which want the bare host). The v2 API needs an explicit
# scheme: without https:// curl falls back to http:// and nginx answers 302, which
# reads as "the registry is broken" rather than "you asked on the wrong port".
REGISTRY_HOST="${REGISTRY#https://}"
REGISTRY_HOST="${REGISTRY_HOST#http://}"
REGISTRY_HOST="${REGISTRY_HOST%/}"
REGISTRY_API="https://${REGISTRY_HOST}"

MODE="summary"
CHECK_IDS=()

usage() {
    sed -n '2,25p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --missing)  MODE="missing"; shift ;;
        --by-repo)  MODE="by-repo"; shift ;;
        --all)      MODE="all"; shift ;;
        --check)    MODE="check"; shift
                    while [[ $# -gt 0 && "${1:0:2}" != "--" ]]; do
                        CHECK_IDS+=("$1"); shift
                    done ;;
        -h|--help)  usage 0 ;;
        *) echo "unknown argument: $1" >&2; usage 1 ;;
    esac
done

# ---------------------------------------------------------------- registry read

CATALOG_N="${CATALOG_N:-1000}"   # n>~1000 is rejected with HTTP 400

# _catalog returns at most one page; page by `last` if a page comes back full so
# a registry that outgrows the cap does not silently report an incomplete set.
# The fronting nginx intermittently answers a non-JSON 302 while builds are
# pushing/pulling. curl's --retry does NOT cover that (a 302 is a valid HTTP
# response, not a transport error), so validate the body and retry on it.
# Observed bad windows last longer than a couple of seconds while images are
# being pushed, so retry with a wider window rather than giving up early.
CATALOG_TRIES="${CATALOG_TRIES:-8}"
CATALOG_BACKOFF="${CATALOG_BACKOFF:-3}"

fetch_page() {
    # fetch_page URL -> body on stdout; non-zero if the body is not a catalog JSON
    local url="$1" body try=1
    while :; do
        body="$(curl -sS --max-time 60 "$url" 2>/dev/null)" || body=""
        if printf '%s' "$body" | jq -e '.repositories' >/dev/null 2>&1; then
            printf '%s' "$body"; return 0
        fi
        if (( try >= CATALOG_TRIES )); then
            echo "error: ${REGISTRY_API}/v2/_catalog returned a non-catalog response after ${try} tries:" >&2
            printf '%s' "$body" | head -c 200 >&2; echo >&2
            return 1
        fi
        printf 'note: bad _catalog response (try %d/%d), retrying in %ss...\n' \
            "$try" "$CATALOG_TRIES" "$CATALOG_BACKOFF" >&2
        try=$(( try + 1 )); sleep "$CATALOG_BACKOFF"
    done
}

fetch_catalog() {
    local last="" page url seen=0
    while :; do
        url="${REGISTRY_API}/v2/_catalog?n=${CATALOG_N}"
        [[ -n "$last" ]] && url="${url}&last=${last}"
        page="$(fetch_page "$url")" || return 1

        printf '%s' "$page" | jq -r '.repositories[]'
        seen=$(( $(printf '%s' "$page" | jq '.repositories | length') ))
        [[ $seen -lt $CATALOG_N ]] && break     # short page = done
        last="$(printf '%s' "$page" | jq -r '.repositories[-1]')"
    done
}

require_jq() {
    command -v jq >/dev/null 2>&1 || { echo "error: jq is required" >&2; exit 1; }
}

# bash 3.2 (macOS default) has no mapfile/readarray, so arrays are filled with a
# while-read loop -- the same constraint build-images.sh works under.
fill_array() {
    # fill_array VARNAME < input
    local __name="$1" __line
    eval "$__name=()"
    while IFS= read -r __line; do
        [[ -n "$__line" ]] || continue
        eval "$__name"'+=("$__line")'
    done
}

# ------------------------------------------------------------- instance list

# The authoritative set of instances this pipeline is meant to produce.
instances_file="${INSTANCES_FILE:-${SCRIPT_DIR}/work/instances.txt}"

read_instances() {
    [[ -f "$instances_file" ]] || {
        echo "error: no instance list at ${instances_file}" >&2
        echo "       run: ./build-images.sh select --dataset lite" >&2
        exit 1; }
    # strip blanks/CR; keep order
    tr -d '\r' < "$instances_file" | grep -vE '^\s*$' || true
}

# ------------------------------------------------------------------ modes

require_jq

if [[ "$MODE" == "all" ]]; then
    echo "=== every repository in ${REGISTRY} ==="
    fetch_catalog | sort
    echo
    echo "total: $(fetch_catalog | wc -l | tr -d ' ')"
    exit 0
fi

if [[ "$MODE" == "check" ]]; then
    [[ ${#CHECK_IDS[@]} -gt 0 ]] || { echo "error: --check needs instance ids" >&2; exit 1; }
    for iid in "${CHECK_IDS[@]}"; do
        repo="${NAME_PREFIX}.${iid}"
        if curl -sS --max-time 30 -o /dev/null \
               -H 'Accept: application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json,application/vnd.docker.distribution.manifest.v2+json' \
               "${REGISTRY_API}/v2/${repo}/manifests/${IMAGE_TAG}"; then
            arch="$(docker manifest inspect "${REGISTRY}/${repo}:${IMAGE_TAG}" 2>/dev/null \
                    | jq -r '[.manifests[]?.platform.architecture] | unique | join(",")' 2>/dev/null || echo '?')"
            printf '  IN_REGISTRY  %-46s arch=%s\n' "$iid" "${arch:-?}"
        else
            printf '  MISSING      %-46s\n' "$iid"
        fi
    done
    exit 0
fi

fill_array INSTANCES < <(read_instances)
[[ ${#INSTANCES[@]} -gt 0 ]] || { echo "error: instance list is empty" >&2; exit 1; }

# Fetch the catalog to a file BEFORE filling the array: process substitution
# discards the producer's exit status, so `fill_array X < <(fetch_catalog ...)`
# would turn a failed fetch into a plausible-looking "0 built" table -- exactly
# the misleading report this script exists to avoid.
CATALOG_FILE="$(mktemp)"
trap 'rm -f "$CATALOG_FILE"' EXIT
fetch_catalog > "$CATALOG_FILE" || {
    echo "error: catalog fetch failed; refusing to report an incomplete count" >&2
    exit 1
}
TOTAL_REPOS=$(wc -l < "$CATALOG_FILE" | tr -d ' ')
fill_array PUSHED < <(grep "^${NAME_PREFIX}\." "$CATALOG_FILE" \
    | sed "s/^${NAME_PREFIX}\.//" | sort -u)

if [[ "$MODE" == "missing" ]]; then
    comm -23 <(printf '%s\n' "${INSTANCES[@]}" | sort -u) <(printf '%s\n' "${PUSHED[@]:-}")
    exit 0
fi

# summary / by-repo
printf '%-18s %6s %6s %8s   %s\n' "REPO" "BUILT" "TOTAL" "MISSING" "STATUS"
printf '%s\n' "----------------------------------------------------------------------------"

printf '%-18s %6d %6d %8d   %s\n' "(all)" \
    "$(comm -12 <(printf '%s\n' "${INSTANCES[@]}" | sort -u) <(printf '%s\n' "${PUSHED[@]:-}") | wc -l | tr -d ' ')" \
    "$(printf '%s\n' "${INSTANCES[@]}" | sort -u | wc -l | tr -d ' ')" \
    "$(comm -23 <(printf '%s\n' "${INSTANCES[@]}" | sort -u) <(printf '%s\n' "${PUSHED[@]:-}") | wc -l | tr -d ' ')" ""

# per-repo rows, worst first
{
    for iid in "${INSTANCES[@]}"; do
        printf '%s\n' "${iid%%__*}"
    done
} | sort -u | while read -r repo; do
    total=0; built=0
    for iid in "${INSTANCES[@]}"; do
        [[ "${iid%%__*}" == "$repo" ]] || continue
        total=$((total + 1))
        if printf '%s\n' "${PUSHED[@]:-}" | grep -qxF "$iid"; then built=$((built + 1)); fi
    done
    missing=$((total - built))
    if [[ $missing -eq 0 ]]; then status="COMPLETE"; else status="INCOMPLETE"; fi
    printf '%-18s %6d %6d %8d   %s\n' "$repo" "$built" "$total" "$missing" "$status"
done | sort -k4,4nr

if [[ "$MODE" == "by-repo" ]]; then
    exit 0
fi

# detail: name the missing ones (batch processing must not report only counts)
missing_list="$(comm -23 <(printf '%s\n' "${INSTANCES[@]}" | sort -u) <(printf '%s\n' "${PUSHED[@]:-}"))"
if [[ -n "$missing_list" ]]; then
    echo
    echo "=== missing (${NAME_PREFIX}.<id>:${IMAGE_TAG}) ==="
    printf '%s\n' "$missing_list" | sed 's/^/  /'
fi

# non-benchmark repos, so "288 in the registry" is never mistaken for progress
extra="$(fetch_catalog | grep -vc "^${NAME_PREFIX}\." || true)"
[[ "$extra" -gt 0 ]] && echo && echo "note: ${extra} further repositories in ${REGISTRY} are not ${NAME_PREFIX}.* (see --all)"

exit 0
