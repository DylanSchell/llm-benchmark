#!/usr/bin/env bash
# Install the pinned sccache release into ~/.cargo/bin.
#
# Shared by both ci.yml jobs (lint, build) so the version pin and the checksums
# live in exactly one reviewable place. Pinned release with the checksum
# hardcoded (taken from the release's own .sha256 asset), arch-detected; the
# musl build is statically linked, so it runs on the job pod regardless of the
# image's libc. The hash lives in the file rather than being downloaded: it
# halves the release-asset fetches (which 404 intermittently), sidesteps the
# .sha256 naming conventions that differ between projects, and makes the pin
# reviewable in the diff. Bump the version and both hashes together.
#
# The release-asset CDN intermittently 404s for minutes at a time (a ~10 min
# window was observed during the trial); fall back to api.github.com when the
# direct fetch fails. The API is rate-limited per source IP, which may be a
# shared egress — a 403 there means wait out the window and re-run.
#
# Expects SCCACHE_DIR in the environment (both jobs set it at job level) and a
# populated ~/.cargo/bin (the toolchain step runs first).
set -euo pipefail

version="0.21.0"
case "$(uname -m)" in
  aarch64 | arm64)
    arch="aarch64-unknown-linux-musl"
    expected_sha="3665b29aa28a6bf40eb13cbc559a0597822d3cf6c868015de1dacd8372266918"
    ;;
  x86_64 | amd64)
    arch="x86_64-unknown-linux-musl"
    expected_sha="178e37c0b0d48f8f95f72b6ea9e1f2c1327be93822dc98de36d25c851dc65c80"
    ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
repo="mozilla/sccache"
tag="v${version}"
asset="sccache-v${version}-${arch}.tar.gz"
# Direct fetch first, loud api.github.com fallback (see header).
if ! curl --proto '=https' --tlsv1.2 -sSfL --retry 3 --retry-delay 5 -o "$asset" \
     "https://github.com/${repo}/releases/download/${tag}/${asset}"; then
  echo "direct download of ${asset} failed; falling back to the GitHub API" >&2
  code=$(curl --proto '=https' --tlsv1.2 -sS -o /tmp/release.json -w '%{http_code}' \
           -H 'Accept: application/vnd.github+json' \
           "https://api.github.com/repos/${repo}/releases/tags/${tag}")
  echo "GitHub API lookup: HTTP ${code}" >&2
  if [ "$code" != "200" ]; then head -c 300 /tmp/release.json >&2; echo >&2; exit 1; fi
  id=$(python3 -c 'import json,sys; n=sys.argv[1]; m=[a["id"] for a in json.load(sys.stdin)["assets"] if a["name"]==n]; print(m[0]) if m else sys.exit(1)' "$asset" < /tmp/release.json) \
    || { echo "asset ${asset} not found in the API response" >&2; exit 1; }
  curl --proto '=https' --tlsv1.2 -sSfL --retry 3 --retry-delay 5 \
       -H 'Accept: application/octet-stream' -o "$asset" \
       "https://api.github.com/repos/${repo}/releases/assets/${id}"
  rm -f /tmp/release.json
fi
echo "${expected_sha}  ${asset}" | sha256sum -c -
tar xzf "$asset"
install -m 0755 "sccache-v${version}-${arch}/sccache" "$HOME/.cargo/bin/sccache"
rm -rf "$asset" "sccache-v${version}-${arch}"
mkdir -p "$SCCACHE_DIR"
echo "SCCACHE_DIR=${SCCACHE_DIR}"
"$HOME/.cargo/bin/sccache" --version