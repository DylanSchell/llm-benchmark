# mock-httpbin — hermetic httpbin.org for SWE-bench requests runs

The five `psf/requests` Lite instances hardcode `https://httpbin.org` in their
tests. The real service rate-limits intermittently (HTTP 429), which injects
environmental noise into grading in *both* directions: upstream's own amd64
runs hit the same wall, and green-hand-shandong's arm64 port measured 5/5
passing in normal windows purely because the window was good. This directory
provides a deterministic substitute for cluster runs.

## What it is

A single-file, stdlib-only mock of the httpbin endpoints the requests suite
uses (echo routes, status/redirect families, basic/digest auth with real MD5
digest-response verification, cookies, gzip, chunked uploads, delay/bytes/
stream), vendored from
[green-hand-shandong/swe-bench-lite-arm64](https://github.com/green-hand-shandong/swe-bench-lite-arm64)
(`scripts/mock-httpbin/mock_httpbin.py`) with attribution preserved. It serves
HTTP **and** TLS on one port by peeking at the first byte (`0x16` = TLS
ClientHello).

## PKI and the trust model

The tests verify TLS against the URL hostname `httpbin.org`, so no public CA
(including the Let's Encrypt certs the cluster stack issues per deployment
hostname) can ever cover it. Instead:

- `gen-certs.sh` creates a tiny CA (`certs/mock-ca.pem`, committed) and a leaf
  for `httpbin.org` (`certs/httpbin.org.crt` + `certs/httpbin.org.key`).
- The ingress TLS secret (`k8s/secret.yaml`) carries the leaf + key inline,
  committed on purpose: fake hostname, fake service, nothing secret behind it,
  so the key has no value outside this mock. The pod itself runs plain HTTP
  and holds no cert at all. Do not reuse this pattern for real traffic.
- Exercise containers trust the CA via a **combined CA bundle** (system CAs +
  the mock CA) baked into the five requests task images with
  `ENV REQUESTS_CA_BUNDLE=<bundle>` (see `swe-bench-images/config/extra-fixes.json`).
  Real https (pip mirrors, …) keeps verifying against the system CAs in the
  same bundle, so the bake is inert when the mock is off.
- **CA rotation invalidates the bake**: regenerating the CA requires rebuilding
  and re-pushing the five images.

## Wiring in the cluster

The mock is exposed through the stack's existing ingress under the fake
hostname `httpbin.org`. An ingress serves whatever cert sits in its TLS
secret, so this works with a self-signed cert; only Let's Encrypt (and every
public CA) is ruled out, because `httpbin.org` is not our domain:

1. `k8s/mock-httpbin-{deployment,service,ingress,secret,imagerepository,
   imagepolicy}.yaml`, synced verbatim to `thecollective-gitops` at
   `apps/llm-benchmark/` (listed in its kustomization; Flux deploys them):
   the pod runs plain HTTP on 8080 behind a ClusterIP Service; the ingress
   adds one `httpbin.org` host rule with the self-signed TLS secret and
   proxies plain HTTP to it (one TLS hop, terminated at the ingress).
   cert-manager must NOT try to issue for this host: the ingress carries no
   cert-manager annotations, and httpbin.org belongs in the exclusion your
   issuer automation honors. Image: `registry.schell.io/mock-httpbin`
   (no auth needed), digest pinned by the shared image-update automation via
   the `$imagepolicy` marker.
2. The harness injects `--add-host httpbin.org:<ingress IP>` into every
   exercise container when the `httpbin_mock` config block is enabled, and
   probes the path at startup — a dead mock costs a startup message instead
   of an exercise, mirroring the dependency mirror's contract.
3. Exercise containers are created by the harness's `docker run` on the node,
   so cluster DNS (CoreDNS rewrites, pod DNS) does *not* reach them; the
   hosts-injection is the mechanism that works for both agent runs and eval.
   The ingress IP is reachable from those containers, which also sidesteps
   any bridge-to-ClusterIP routing question.

## Measurement caveat

Same language as the dependency mirror: **a mocked run is not the same
measurement as an unmocked one.** The mock has no rate limiter, no cold cache
misses and approximates edge-case behavior (delay caps, digest details). It is
off by default; the local validation record for the five instances is kept
against real httpbin. Enable it for deterministic agent runs, not for
fidelity-sensitive oracle grading.

## Local use

```bash
bash gen-certs.sh                                  # once
docker build -t mock-httpbin -f Dockerfile mock-httpbin/
docker run -d --name mock-httpbin -p 8080:8080 mock-httpbin   # plain, cluster shape
# direct-TLS variant (sniffing server) needs the leaf key mounted:
docker run -d --name mock-httpbin -p 443:443 \
  -v "$PWD/certs/httpbin.org.key:/opt/mock-httpbin/certs/key.pem:ro" \
  mock-httpbin python3 /opt/mock-httpbin/mock_httpbin.py 443
# exercise containers get trust baked in (REQUESTS_CA_BUNDLE) and discovery
# via --add-host httpbin.org:<addr>; nothing else to install.
# The requests suite talks PLAIN HTTP on :80 for most endpoints (and TLS on
# :443 for the rest), so the mock must be reachable on BOTH ports: locally
# run it twice (-p 80:80 and -p 443:443); in the cluster the ingress serves
# :80 and :443 for the host rule and proxies both to the pod.
# On Docker Desktop, host-gateway can resolve to an unroutable IPv6 alias --
# use the bridge gateway IPv4 (172.17.0.1) for local --add-host values.
# In the cluster the harness injects the ingress IP instead.
```