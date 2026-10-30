#!/usr/bin/env bash
#
# Lifecycle for the llm-benchmark dependency mirror.
#
#   bash dependency-proxy/run.sh up            start the mirror (default verb)
#   bash dependency-proxy/run.sh down          stop it, keeping the cache
#   bash dependency-proxy/run.sh restart       down then up
#   bash dependency-proxy/run.sh status        is it up, how full is the cache, hit rate
#   bash dependency-proxy/run.sh health        one request, exit 0/1
#   bash dependency-proxy/run.sh logs          follow the access log
#   bash dependency-proxy/run.sh docker-args   print the docker args that enable the mirror
#   bash dependency-proxy/run.sh warm          pull the Java track's dependency set into the cache
#   bash dependency-proxy/run.sh reset         stop and delete the cached artifacts
#
# Environment:
#   DEP_PROXY_IMAGE   nginx image          (default nginx:1.27-alpine)
#   DEP_PROXY_PORT    host port published  (default 8088; 8080 and 8081 are taken by this repo)
#   DEP_PROXY_IFACE   host bind address    (default 0.0.0.0 so other machines can use the
#                                     mirror; set 127.0.0.1 to keep it on this box only)
#   DEP_PROXY_NET     docker network to create and attach (default llmb-dep-proxy-net). This is
#                                     not optional in effect: nginx.conf resolves its upstreams
#                                     through Docker's embedded DNS at 127.0.0.11, which only
#                                     answers on a user-defined network. On the default bridge the
#                                     mirror starts and then 502s everything.
#   DEP_PROXY_HOSTNAME  container name, also the DNS name for containers on that network
#                                     (default llmb-dep-proxy).
#   MIRROR_URL        full override of the URL handed to benchmark containers, e.g.
#                     http://192.168.1.50:8088/maven2-cdn to put a run on Sonatype's own CDN
#                     instead of the copy that is not rate limited.
#   LLMB_RUNNER_IMAGE image to run the toolchain checks in
#                     (default ghcr.io/dylanschell/llm-benchmark-runner:latest)

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CONTAINER="${DEP_PROXY_HOSTNAME:-llmb-dep-proxy}"
VOLUME=llmb-dep-mirror-cache

IMAGE="${DEP_PROXY_IMAGE:-nginx:1.27-alpine}"
PORT="${DEP_PROXY_PORT:-8088}"
IFACE="${DEP_PROXY_IFACE:-0.0.0.0}"
NET="${DEP_PROXY_NET:-llmb-dep-proxy-net}"
RUNNER_IMAGE="${LLMB_RUNNER_IMAGE:-ghcr.io/dylanschell/llm-benchmark-runner:latest}"

# The mirror's URL *as a benchmark container sees it*. Containers the harness launches live on the
# default bridge, so they reach this through the published port on the Docker host; a container
# attached to $NET can use the container name instead, which skips the host round trip.
if [[ "${DEP_PROXY_SAME_NET:-0}" == "1" ]]; then
    MIRROR_ORIGIN="http://${CONTAINER}:8080"
else
    MIRROR_ORIGIN="http://host.docker.internal:${PORT}"
fi
MIRROR_URL="${MIRROR_URL:-${MIRROR_ORIGIN}/maven2}"

log() { echo "$*" >&2; }

