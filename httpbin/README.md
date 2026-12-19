# httpbin (self-hosted, pinned)

Deterministic stand-in for httpbin.org for the `psf/requests` benchmark
instances. Decision 2026-12-18: run the **real** httpbin
([postmanlabs/httpbin](https://github.com/postmanlabs/httpbin)) in the cluster
instead of the stdlib mock, because the mock's fidelity gaps (digest-auth
cookies, stream semantics, multipart edge cases, absolute-form targets) are a
whole class of drift-chasing, and the real software is the reference
implementation. The stdlib mock was deleted 2026-12-19 as superseded
(recoverable from git history); the PKI, ingress TLS pattern, trust bake and
harness wiring carried over unchanged and now live here: `certs/` +
`gen-certs.sh` (private CA + `httpbin.org` leaf) and
`k8s/httpbin-org-tls-secret.yaml` (the ingress TLS secret).

## Pin

- Repo commit: `d6828c353b94f8a8408b1963c6c568fb4709f3f7` (master as of
  2026-12-18). The upstream Dockerfile pins its base image by digest and its
  `requirements.txt` by hash (`--require-hashes`), so pinning the commit is a
  complete supply-chain pin; no extra lockfile of ours is needed.
- Upstream has no releases since v0.6.1 (2017); maintenance is in master
  commits, hence commit pinning rather than tag pinning.
- Base digest `python@sha256:e97b88e4…` carries `linux/arm64 v8`; the image is
  built natively arm64 for the cluster.

## Build

```bash
git clone https://github.com/postmanlabs/httpbin.git httpbin-src
cd httpbin-src && git checkout d6828c353b94f8a8408b1963c6c568fb4709f3f7
docker build --platform linux/arm64 -t registry.schell.io/httpbin:latest .
```

## General use: httpbin.schell.io

`k8s/httpbin-schell-io-ingress.yaml` adds the LAN hostname `httpbin.schell.io`
with a real Let's Encrypt cert (Cloudflare DNS-01 via the existing
cluster-issuer), so general clients -- browsers, curl, requests with default
trust -- can use the shared instance without any custom CA. It is a separate
ingress object on purpose: the cert-manager annotation is per-ingress, and
putting it on the ingress that carries `httpbin.org` would make ACME attempt
issuance for a domain we don't own, forever. The `httpbin.org` path (exercise
containers, self-signed leaf, hosts-injection) is untouched. DNS: add the A
record `httpbin.schell.io` -> ingress IP, LAN-scoped like
`llm-benchmark.schell.io`; the `_acme-challenge` record is created
automatically by the issuer.

## Cluster shape

`k8s/httpbin-{deployment,service,ingress,imagerepository,imagepolicy}.yaml`,
synced verbatim to `thecollective-gitops` at `apps/llm-benchmark/`: ClusterIP
pod on 8080, ingress terminates TLS for SNI `httpbin.org` with the self-signed
secret (`mock-httpbin-tls`, shared with the mock era -- the leaf is the same),
plain-HTTP backend. cert-manager must never try to issue for this host (no
annotations, by design). The mock-httpbin workload manifests were pruned from
the cluster and deleted from the repo 2026-12-19; the Secret and the CA stay.
The secret manifest lives in this repo as `k8s/httpbin-org-tls-secret.yaml`
(gitops still carries it under the old filename `mock-httpbin-secret.yaml`;
content and the Secret name `mock-httpbin-tls` are identical — the ingress
references that name, so it must never change).

## Trust model (unchanged from the mock era)

requests verifies the URL hostname `httpbin.org`, which no public CA can
cover, so TLS terminates with a private-CA leaf and clients trust it via the
combined bundle baked into the six `psf/requests` images
(`REQUESTS_CA_BUNDLE`, plus a certifi-bundle append where the env has
certifi, plus `SSL_CERT_FILE` for envs without it). Real https verification is
unchanged: the public CAs remain in every bundle. Regenerating the CA
(`gen-certs.sh`) invalidates the bake: it requires rebuilding and re-pushing
the six images.

## Measurement caveat

Self-hosted httpbin is the same software httpbin.org runs, without
httpbin.org's org infra (per-IP rate limiter, CDN). A run against it is
deterministic and not subject to 429 noise, but it is not byte-identical to
running against the live site: httpbin.org's infra behaviour (including its
rate limiting, which has historically produced spurious failures in both
grading directions) is absent by design. The stale-F2P finding for
`psf/requests-863`/`1963` was measured against **today's live httpbin.org**
and is unaffected by this choice: see
`swe-bench-images/docs/stale-f2p-requests.md`.

## Local use

```bash
docker run -d --name httpbin-tls -p 443:8080 \
  -v "$PWD/certs/httpbin.org.crt:/certs/cert.pem:ro" \
  -v "$PWD/certs/httpbin.org.key:/certs/key.pem:ro" \
  registry.schell.io/httpbin:latest \
  gunicorn --certfile /certs/cert.pem --keyfile /certs/key.pem \
  -b 0.0.0.0:8080 httpbin:app -k gevent
docker run -d --name httpbin-plain -p 80:8080 registry.schell.io/httpbin:latest
# exercise containers: --add-host httpbin.org:<addr>; trust is baked in.
```