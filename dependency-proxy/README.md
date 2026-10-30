# dependency-proxy

A read-only, caching **HTTP** mirror of Maven Central, so the benchmark stops collecting `429 Too
Many Requests` from Sonatype's CDN.

## The problem, measured

Exercise containers are ephemeral (`cleanup_container` runs after every command) and the runner
image ships the Gradle *distribution* but **no dependency cache** — `/home/runner/.gradle` contains
only `gradle.properties` and `wrapper/`. So every single `./gradlew test` an agent runs re-resolves
JUnit 5 and AssertJ from `repo.maven.apache.org`, in parallel, from one IP. That host rate limits
by client IP, and the reply is a `429` served as a plain-text body where a POM should be:

```
$ curl -s https://repo.maven.apache.org/maven2/org/junit/jupiter/junit-jupiter/5.10.0/...pom
Your ip has exceeded rate limits. Find out more here https://central.sonatype.org/faq/429-error/
```

The fix has two halves, and the second one does more work than the first:

1. **Route dependency fetches somewhere that isn't rate limiting us.**
2. **Answer them from a persistent cache**, so a warm suite performs *zero* upstream fetches and
   N concurrent exercises collapse into one upstream request per artifact.

## Quick start

```bash
bash dependency-proxy/run.sh up        # nginx on 0.0.0.0:8088, cache in a named volume
bash dependency-proxy/smoke-test.sh    # 7 checks, incl. a real Gradle and a real Maven build
bash dependency-proxy/run.sh status    # cache size, hit/miss counts, upstream 429s
```

Then switch it on in `config.yaml` (`config.example.yaml` has the commented block):

```yaml
docker:
  dependency_mirror:
    enabled: true
    url: "http://host.docker.internal:8088/maven2"
```

That is the whole integration. Nothing in an exercise's `build.gradle`, nothing in a test command,
and nothing in an agent's prompt mentions the mirror.

## How it reaches the exercises

`DockerClient` adds three arguments to every `docker run` when the block is active, and *nothing*
when it is not:

| argument | why it works without touching the build |
|---|---|
| `-e LLMB_DEP_MIRROR_URL=<url>` | the one variable both configs below read |
| `-v …/gradle/init.d:/home/runner/.gradle/init.d:ro` | Gradle loads every `*.gradle` in `init.d` on every invocation |
| `-v …/maven:/home/runner/.m2` | Maven reads `settings.xml` there by itself, and keeps its local repo on the host |

Plus `--add-host host.docker.internal:host-gateway`, but only when the configured URL actually
names `host.docker.internal` — that name is built in to Docker Desktop and absent on a Linux
engine, where it must be requested.

Before the first container starts, the harness `GET`s `/healthz` once and refuses the run if the
mirror is down, naming both remedies. A dead mirror costs a startup message instead of an exercise
spent fighting a dead repository.

