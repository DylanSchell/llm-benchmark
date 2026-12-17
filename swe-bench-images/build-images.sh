#!/usr/bin/env bash
# End-to-end builder for SWE-bench arm64 evaluation images.
#
# Turns the official SWE-bench task repo's per-instance (amd64) Dockerfiles into
# native arm64 images that the llm-benchmark harness can run, then optionally
# golden-validates them (apply gold.patch, run the official eval.sh, grade the
# result) and pushes them to a registry.
#
# Pipeline stages (each is also a standalone subcommand):
#   fetch    shallow-clone the task repo at the pinned TASKS_REF
#   select   resolve --dataset/--ids/--instances to work/instances.txt
#   convert  rewrite each Dockerfile for arm64 into work/contexts/<iid>/
#   build    docker build each context -> sweb.eval.arm64.<iid>:<tag>
#   validate apply gold.patch + run eval.sh in a container, grade vs tests.json
#   push     tag + push each built image to $REGISTRY (explicit, never automatic)
#   all      fetch -> select -> convert -> build (+ validate/push when flagged)
#   clean    remove the gitignored work dir
#
# Provenance / reproducibility: config/defaults.env pins TASKS_REF to the exact
# task-repo commit this pipeline was validated against end-to-end (build +
# golden-check + push, 2026-12-17). The converter is a port of the
# adaptation-log-verified recipe from green-hand-shandong/swe-bench-lite-arm64.
# See README.md for the full story and the validation evidence.

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# shellcheck disable=SC1091
source "${SCRIPT_DIR}/config/defaults.env"

# --------------------------------------------------------------------------
# Globals (paths derived in parse_args; flags override config/defaults.env)
# --------------------------------------------------------------------------
SUBCMD=""
IDS=()
INSTANCES_ARG=""
DATASET=""
FORCE=0
DRY_RUN=0
JOBS=1
SKIP_DONE=0
DO_VALIDATE=0
DO_PUSH=0
REGISTRY_OVERRIDE=""
TAG_OVERRIDE=""
TASKS_REF_OVERRIDE=""
ARCH_OVERRIDE=""
WORK_DIR_OVERRIDE=""
TASKS_ROOT_OVERRIDE=""

# Derived in parse_args():
WORK_DIR=""
TASKS_DIR=""
TASKS_ROOT=""
CONTEXTS_DIR=""
LOGS_DIR=""
INSTANCES_FILE=""
MANIFEST=""
FIXES=""
INSTANCES=()

