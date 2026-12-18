# Stale official F2P: psf/requests 863 and 1963

Date: 2026-12-18. Decision (operator): validate these two **oracle-only** and
record them as such; the negative direction is not run for them.

## Why

The SWE-bench instance contract is: FAIL_TO_PASS tests fail on the base commit
and pass with the gold patch. For `psf/requests-863` and `psf/requests-1963`
that no longer holds **against today's httpbin.org**, in any environment:

- `psf/requests-863`: all 4 official F2P tests pass on the base commit when
  run against live httpbin.org (2026-12-18 probe, below).
- `psf/requests-1963`: 6 of 7 official F2P tests pass on base against live
  httpbin.org; the 7th (`test_requests_are_updated_each_time`) does not exist
  in this base commit's test suite.

The 2023-era base failures these instances were constructed with came from
httpbin behaviour that has since changed upstream. A faithful mock therefore
also passes them on base, and the negative direction can never be UNRESOLVED
via the official F2P — the discrimination simply does not exist anymore. This
is fixture drift upstream, not a defect in the arm64 images: tests.json and
gold.patch for all six psf/requests instances are byte-identical to the
official dataset (princeton-nlp/SWE-bench parquet, 2026-12-18), and the
editable-install fix below is independent of this issue.

The other three (`2148`, `2317`, `2674`) retain partial discrimination: 1-2
F2P tests still fail on base against today's httpbin, so they keep the full
oracle+negative validation.

## Evidence

Cross-check against the official dataset (tests.json and gold.patch identical
for all six) and per-instance base-commit probes against live httpbin:

```bash
# official lists: pip-install pyarrow, read princeton-nlp/SWE-bench parquet,
# compare FAIL_TO_PASS / PASS_TO_PASS / patch against work/contexts/<iid>/*.
# base-commit probe (inside the task image, no hosts injection):
docker run --rm sweb.eval.arm64.psf__requests-863:latest bash -c \
  'cd /testbed && /opt/miniconda3/envs/testbed/bin/python -m pytest \
   tests/test_requests.py -k "test_urlencoded_post_data or \
   test_nonurlencoded_postdata or test_prefetch_redirect_bug" -q'
# -> 3 passed, 72 deselected   (2026-12-18, live httpbin.org)
```

Per-instance base-vs-today result (official F2P only):

| instance | F2P size | pass on base vs today's httpbin | discrimination |
|---|---|---|---|
| psf__requests-863  | 4  | 4/4 | **stale** |
| psf__requests-1963 | 7  | 6/6 present (1 test absent from suite) | **stale** |
| psf__requests-2148 | 10 | 2 fail on base | alive (partial) |
| psf__requests-2317 | 7  | 1 fails on base | alive (partial) |
| psf__requests-2674 | 12 | 1 fails on base | alive (partial) |

## Record encoding

Oracle-only rows in `work/validation-verdicts.tsv` use:

```
<iid>  RESOLVED  STALE-F2P  OK-ORACLE-ONLY  <utc>
```

`STALE-F2P` in the negative column means "negative not run: official F2P no
longer fails on base in any current environment", not "negative passed".

## psf/requests-2674 (added 2026-12-18, same class)

The gold patch maps urllib3 `ClosedPoolError` to `ConnectionError` in
`adapters.send` -- nothing to do with its F2P list. The F2P test that failed
on base against live httpbin.org (`test_mixed_case_scheme_acceptable`) fails
there for a TLS-chain artifact: old requests' env-merge skips
`REQUESTS_CA_BUNDLE` on the session-with-assigned-proxies path, and
httpbin.org's served chain does not verify against the bundled CA on base --
while against the pinned self-hosted httpbin (leaf trusted through every
baked layer) the same test **passes on base**. All 12 official F2P tests pass
on base against the faithful pinned server, so negative discrimination is
deadermed -> recorded oracle-only per the same policy.

## Related fix landed with this campaign

`pip install .` (non-editable) left an unpatched site-packages copy shadowing
the `/testbed` checkout in the psf/requests images, so the gold patch never
reached the code under test; fixed to `pip install -e .` like the 294 healthy
contexts (config/extra-fixes.json, 2026-12-18). Oracle RESOLVED after the fix
is the first true oracle signal these six images have produced.