usage() { sed -n '3,31p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2; exit 2; }

running() { [[ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || true)" == "true" ]]; }

count_in_log() { docker logs "${CONTAINER}" 2>&1 | grep -c "$1" || true; }

# One argument per line: what any benchmark container needs in order to route its dependency
# fetches through the mirror. Used by smoke-test.sh and warm, and printed by `docker-args` for
# manual `docker run`.
#
# Two mounts and one variable:
#   ~/.gradle/init.d  Gradle auto-loads every *.gradle found here
#   ~/.m2             Maven auto-reads settings.xml here, and reuses the local repo across runs
#
# ~/.m2 is mounted as a *directory* rather than settings.xml as a file on purpose: Docker creates a
# missing bind-mount parent as root, and Maven has to be able to write its local repository there.
docker_args() {
    mkdir -p "${HERE}/maven"
    # The runner image's user is uid/gid 1000. Docker Desktop is permissive about bind-mount
    # permissions; a Linux NAS is not, and there Maven cannot write its repository without this.
    chmod 0777 "${HERE}/maven" 2>/dev/null || true

    printf -- '-e\n'
    printf -- 'LLMB_DEP_MIRROR_URL=%s\n' "${MIRROR_URL}"
    printf -- '-v\n'
    printf -- '%s/gradle/init.d:/home/runner/.gradle/init.d:ro\n' "${HERE}"
    printf -- '-v\n'
    printf -- '%s/maven:/home/runner/.m2\n' "${HERE}"
    if [[ "${DEP_PROXY_SAME_NET:-0}" == "1" ]]; then
        printf -- '--network\n%s\n' "${NET}"
    else
        # host-gateway, so host.docker.internal resolves on a Linux engine too and not only on
        # Docker Desktop.
        printf -- '--add-host\nhost.docker.internal:host-gateway\n'
    fi
}

# Run one container with the mirror wired in, args passed through.
with_mirror() {
    local args=()
    while IFS= read -r line; do args+=("$line"); done < <(docker_args)
    docker run --rm "${args[@]}" "$@"
}

do_up() {
    if running; then
        log "${CONTAINER} is already up on ${IFACE}:${PORT}"
        return 0
    fi
    # Not optional: see the DEP_PROXY_NET note in the header.
    docker network create "${NET}" >/dev/null 2>&1 || true
    docker rm -f "${CONTAINER}" >/dev/null 2>&1 || true
    local net_args=(--network "${NET}")
    docker run -d --name "${CONTAINER}" "${net_args[@]}" \
        -p "${IFACE}:${PORT}:8080" \
        -v "${HERE}/nginx.conf:/etc/nginx/nginx.conf:ro" \
        -v "${HERE}/proxy-headers.conf:/etc/nginx/proxy-headers.conf:ro" \
        -v "${VOLUME}:/var/cache/nginx" \
        --memory 256m \
        --restart unless-stopped \
        --label com.llm-benchmark.component=dependency-proxy \
        "${IMAGE}" >/dev/null

    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if running && do_health >/dev/null 2>&1; then
            log "dependency mirror up on ${IFACE}:${PORT}"
            log "containers reach it at ${MIRROR_URL}"
            return 0
        fi
        sleep 1
    done
    log "mirror did not become healthy; recent log:"
    docker logs --tail 20 "${CONTAINER}" 2>&1 | sed 's/^/  /' >&2
    return 1
}

do_health() { curl -fsS -o /dev/null "http://127.0.0.1:${PORT}/healthz"; }

do_status() {
    if ! running; then
        log "container: not running"
        return 1
    fi
    if do_health >/dev/null 2>&1; then
        log "container: running on ${IFACE}:${PORT}, health ok"
    else
        log "container: running but /healthz FAILED"
    fi
    local size
    size="$(docker run --rm -v "${VOLUME}:/v:ro" --entrypoint du "${IMAGE}" -sh /v 2>/dev/null | awk '{print $1}')"
    log "cache:     ${size:-0} of 20g on volume ${VOLUME}"
    log "mirror:    ${MIRROR_URL} (as a benchmark container sees it)"
    log "traffic:   $(count_in_log 'cache="MISS"') fetched upstream, $(count_in_log 'cache="HIT"') served from cache, $(count_in_log 'upstream="429"') upstream 429s"
}

do_down() {
    if docker rm -f "${CONTAINER}" >/dev/null 2>&1; then
        log "stopped (cache volume kept)"
    else
        log "was not running"
    fi
}

do_reset() {
    do_down
    if docker volume rm "${VOLUME}" >/dev/null 2>&1; then
        log "cache volume deleted"
    else
        log "no cache volume to delete"
    fi
}

# Warm the cache by resolving the Java track's real dependency graph once, through the mirror,
# using the Gradle already extracted in the runner image. Building rather than listing URLs is
# deliberate: the build owns the coordinates and their transitive graph, so a hand-maintained URL
# list would drift the moment the track bumps a version.
do_warm() {
    running || { log "mirror is not up; run: bash run.sh up"; return 1; }
    local tmp
    tmp="$(mktemp -d)"
    cat >"${tmp}/build.gradle" <<'GRADLE'
plugins { id 'java' }
repositories { mavenCentral() }
dependencies {
    // Mirrors the Exercism Java track's build.gradle. This file exists so the first benchmark run
    // hits a warm cache, which it only does while these versions match the exercises'.
    testImplementation platform('org.junit:junit-bom:5.10.0')
    testImplementation 'org.junit.jupiter:junit-jupiter'
    testImplementation 'org.assertj:assertj-core:3.25.1'
}
test { useJUnitPlatform() }
GRADLE
    mkdir -p "${tmp}/src/test/java"
    cat >"${tmp}/src/test/java/WarmCacheTest.java" <<'JAVA'
import org.junit.jupiter.api.Test;
import static org.assertj.core.api.Assertions.assertThat;

class WarmCacheTest {
    @Test
    void dependenciesResolve() {
        assertThat(1).isEqualTo(1);
    }
}
JAVA

    log "resolving the Java track dependency graph through the mirror..."
    # Not `gradlew`: a generated project has no wrapper, and fetching one would defeat the point.
    # The runner image already carries the extracted Gradle distribution the exercises' wrapper
    # would otherwise download, so call it directly.
    if ! with_mirror -v "${tmp}:/workspace" -w /workspace --entrypoint bash "${RUNNER_IMAGE}" -lc '
            gradle_bin="$(ls /home/runner/.gradle/wrapper/dists/*/*/gradle-*/bin/gradle | head -1)"
            "${gradle_bin}" test --no-daemon -q
        '; then
        rm -rf "${tmp}"
        log "warm failed (see above)"
        return 1
    fi
    rm -rf "${tmp}"
    log "cache warmed: ${VOLUME} now holds the Java track dependency graph"
}

case "${1:-up}" in
    up)          do_up ;;
    down)        do_down ;;
    restart)     do_down; do_up ;;
    status)      do_status ;;
    health)      do_health ;;
    logs)        docker logs -f "${CONTAINER}" ;;
    # One argument per line, for `while read` / mapfile callers. Deliberately not flattened:
    # squashing it to a single line hands `docker run` one argument containing spaces, which
    # silently drops every mount and the env var, and the build then goes straight to the real
    # repository while appearing to be mirrored.
    docker-args) docker_args ;;
    docker-args-flat) docker_args | tr '\n' ' '; echo ;;
    warm)        do_warm ;;
    reset)       do_reset ;;
    *)           usage ;;
esac
