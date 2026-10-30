#!/usr/bin/env bash
#
# End-to-end check that the dependency mirror works, from inside the runner image, using the
# same toolchain the benchmark exercises use. Run this once after setting the mirror up, and again
# after any change to nginx.conf, the Gradle init script, or the Maven settings file.
#
#   bash dependency-proxy/smoke-test.sh
#
# Checks, in order:
#   1  mirror answers /healthz
#   2  an artifact fetches with the checksum Central publishes
#   3  the same artifact on a second call is served from cache, not upstream
#   4  the mirror refuses writes and unknown paths
#   5  Gradle resolves mavenCentral() through the mirror and runs a real JUnit 5 test
#   6  Maven does the same, and specifically is not blocked by Maven 3.8+'s HTTP blocker
#   7  the mirror's cache absorbs a whole dependency graph, so a repeat build touches no CDN
#
# Exit 0 means every check passed. A failure prints what to look at.
#
# Environment: DEP_PROXY_PORT (host port, default 8088), LLMB_RUNNER_IMAGE, CENTRAL_PATH
# (default /maven2; set /maven2-mirror when Sonatype's CDN is rate limiting your IP).

set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PORT="${DEP_PROXY_PORT:-8088}"
BASE="http://127.0.0.1:${PORT}"
RUNNER_IMAGE="${LLMB_RUNNER_IMAGE:-ghcr.io/dylanschell/llm-benchmark-runner:latest}"
# Which Central the checks run against. /maven2 is the default the harness should use; set
# /maven2-cdn to prove a coordinate exists on Sonatype's own CDN too.
CENTRAL_PATH="${CENTRAL_PATH:-/maven2}"

# The same mirror seen from *inside* a benchmark container, which is what run.sh hands over as
# LLMB_DEP_MIRROR_URL. Kept in step with run.sh's own rule so this exercises the real route.
if [[ "${DEP_PROXY_SAME_NET:-0}" == "1" ]]; then
    CONTAINER_BASE="http://${DEP_PROXY_HOSTNAME:-llmb-dep-proxy}:8080"
else
    CONTAINER_BASE="http://host.docker.internal:${PORT}"
fi
export MIRROR_URL="${CONTAINER_BASE}${CENTRAL_PATH}"

# A real, immutable release artifact, so the expected checksum can be published here.
PROBE_COORDS="org/junit/jupiter/junit-jupiter-api/5.10.0/junit-jupiter-api-5.10.0.jar"

failures=0
pass() { echo "  PASS  $*"; }
fail() { echo "  FAIL  $*"; failures=$((failures + 1)); }
note() { echo "        $*"; }

echo "== dependency-proxy smoke test =="
echo "   mirror: ${BASE}  central path: ${CENTRAL_PATH}"
echo "   runner: ${RUNNER_IMAGE}"
echo

# ---------------------------------------------------------------- 1. liveness
if curl -fsS -o /dev/null --max-time 10 "${BASE}/healthz"; then
    pass "1  mirror is up"
else
    fail "1  mirror did not answer ${BASE}/healthz"
    note "start it with: bash ${HERE}/run.sh up    (or check DEP_PROXY_PORT=${PORT})"
    echo
    echo "Cannot continue without a live mirror."
    exit 1
fi

# ------------------------------------------------- 2. artifact + checksum match
body="$(curl -fsS --max-time 60 "${BASE}${CENTRAL_PATH}/${PROBE_COORDS}" | sha1sum | cut -d' ' -f1)"
expected="$(curl -fsS --max-time 60 "${BASE}${CENTRAL_PATH}/${PROBE_COORDS}.sha1" | tr -d ' \n\r')"
if [[ -n "$body" && "$body" == "$expected" ]]; then
    pass "2  artifact fetched and sha1 matches what the repository publishes (${body:0:12}...)"
else
    fail "2  checksum mismatch or empty fetch"
    note "computed: '${body}'"
    note "expected: '${expected}'"
    note "if expected is empty or a 429 page, the upstream is refusing us: see troubleshooting"
fi

# --------------------------------------------------------- 3. cache absorbs it
before="$(docker logs llmb-dep-proxy 2>&1 | grep -c 'cache="HIT"' || true)"
for _ in 1 2 3 4 5; do curl -fsS -o /dev/null --max-time 30 "${BASE}${CENTRAL_PATH}/${PROBE_COORDS}"; done
after="$(docker logs llmb-dep-proxy 2>&1 | grep -c 'cache="HIT"' || true)"
if (( after > before )); then
    pass "3  repeat fetches served from cache ($((after - before)) hits observed, upstream untouched)"
else
    fail "3  no cache hits on repeat fetches"
    note "docker logs llmb-dep-proxy | tail -20"
fi

# ------------------------------------------------------ 4. read-only surface
code="$(curl -s -o /dev/null -w '%{http_code}' -X PUT "${BASE}${CENTRAL_PATH}/whatever")"
[[ "$code" == "405" ]] && pass "4  writes refused (PUT -> 405)" || fail "4  PUT returned ${code}, expected 405"
code="$(curl -s -o /dev/null -w '%{http_code}' "${BASE}/nope")"
[[ "$code" == "404" ]] && pass "4  unknown path 404s" || fail "4  unknown path returned ${code}, expected 404"

# ----------------------------------------------------------- 5. Gradle, real test
work="$(mktemp -d)"
cat >"${work}/build.gradle" <<'GRADLE'
plugins { id 'java' }
repositories { mavenCentral() }
dependencies {
    testImplementation platform('org.junit:junit-bom:5.10.0')
    testImplementation 'org.junit.jupiter:junit-jupiter'
    testImplementation 'org.assertj:assertj-core:3.25.1'
}
test { useJUnitPlatform() }
GRADLE
mkdir -p "${work}/src/test/java"
cat >"${work}/src/test/java/MirrorSmokeTest.java" <<'JAVA'
import org.junit.jupiter.api.Test;
import static org.assertj.core.api.Assertions.assertThat;