**The probe is not the URL you configured, and it has to be that way.** `url` is spelled as a
*container* reaches the mirror, but the probe runs in the harness process on the host — and
`host.docker.internal` is a name Docker injects into containers and does **not** resolve on the
host. Probing it verbatim fails with a connection error against a perfectly healthy mirror. So the
harness derives the probe target: the origin of `url`, with `host.docker.internal` /
`gateway.docker.internal` swapped for `127.0.0.1` (a port published for containers is published on
this machine's loopback too), `/maven2` dropped, `/healthz` appended. A URL naming a real host — a
LAN address, your NAS — is probed exactly as written. Override with
`docker.dependency_mirror.probe_url` only if this process genuinely cannot reach that port.

**Flow.** The client leg is plain HTTP; TLS is terminated by nginx:

```
Gradle / Maven  --http-->  nginx:8088  --https-->  upstream repo
  (no certs, no           (this container)         Google's Central copy, or
   truststore, no                                    Central's own CDN, or
   SNI in the JVM)                                   plugins.gradle.org
```

`nginx.conf` routes by path prefix:

| path | upstream | notes |
|---|---|---|
| `/maven2` | `maven-central.storage-download.googleapis.com` | **default.** Google's read-only copy of the same artifact namespace, not under Sonatype's per-IP limit. Verified current (it serves the same `latest` versions). |
| `/maven2-cdn` | `repo.maven.apache.org` | Sonatype's own CDN. Byte-identical coordinates, subject to the 429s. Escape hatch for an artifact published minutes ago. |
| `/gradle-plugin-portal` | `plugins.gradle.org/m2` | The portal answers `303` and points at its own CDN, so those hops aren't cached here. The Exercism Java track needs none of it — `id "java"` is a core plugin. |
| `/gradle-distributions` | `services.gradle.org/distributions` | Only useful if the track bumps its wrapper past what the image pre-installed. |

## Why these choices

**Plain HTTP, on purpose.** A *proxy* would leave the repository URL as `https`, so the JVM still
has to trust the endpoint — a self-signed CA in every runner image, or SNI problems. A *mirror*
rewrites the URL, so nothing in the container does TLS at all. The hop that used to be TLS from the
JVM becomes nginx's problem, upstream, where it is one line of config.

**A mirror of `central` only, never `mirrorOf: *`.** A pom that declares its own repository keeps
its own URL. Blindly mirroring `*` would send those coordinates to Central, where they 404, and the
failure would read as "artifact missing" rather than "wrong mirror".

**No silent fallback to the real Central.** The init script rewrites repository URLs in place rather
than adding the mirror as one repository among several. If the mirror is unreachable the build fails
fast with `Could not GET <mirror>/...`. That is deliberate: a run that quietly took a different
network path produces timing and pass/fail numbers that are not comparable with the rest of the
suite, and inconsistency is the thing a benchmark cannot afford.

**nginx rather than Nexus/Artifactory.** One 150-line config, an official 8 MB image, a few MB of
RSS, and `proxy_cache` already speaks HTTP and does the thundering-herd collapse (`proxy_cache_lock`)
that is the actual fix. A repository manager buys indexing, browsing, and hosting-your-own-artifacts
— none of which this needs, all of which cost a JVM and a gigabyte on a NAS.

**Persistence.** The artifact store is the named volume `llmb-dep-mirror-cache`, mounted at
`/var/cache/nginx`, so it survives container recreation and NAS reboots. Deleting it takes
`run.sh reset`.

| response | TTL | why |
|---|---|---|
| `200` | 30d | release artifacts are immutable |
| `maven-metadata.xml` | 5m | this is how a build learns a *new* version exists; caching it freezes the version space |
| `404` | 60s | a pinned miss would leave an artifact published a minute later unreachable |
| `301`/`302` | 1d | |

`max_size=20g` with `inactive=60d` LRU eviction; `proxy_cache_use_stale … http_429 http_503
updating` keeps serving from cache through an upstream outage or rate-limit storm, and
`proxy_cache_lock` makes ten concurrent exercises ask for one copy.

## The two HTTP gotchas, both verified rather than assumed

**Maven 3.8+'s `maven-default-http-blocker`.** The runner image ships Maven 3.8.7, whose
`/usr/share/maven/conf/settings.xml` carries a blocked mirror for `external:http:*`. It does **not**
fire here: the blocker matches on the *declared* repository's URL, and `central` is declared as
`https`, so `maven/settings.xml`'s mirror is applied first and the blocker never matches. Proven by
`smoke-test.sh` check 6, which runs a real `mvn test-compile` and fails if the message appears. If a
build ever does report `Blocked mirror for repositories`, it means a **pom declared its own
`http://` repository** — that is a pom bug, and the fix is to point that pom at the mirror, not to
delete the blocker.

**Gradle's `allowInsecureProtocol`.** Gradle 7+ refuses an `http://` repository unless that
repository opts in, so `gradle/init.d/dependency-mirror.gradle` sets it on each repository it
rewrites — scoped to those, not applied globally, and it disables no TLS.

## Ops

```bash
bash dependency-proxy/run.sh warm       # pull the Java track's dependency graph in now,
                                        # so the first run of a session is already hot
bash dependency-proxy/run.sh logs       # one line per request with cache=MISS|HIT|STALE
bash dependency-proxy/run.sh restart    # cache volume untouched
bash dependency-proxy/run.sh reset      # DELETE the cache
```

`warm` builds a throwaway Gradle project instead of listing URLs on purpose: the build owns the
coordinates and their transitive graph, so a hand-maintained list would drift the moment
`exercises.manifest.yaml` bumps a version. Keep its pinned versions in step with the Java track.

Environment knobs: `DEP_PROXY_PORT` (default 8088 — this repo already uses 8080 for the model
endpoint and 8081 for the dashboard), `DEP_PROXY_IFACE` (`0.0.0.0` so other machines can use the
mirror; `127.0.0.1` to keep it local), `DEP_PROXY_NET` (default `llmb-dep-proxy-net`), `MIRROR_URL`
(override the URL handed to containers).

On a NAS: the runner image's user is uid/gid 1000. Docker Desktop is permissive about bind-mount
ownership; a Linux engine is not, and Maven cannot write its local repository unless
`dependency-proxy/maven` is writable by 1000 (`run.sh docker-args` does the `chmod 0777`; a service
unit started as another user will not).

`compose.yaml` is the same container for people who prefer `docker compose -f
dependency-proxy/compose.yaml up -d`. It names the same network and volume as `run.sh`, so the two
are interchangeable.

## Files

| file | role |
|---|---|
| `nginx.conf` | the mirror: upstream routing, cache policy, staleness rules |
| `proxy-headers.conf` | per-location headers, in an include because nginx does not inherit `proxy_set_header` into a location that declares its own |
| `maven/settings.xml` | mirrors `central` to `$LLMB_DEP_MIRROR_URL`; mounted at `~/.m2/settings.xml` |
| `gradle/init.d/dependency-mirror.gradle` | rewrites Central/plugin-portal repository URLs to the mirror and sets `allowInsecureProtocol`; no-ops when the variable is unset |
| `run.sh` | `up` `down` `restart` `status` `health` `logs` `docker-args` `warm` `reset` |
| `smoke-test.sh` | the 7 checks, run inside the runner image |
| `compose.yaml` | the same container, declaratively |

## Troubleshooting

| symptom | cause and fix |
|---|---|
| build fails `Could not GET http://…mirror…` | mirror not running → `run.sh up`. Deliberate: it does not fall through to the real Central. |
| harness refuses the run: `http://host.docker.internal:8088/healthz is unreachable`, while `run.sh status` says healthy | you are on a build predating the probe fix, or something is genuinely wrong on loopback. The probe must target `http://127.0.0.1:8088/healthz`, because `host.docker.internal` only resolves inside containers. Check the message: it names the URL it probed. `curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8088/healthz` should print 200. |
| proxy returns `502` for everything, error log shows connect failures | the container is on the **default bridge**, where Docker's embedded DNS (`127.0.0.11`) refuses connections and `nginx.conf`'s variable-based `proxy_pass` cannot resolve. Start it with `run.sh up`, which puts it on a user-defined network. |
| Gradle resolves `https://repo.maven.apache.org` anyway | `LLMB_DEP_MIRROR_URL` never reached the container. Re-run with `LLMB_DEP_MIRROR_VERBOSE=1` set inside the container to print each rewrite. |
| `Blocked mirror for repositories` | a pom declared its own `http://` repo — see the gotcha above |
| `PUT`/`POST` → `405` | intended; the mirror is read-only, and the guard sits at server scope so no method can reach upstream |
| upstream `429` in the access log | you are on `/maven2-cdn`, or the cache is cold for that artifact. `/maven2` is the path that isn't rate limited. |
| a brand-new artifact 404s | the Google copy has not picked it up yet. Fetch once via `/maven2-cdn` — it lands in the same cache — or set `MIRROR_URL` to the `-cdn` path for that run. |

## What is verified, and how

`smoke-test.sh` (inside the real runner image, against the real toolchains): liveness; an artifact
whose sha1 matches what the repository publishes; repeat fetches served from cache; writes refused
and unknown paths 404; a **real Gradle build** resolving `mavenCentral()` over plain HTTP and
running a JUnit 5 test; a **real Maven build** resolving through the HTTP mirror with the built-in
blocker provably absent; and a cache-absorption count over both builds (measured 31 cached / 0
upstream on the second pass).

The harness side is covered by unit tests in `crates/benchmark-core/src/docker/client.rs`: the three
arguments are emitted when active, *nothing* is emitted when inactive, `~/.m2` is never mounted
read-only, `--add-host` appears only for a `host.docker.internal` URL, the healthz URL is derived
correctly, the env-var name still matches both client configs (the cross-language contract), and
preflight refuses a missing config, an unreachable mirror, and a scheme-less URL; the probe targets
loopback for a container-facing `host.docker.internal` URL and the configured host otherwise; an
explicit `probe_url` wins and a blank one falls back to the derived value.

One test is `#[ignore]`d because it needs a live mirror — it is the exact path that regressed:

```bash
bash dependency-proxy/run.sh up
cargo test -p benchmark-core --lib -- --ignored dependency_mirror_preflight
```