# --------------------------------------------------------------------------
# Helpers
# --------------------------------------------------------------------------
_ts() { date -u +%Y-%m-%dT%H:%M:%SZ; }
log()  { printf '%s %s\n'  "$(_ts)" "$*" >&2; }
warn() { printf '%s WARN %s\n' "$(_ts)" "$*" >&2; }
err()  { printf '%s ERROR %s\n' "$(_ts)" "$*" >&2; }
die()  { err "$*"; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"; }

local_tag()  { printf '%s' "${NAME_PREFIX}.$1:${IMAGE_TAG}"; }
remote_tag() { [[ -n "$REGISTRY" ]] || die "REGISTRY is empty; nothing to push to"; printf '%s/%s' "$REGISTRY" "$(local_tag "$1")"; }

# Strip blank/comment lines from a list file into the global INSTANCES array.
load_instances_file() {
    local f="$1" line
    INSTANCES=()
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%%$'\r'}"                       # tolerate CRLF
        [[ -z "${line// }" ]] && continue
        [[ "$line" =~ ^[[:space:]]*# ]] && continue
        INSTANCES+=("$line")
    done < "$f"
}

usage() {
    cat >&2 <<EOF
Usage: $(basename "$0") <command> [options]

Build SWE-bench arm64 evaluation images end-to-end from the official task repo.

Commands:
  fetch                 shallow-clone the task repo at the pinned TASKS_REF
  select                resolve instances (--dataset/--ids/--instances) -> work/instances.txt
  convert               rewrite each Dockerfile for arm64 into work/contexts/<iid>/
  build                 docker build each context -> <name>.<iid>:<tag>
  validate              golden check: gold.patch + eval.sh in a container, grade vs tests.json
  push                  tag + push each locally-built image to \$REGISTRY (explicit; never automatic)
  all                   fetch -> select -> convert -> build (+ validate when flagged;
                        --push streams build->push->prune per image)
  clean                 remove the gitignored work dir
  help                  this message

Instance source (required by select/convert/build/validate/push; priority order):
  --ids A B C           explicit instance IDs
  --instances FILE      file with one ID per line ('#' comments allowed)
  --dataset NAME        dataset alias (lite|verified|full|bench) or a full
                        datasets[] string (SWE-bench/SWE-bench_Lite). Membership
                        is read from the task repo's tasks/*/task.yaml.
  (otherwise work/instances.txt from a prior 'select' is reused)

Options:
  --force               rebuild even if the image tag exists; refresh contexts
  --skip-done           also skip images already present in the registry (the
                        local-image skip is on by default; --force overrides both)
  --jobs N              build up to N instances concurrently (default 1 = sequential);
                        with N>1 the shared base is warmed once before fanning out
  --dry-run             print the plan, skip docker/git side effects
  --validate            (with 'all') also run the golden check after building
  --push                stream: per image build -> push -> remove the local copy
                        (with 'build' or 'all'); pair with --skip-done so anything
                        already in the registry is skipped (no rebuild, no re-push)
  --registry URL        registry prefix for pushed images (default: ${REGISTRY})
  --tag TAG             image tag (default: ${IMAGE_TAG})
  --image-arch ARCH     arch segment of the image name (default: ${IMAGE_ARCH})
  --tasks-ref REF       task-repo branch/tag/sha to fetch (default: pinned in config/defaults.env)
  --work-dir DIR        work directory (default: <this dir>/work)
  --tasks-root DIR      use an existing <repo>/tasks dir instead of work/tasks/tasks

Examples:
  # Build the three pilot instances, end to end, locally:
  $(basename "$0") all --ids sympy__sympy-20590 matplotlib__matplotlib-18869 astropy__astropy-6938

  # Build + golden-validate the whole SWE-bench Lite set:
  $(basename "$0") all --dataset lite --validate

  # Push what you built to the cluster registry (explicit):
  $(basename "$0") push --dataset lite --registry registry.schell.io

  # Stream the whole Lite set (build -> push -> prune local per image):
  $(basename "$0") all --dataset lite --push --skip-done --jobs 8

Notes:
  - Builds are sequential by default; --jobs N parallelizes them (warming the
    shared base once first). Per-image logs land in work/logs/build-<iid>.log.
  - 'push' is never automatic (matches ./build.sh docker-push discipline).
  - With --push each image is removed locally right after it is pushed, so local
    disk use stays bounded; the registry is the source of truth for --skip-done.
  - The work dir is gitignored; everything in it is reproducible from the
    pinned TASKS_REF + the committed converter and config/extra-fixes.json.
EOF
    exit 1
}

parse_args() {
    [[ $# -ge 1 ]] || usage
    SUBCMD="$1"; shift
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --ids)        shift; while [[ $# -gt 0 && "$1" != --* ]]; do IDS+=("$1"); shift; done ;;
            --instances)  INSTANCES_ARG="${2:?--instances needs a file}"; shift 2 ;;
            --dataset)    DATASET="${2:?--dataset needs a name}"; shift 2 ;;
            --force)      FORCE=1; shift ;;
            --dry-run)    DRY_RUN=1; shift ;;
            --jobs)       JOBS="${2:?--jobs needs a number}"; shift 2 ;;
            --skip-done)  SKIP_DONE=1; shift ;;
            --validate)   DO_VALIDATE=1; shift ;;
            --push)       DO_PUSH=1; shift ;;
            --registry)   REGISTRY_OVERRIDE="${2:?--registry needs a URL}"; shift 2 ;;
            --tag)        TAG_OVERRIDE="${2:?--tag needs a value}"; shift 2 ;;
            --image-arch) ARCH_OVERRIDE="${2:?--image-arch needs a value}"; shift 2 ;;
            --tasks-ref)  TASKS_REF_OVERRIDE="${2:?--tasks-ref needs a value}"; shift 2 ;;
            --work-dir)   WORK_DIR_OVERRIDE="${2:?--work-dir needs a path}"; shift 2 ;;
            --tasks-root) TASKS_ROOT_OVERRIDE="${2:?--tasks-root needs a path}"; shift 2 ;;
            -h|--help)    usage ;;
            *)            die "unknown argument: $1 (see 'help')" ;;
        esac
    done

    [[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "--jobs must be a positive integer (got: '$JOBS')"
    [[ -n "$REGISTRY_OVERRIDE" ]] && REGISTRY="$REGISTRY_OVERRIDE"
    [[ -n "$TAG_OVERRIDE" ]]       && IMAGE_TAG="$TAG_OVERRIDE"
    [[ -n "$TASKS_REF_OVERRIDE" ]] && TASKS_REF="$TASKS_REF_OVERRIDE"
    if [[ -n "$ARCH_OVERRIDE" ]]; then
        IMAGE_ARCH="$ARCH_OVERRIDE"
        NAME_PREFIX="sweb.eval.${IMAGE_ARCH}"
    fi
    WORK_DIR="${WORK_DIR_OVERRIDE:-${WORK_DIR:-${SCRIPT_DIR}/work}}"

    TASKS_DIR="${WORK_DIR}/tasks"
    TASKS_ROOT="${TASKS_ROOT_OVERRIDE:-${TASKS_DIR}/tasks}"
    CONTEXTS_DIR="${WORK_DIR}/contexts"
    LOGS_DIR="${WORK_DIR}/logs"
    INSTANCES_FILE="${WORK_DIR}/instances.txt"
    MANIFEST="${WORK_DIR}/manifest.jsonl"
    FIXES="${SCRIPT_DIR}/config/extra-fixes.json"
}

# Resolve the instance source into the global INSTANCES array + work/instances.txt.
resolve_instances() {
    mkdir -p "$WORK_DIR"
    if [[ ${#IDS[@]} -gt 0 ]]; then
        printf '%s\n' "${IDS[@]}" > "$INSTANCES_FILE"
    elif [[ -n "$INSTANCES_ARG" ]]; then
        [[ -f "$INSTANCES_ARG" ]] || die "instances file not found: $INSTANCES_ARG"
        cp "$INSTANCES_ARG" "$INSTANCES_FILE"
    elif [[ -n "$DATASET" ]]; then
        [[ -d "$TASKS_ROOT" ]] || die "task repo not fetched (no $TASKS_ROOT). Run 'fetch' first or pass --tasks-root."
        python3 "${SCRIPT_DIR}/select-instances.py" --tasks-root "$TASKS_ROOT" --dataset "$DATASET" > "$INSTANCES_FILE"
    elif [[ -f "$INSTANCES_FILE" ]]; then
        log "reusing existing ${INSTANCES_FILE}"
    else
        die "no instance source: pass --ids, --instances FILE, or --dataset NAME (or run 'select' first)"
    fi
    load_instances_file "$INSTANCES_FILE"
    [[ ${#INSTANCES[@]} -gt 0 ]] || die "instance list is empty after filtering comments/blanks"
    log "resolved ${#INSTANCES[@]} instance(s)"
}

manifest_append() {
    local iid="$1" tag="$2" rc="$3" elapsed="$4" size_mb="$5" img_id="$6" stage="$7"
    local commit="unknown"
    [[ -f "${WORK_DIR}/tasks.commit" ]] && commit="$(cat "${WORK_DIR}/tasks.commit")"
    printf '{"stage":"%s","iid":"%s","tag":"%s","rc":%s,"elapsed_s":%s,"size_mb":%s,"image_id":"%s","tasks_commit":"%s","ts":"%s"}\n' \
        "$stage" "$iid" "$tag" "$rc" "$elapsed" "$size_mb" "$img_id" "$commit" "$(_ts)" >> "$MANIFEST"
}

# --------------------------------------------------------------------------
# Stages
# --------------------------------------------------------------------------
cmd_fetch() {
    need git
    if [[ $DRY_RUN -eq 1 ]]; then
        log "DRY-RUN: would fetch+checkout pinned ${TASKS_REF} from ${TASKS_REPO_URL} into ${TASKS_DIR}"
        return 0
    fi
    mkdir -p "$WORK_DIR"
    # Fetch the PINNED ref explicitly (sha, branch, or tag) and check it out --
    # never silently fall back to the default-branch HEAD. TASKS_REF is the
    # reproducibility anchor (oracle review P0-5): a fresh `git clone --depth 1`
    # only contains the default-branch tip, so once main advances past the pin the
    # old code warned and continued at HEAD, recording the wrong commit and
    # exiting 0. An unfetchable or unverifiable pin is now a hard error.
    if [[ -d "${TASKS_DIR}/.git" ]]; then
        git -C "$TASKS_DIR" remote set-url origin "$TASKS_REPO_URL" 2>/dev/null \
            || git -C "$TASKS_DIR" remote add origin "$TASKS_REPO_URL"
    elif [[ -e "$TASKS_DIR" ]]; then
        die "${TASKS_DIR} exists but is not a git repo; remove it or pick another --work-dir"
    else
        mkdir -p "$TASKS_DIR"
        git -C "$TASKS_DIR" init -q
        git -C "$TASKS_DIR" remote add origin "$TASKS_REPO_URL"
    fi
    if ! git -C "$TASKS_DIR" fetch --depth 1 origin "$TASKS_REF"; then
        die "cannot fetch pinned ref '${TASKS_REF}' from ${TASKS_REPO_URL}. (sha pins require the server to allow fetch-by-sha; pin a branch/tag instead, or unshallow with: git -C ${TASKS_DIR} fetch --unshallow)"
    fi
    if ! git -C "$TASKS_DIR" checkout -q FETCH_HEAD; then
        die "cannot checkout fetched ref '${TASKS_REF}'"
    fi
    local head; head="$(git -C "$TASKS_DIR" rev-parse HEAD)"
    # When the pin is a sha (full or abbreviated), the resolved HEAD must be it.
    if [[ "$TASKS_REF" =~ ^[0-9a-fA-F]{7,40}$ ]]; then
        case "$head" in
            "$TASKS_REF"*) : ;;
            *) die "pinned sha ${TASKS_REF} did not resolve to itself (HEAD=${head:0:12})" ;;
        esac
    fi
    echo "$head" > "${WORK_DIR}/tasks.commit"
    [[ -d "$TASKS_ROOT" ]] || die "task repo has no tasks/ dir at ${TASKS_ROOT}"
    log "task repo ready at ${head:0:12} (pinned ${TASKS_REF:0:12}; $(( $(ls -1 "$TASKS_ROOT" | wc -l) )) task dirs)"
}

cmd_select() {
    resolve_instances
    log "wrote ${#INSTANCES[@]} instance(s) to ${INSTANCES_FILE}"
}

cmd_convert() {
    resolve_instances
    [[ $DRY_RUN -eq 1 ]] && { log "DRY-RUN: would convert ${#INSTANCES[@]} Dockerfile(s) into ${CONTEXTS_DIR}"; return 0; }
    need python3
    local args=(--tasks-root "$TASKS_ROOT" --contexts-dir "$CONTEXTS_DIR" --fixes "$FIXES")
    [[ $FORCE -eq 1 ]] && args+=(--force)
    python3 "${SCRIPT_DIR}/convert.py" "${args[@]}" "${INSTANCES[@]}"
}

build_one() {
    local iid="$1"
    local tag; tag="$(local_tag "$iid")"
    local rtag; rtag="$(remote_tag "$iid")"
    local ctx="${CONTEXTS_DIR}/${iid}"
    if [[ ! -f "${ctx}/Dockerfile" ]]; then
        warn "[${iid}] no converted Dockerfile at ${ctx}/Dockerfile -- run 'convert' first"
        return 1
    fi
    # --push streams each image (build -> push -> drop the local copy), so the
    # registry -- not the local store -- is the source of truth for "already done".
    # Without --push we build locally and also skip images already built locally.
    if [[ $FORCE -ne 1 ]]; then
        if [[ $DO_PUSH -eq 1 ]]; then
            if [[ $SKIP_DONE -eq 1 ]] && [[ -n "$REGISTRY" ]] \
                    && docker manifest inspect "$rtag" >/dev/null 2>&1; then
                log "[${iid}] already in registry (${rtag}); skip (--skip-done; --force to rebuild)"
                return 0
            fi
        else
            if docker image inspect "$tag" >/dev/null 2>&1; then
                log "[${iid}] already built (${tag}); skip (--force to rebuild)"
                return 0
            fi
            if [[ $SKIP_DONE -eq 1 ]] && [[ -n "$REGISTRY" ]] \
                    && docker manifest inspect "$rtag" >/dev/null 2>&1; then
                log "[${iid}] already in registry (${rtag}); skip (--skip-done; --force to rebuild)"
                return 0
            fi
        fi
    fi
    if [[ $DRY_RUN -eq 1 ]]; then
        if [[ $DO_PUSH -eq 1 ]]; then
            log "DRY-RUN: docker build --platform=linux/arm64 -t ${rtag} ${ctx} && docker push ${rtag} && docker rmi ${rtag}"
        else
            log "DRY-RUN: docker build --platform=linux/arm64 --progress=plain -t ${tag} ${ctx}"
        fi
        return 0
    fi
    local start end elapsed rc size size_mb img_id out_tag stage verb
    if [[ $DO_PUSH -eq 1 ]]; then
        out_tag="$rtag"; stage="push"; verb="BUILD/PUSH"
        log "[${iid}] building+pushing ${rtag} (local copy removed after push)"
    else
        out_tag="$tag"; stage="build"; verb="BUILD"
        log "[${iid}] building ${tag}"
    fi
    start=$(date +%s)
    rc=0
    docker build --platform=linux/arm64 --progress=plain -t "$out_tag" "$ctx" > "${LOGS_DIR}/build-${iid}.log" 2>&1 || rc=$?
    if [[ $rc -eq 0 ]] && [[ $DO_PUSH -eq 1 ]]; then
        docker push "$rtag" >> "${LOGS_DIR}/build-${iid}.log" 2>&1 || rc=$?
    fi
    end=$(date +%s); elapsed=$((end - start))
    size=$(docker image inspect "$out_tag" --format '{{.Size}}' 2>/dev/null || echo 0)
    size_mb=$((size / 1024 / 1024))
    img_id=$(docker image inspect "$out_tag" --format '{{.Id}}' 2>/dev/null || echo unknown)
    # --push: once the image is in the registry, drop the local copy so disk stays
    # bounded. On a failed push nothing was pushed, so we keep the local image for
    # a retry to re-push.
    if [[ $DO_PUSH -eq 1 ]] && [[ $rc -eq 0 ]]; then
        docker rmi "$rtag" >/dev/null 2>&1 || true
    fi
    if [[ $rc -eq 0 ]]; then
        if [[ $DO_PUSH -eq 1 ]]; then
            log "[${iid}] OK pushed elapsed=${elapsed}s size=${size_mb}MB id=${img_id:7:19} (local rmi'd)"
        else
            log "[${iid}] OK elapsed=${elapsed}s size=${size_mb}MB id=${img_id:7:19}"
        fi
        manifest_append "$iid" "$out_tag" 0 "$elapsed" "$size_mb" "$img_id" "$stage"
    else
        err "[${iid}] ${verb} FAILED rc=${rc} elapsed=${elapsed}s -- see ${LOGS_DIR}/build-${iid}.log"
        manifest_append "$iid" "$out_tag" "$rc" "$elapsed" 0 "$img_id" "$stage"
        return 1
    fi
}

# Build the shared base prefix (ubuntu + apt + miniconda + conda init) once so
# parallel instance builds cache-hit those layers instead of each rebuilding
# them. The base is the Dockerfile prefix before the first BuildKit heredoc
# RUN (the instance-specific conda-env step); it is identical across instances,
# so one warm-up build primes the build cache for all of them.
warm_base() {
    local src="" iid
    for iid in "${INSTANCES[@]}"; do
        if [[ -f "${CONTEXTS_DIR}/${iid}/Dockerfile" ]]; then
            src="${CONTEXTS_DIR}/${iid}/Dockerfile"; break
        fi
    done
    if [[ -z "$src" ]]; then
        warn "warm-up: no converted Dockerfile found; skipping (run 'convert' first)"
        return 0
    fi
    if ! grep -q '^RUN <<' "$src"; then
        warn "warm-up: no BuildKit heredoc ('RUN <<EOF') in ${src}; skipping base warm-up"
        return 0
    fi
    local base_df="${LOGS_DIR}/base-warmup.Dockerfile"
    local warm_tag="${NAME_PREFIX}.base-warmup:${IMAGE_TAG}"
    awk '/^RUN <</ { exit } { print }' "$src" > "$base_df"
    log "warming base cache from ${src} (prefix before first 'RUN <<EOF')"
    if docker build --platform=linux/arm64 --progress=plain -t "$warm_tag" -f "$base_df" "$(dirname "$src")" \
            > "${LOGS_DIR}/base-warmup.log" 2>&1; then
        log "base cache warm (${warm_tag})"
    else
        warn "base warm-up failed (see ${LOGS_DIR}/base-warmup.log); parallel builds will be slower"
    fi
}

build_sequential() {
    local overall_rc=0 iid
    for iid in "${INSTANCES[@]}"; do
        build_one "$iid" || overall_rc=1
    done
    return $overall_rc
}

# Bounded parallel build pool, bash 3.2-compatible (no `wait -n`). Each build
# runs in a subshell that records its exit code to a temp file; the throttle
# polls those files to keep at most $JOBS builds in flight. Per-image build logs
# and manifest appends are already per-instance, so concurrency is safe.
build_parallel() {
    local rc_dir; rc_dir="$(mktemp -d)"
    local overall_rc=0
    local -a started=()
    local iid p running rc
    for iid in "${INSTANCES[@]}"; do
        while true; do
            running=0
            for p in ${started[@]+"${started[@]}"}; do
                [[ -e "${rc_dir}/${p}.rc" ]] || running=$((running+1))
            done
            [[ $running -lt $JOBS ]] && break
            sleep 1
        done
        started+=("$iid")
        (
            build_one "$iid"
            echo $? > "${rc_dir}/${iid}.rc"
        ) &
    done
    wait
    for iid in "${INSTANCES[@]}"; do
        rc="$(cat "${rc_dir}/${iid}.rc" 2>/dev/null || echo 1)"
        [[ "$rc" -ne 0 ]] && overall_rc=1
    done
    rm -rf "$rc_dir"
    return $overall_rc
}

cmd_build() {
    need docker
    resolve_instances
    [[ $DRY_RUN -eq 1 ]] && { log "DRY-RUN: would build ${#INSTANCES[@]} image(s) (jobs=${JOBS})"; return 0; }
    mkdir -p "$LOGS_DIR"
    local overall_rc=0
    set +e
    if [[ $JOBS -gt 1 ]]; then
        warm_base
        build_parallel
    else
        build_sequential
    fi
    overall_rc=$?
    set -e
    if [[ $overall_rc -ne 0 ]]; then
        err "one or more builds failed (see ${LOGS_DIR} and ${MANIFEST})"
    else
        log "all ${#INSTANCES[@]} image(s) built"
    fi
    return $overall_rc
}

golden_one() {
    local iid="$1"
    local tag; tag="$(local_tag "$iid")"
    local cname="gold-${iid}"
    local ctx="${CONTEXTS_DIR}/${iid}"
    if ! docker image inspect "$tag" >/dev/null 2>&1; then
        warn "[${iid}] image ${tag} not built -- run 'build' first"
        return 1
    fi
    if [[ ! -f "${ctx}/gold.patch" || ! -f "${ctx}/eval.sh" ]]; then
        warn "[${iid}] missing gold.patch/eval.sh in ${ctx} -- run 'convert' first"
        return 1
    fi
    log "[${iid}] golden check (container ${cname})"
    docker rm -f "$cname" >/dev/null 2>&1 || true
    if ! docker run -d --name "$cname" "$tag" sleep infinity >/dev/null; then
        err "[${iid}] container run failed"; return 1
    fi
    docker cp "${ctx}/gold.patch" "${cname}":/tmp/gold.patch || { docker rm -f "$cname" >/dev/null 2>&1 || true; return 1; }
    docker cp "${ctx}/eval.sh"    "${cname}":/tmp/eval.sh    || { docker rm -f "$cname" >/dev/null 2>&1 || true; return 1; }
    if ! docker exec "$cname" bash -c 'cd /testbed && git apply /tmp/gold.patch && echo PATCH_OK' \
            > "${LOGS_DIR}/${iid}.patch.log" 2>&1 || ! grep -q PATCH_OK "${LOGS_DIR}/${iid}.patch.log"; then
        err "[${iid}] gold.patch failed to apply -- see ${LOGS_DIR}/${iid}.patch.log"
        docker rm -f "$cname" >/dev/null 2>&1 || true
        return 1
    fi
    local start end elapsed rc
    start=$(date +%s)
    if command -v timeout >/dev/null 2>&1; then
        timeout "$GOLDEN_EVAL_TIMEOUT" docker exec "$cname" bash /tmp/eval.sh > "${LOGS_DIR}/${iid}.eval.log" 2>&1
        rc=$?
    else
        docker exec "$cname" bash /tmp/eval.sh > "${LOGS_DIR}/${iid}.eval.log" 2>&1
        rc=$?
    fi
    end=$(date +%s); elapsed=$((end - start))
    log "[${iid}] eval rc=${rc} elapsed=${elapsed}s lines=$(wc -l < "${LOGS_DIR}/${iid}.eval.log" 2>/dev/null || echo 0)"
    docker rm -f "$cname" >/dev/null 2>&1 || true
    manifest_append "$iid" "$tag" "$rc" "$elapsed" 0 "gold-check" validate
    return $rc
}

cmd_validate() {
    need docker
    need python3
    resolve_instances
    [[ $DRY_RUN -eq 1 ]] && { log "DRY-RUN: would golden-check ${#INSTANCES[@]} image(s)"; return 0; }
    mkdir -p "$LOGS_DIR"
    local overall_rc=0 iid
    set +e
    for iid in "${INSTANCES[@]}"; do
        golden_one "$iid" || overall_rc=1
    done
    log "grading eval logs against tests.json"
    python3 "${SCRIPT_DIR}/grade.py" --eval-dir "$LOGS_DIR" --tests-root "$CONTEXTS_DIR" \
        --instances-file "$INSTANCES_FILE" --json "${LOGS_DIR}/grade.json" || overall_rc=1
    set -e
    return $overall_rc
}

push_one() {
    local iid="$1"
    local ltag rtag; ltag="$(local_tag "$iid")"; rtag="$(remote_tag "$iid")"
    if ! docker image inspect "$ltag" >/dev/null 2>&1; then
        warn "[${iid}] ${ltag} not built -- run 'build' first"
        return 1
    fi
    if [[ $DRY_RUN -eq 1 ]]; then
        log "DRY-RUN: docker tag ${ltag} ${rtag} && docker push ${rtag}"
        return 0
    fi
    log "[${iid}] pushing ${rtag}"
    docker tag "$ltag" "$rtag" || return 1
    if docker push "$rtag"; then
        log "[${iid}] pushed ${rtag}"
        manifest_append "$iid" "$rtag" 0 0 0 "-" push
    else
        err "[${iid}] push failed"
        return 1
    fi
}

cmd_push() {
    need docker
    [[ -n "$REGISTRY" ]] || die "REGISTRY is empty; pass --registry URL or set REGISTRY"
    resolve_instances
    local overall_rc=0 iid
    set +e
    for iid in "${INSTANCES[@]}"; do
        push_one "$iid" || overall_rc=1
    done
    set -e
    return $overall_rc
}

cmd_all() {
    log "=== stage: fetch ===";    cmd_fetch
    log "=== stage: select ===";   cmd_select
    log "=== stage: convert ===";  cmd_convert
    local rc=0
    # With --push the build stage streams each image (build -> push -> rmi local),
    # so there is no separate push stage and nothing is left locally to validate.
    log "=== stage: build ===";    cmd_build  || rc=1
    if [[ $DO_VALIDATE -eq 1 ]]; then
        if [[ $DO_PUSH -eq 1 ]]; then
            warn "--validate skipped with --push: streamed images are removed locally after pushing; validate a re-pulled sample separately"
        else
            log "=== stage: validate ==="; cmd_validate || rc=1
        fi
    fi
    if [[ $rc -eq 0 ]]; then log "=== ALL DONE (ok) ==="; else err "=== ALL DONE with failures (rc=${rc}) ==="; fi
    return $rc
}

cmd_clean() {
    if [[ $DRY_RUN -eq 1 ]]; then log "DRY-RUN: would rm -rf ${WORK_DIR}"; return 0; fi
    rm -rf "$WORK_DIR"
    log "removed ${WORK_DIR} (local images are NOT removed; use docker rmi for that)"
}

main() {
    parse_args "$@"
    case "$SUBCMD" in
        fetch)   cmd_fetch ;;
        select)  cmd_select ;;
        convert) cmd_convert ;;
        build)   cmd_build ;;
        validate) cmd_validate ;;
        push)    cmd_push ;;
        all)     cmd_all ;;
        clean)   cmd_clean ;;
        help|-h|--help) usage ;;
        *)       err "unknown command: ${SUBCMD}"; usage ;;
    esac
}

main "$@"