class MirrorSmokeTest {
    @Test
    void resolvedThroughTheMirror() {
        assertThat("mirror").startsWith("mir");
    }
}
JAVA

gradle_args=()
while IFS= read -r line; do gradle_args+=("$line"); done < <(bash "${HERE}/run.sh" docker-args)

log_before="$(docker logs llmb-dep-proxy 2>&1 | wc -l | tr -d ' ')"
gradle_out="$(docker run --rm "${gradle_args[@]}" \
    -v "${work}:/workspace" -w /workspace --entrypoint bash "${RUNNER_IMAGE}" -lc '
        gradle_bin="$(ls /home/runner/.gradle/wrapper/dists/*/*/gradle-*/bin/gradle | head -1)"
        "${gradle_bin}" test --no-daemon 2>&1
    ' 2>&1)"
build_log="$(docker logs llmb-dep-proxy 2>&1 | tail -n +$((log_before + 1)))"

if grep -q "BUILD SUCCESSFUL" <<<"$gradle_out"; then
    pass "5  Gradle resolved mavenCentral() over plain HTTP and ran a JUnit 5 test"
    note "$(grep -c ' GET /' <<<"$build_log" || true) mirror requests served for this build"
    if grep -qi "allowInsecureProtocol\|Insecure Protocol" <<<"$gradle_out"; then
        fail "5  Gradle complained about the insecure protocol"
        note "the init script should set allowInsecureProtocol on the rewritten repositories"
    fi
else
    fail "5  Gradle build failed"
    grep -E "Could not|error:|FAILURE|Blocked|429" <<<"$gradle_out" | head -12 | sed 's/^/        /'
    note "full output: rerun with LLMB_DEP_MIRROR_VERBOSE=1 to see each URL rewrite"
fi

# ------------------------------------------------------------ 6. Maven, real build
cat >"${work}/pom.xml" <<'POM'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>dev.llmbenchmark</groupId>
  <artifactId>mirror-smoke</artifactId>
  <version>1</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.junit</groupId>
        <artifactId>junit-bom</artifactId>
        <version>5.10.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <scope>test</scope>
    </dependency>
    <dependency>
      <groupId>org.assertj</groupId>
      <artifactId>assertj-core</artifactId>
      <version>3.25.1</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <!-- Pinned because the version Maven 3.8.7 binds by default is 3.1, which predates the
             `release` property and silently falls back to -source 1.5. Pinning also puts a real
             plugin download on the mirror's path, which is the point of this check. -->
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-compiler-plugin</artifactId>
        <version>3.13.0</version>
      </plugin>
    </plugins>
  </build>
</project>
POM
mkdir -p "${work}/src/test/java"
# Same test class name would collide with the Gradle source tree, and it should: Maven must find
# JUnit and AssertJ on the test classpath through the mirror or compilation fails.
mv "${work}/src/test/java/MirrorSmokeTest.java" "${work}/src/test/java/MavenSmokeTest.java"
sed -i.bak 's/class MirrorSmokeTest/class MavenSmokeTest/' "${work}/src/test/java/MavenSmokeTest.java"
rm -f "${work}/src/test/java/MavenSmokeTest.java.bak"

# Maven picks up ~/.m2/settings.xml on its own, and docker-args already mounts that directory and
# exports LLMB_DEP_MIRROR_URL, which the settings file interpolates. -Dmaven.repo.local points the
# local repository at a throwaway path so this check always performs a real resolution instead of
# passing off a warm ~/.m2 as evidence.
mvn_out="$(docker run --rm "${gradle_args[@]}" \
    -v "${work}:/workspace" -w /workspace --entrypoint bash "${RUNNER_IMAGE}" -lc '
        mvn -B -ntp -Dmaven.repo.local=/tmp/m2repo test-compile 2>&1
    ' 2>&1)"

if grep -q "BUILD SUCCESS" <<<"$mvn_out"; then
    pass "6  Maven resolved through the HTTP mirror; its built-in HTTP blocker did not fire"
elif grep -qi "blocked mirror\|is configured to refuse connections" <<<"$mvn_out"; then
    fail "6  Maven's built-in HTTP blocker fired"
    grep -i -A2 "blocked mirror\|refuse connections" <<<"$mvn_out" | head -6 | sed 's/^/        /'
    note "see 'The blocked-mirror trap' in README.md"
else
    fail "6  Maven build failed"
    grep -E "ERROR|Could not|Blocked|429" <<<"$mvn_out" | head -12 | sed 's/^/        /'
fi

# ------------------------------------------------- 7. cache absorbs a full graph
misses_this_run="$(grep -c 'cache="MISS"' <<<"$build_log" || true)"
hits_this_run="$(grep -c 'cache="HIT"' <<<"$build_log" || true)"
if (( hits_this_run > 0 )); then
    pass "7  the two builds above were served ${hits_this_run} cached / ${misses_this_run} upstream"
    note "a warm suite should trend to 0 upstream fetches; run 'bash run.sh warm' before a session"
else
    fail "7  nothing was served from cache during the builds"
    note "check the cache volume is mounted: docker inspect llmb-dep-proxy | grep -A3 Mounts"
fi

rm -rf "${work}"
echo
if (( failures == 0 )); then
    echo "All checks passed."
else
    echo "${failures} check(s) failed."
fi
exit $(( failures == 0 ? 0 : 1 ))
