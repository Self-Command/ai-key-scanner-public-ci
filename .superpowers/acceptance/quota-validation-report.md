# Manual Quota Validation Acceptance

- Date: 2026-12-07
- Branch: `feature/parallel-pipeline`
- Code commit: `5ab257e fix(panel): restore complete manual quota validation`
- Acceptance image: `gitee-key-scan-api:validation-quota`
- Acceptance API: `http://127.0.0.1:18000`
- Acceptance web: `http://127.0.0.1:13000`

## Fixed

- Restored the 0.3.0 request shape: `mode=all|auto|quota|models`, default `all`,
  case/whitespace normalization, and the `routes` array on single and bulk
  validation requests.
- Replaced single-route probing with the two-phase manual sweep: every quota
  source first, then every model endpoint when no quota authenticates.
- Preserved each `RouteSpec`/`QuotaSource` pair, so multi-source quotas are no
  longer repeatedly probed through the first route.
- A quota route can no longer convict a credential. HTTP 401/403 and provider
  business-auth failures become `UNKNOWN + QUOTA_ERROR`, never `INVALID`.
- Preserved `QUOTA_HAS`, `QUOTA_ZERO`, and `QUOTA_EXHAUSTED`; added
  `quota_display` to finding, validation-list, and manual responses.
- A model-list 200 is no longer authentication proof. Non-account-only
  providers must pass a real minimal request; account-only providers retain
  the documented exception.
- Model probing now uses up to 50 models and applies user header overrides.
- Custom endpoint handling preserves a supplied model-list URL and derives a
  chat URL instead of producing `/models/models`.
- Manual worker results, including `UNKNOWN`, `NO_ENDPOINT`, and
  `NO_QUOTA_ENDPOINT`, are persisted and consumed atomically instead of
  dead-lettering without a user-visible result.
- Automatic worker validation now uses the full `all` sweep.
- Public finding outcomes now match the Python baseline: `UNKNOWN`, `PENDING`,
  `RATE_LIMITED`, and `NO_*` are pending rather than falsely "unverifiable";
  `VALID_NO_QUOTA` is valid.
- SiliconFlow's quota source was removed. The provider retired
  `GET /v1/user/info` on 2026-08-14 and returns HTTP 410/code 20092; there is
  no API-key-reachable replacement. Quota mode now reports "无额度接口" and
  `all` continues to model validation.

## Deterministic Tests

Commands:

```text
cargo test --workspace -- --test-threads=1
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Results:

- Full workspace tests: PASS (serial, including PostgreSQL-backed panel tests).
- `akc-panel` unit tests: 159/159 PASS.
- `akc-panel` API-contract tests: 7/7 PASS.
- `akc-verify` unit tests: 46/46 PASS.
- Clippy with `-D warnings`: PASS.
- Format check: PASS.

New regression coverage includes:

- Quota 401 followed by a real model request must become VALID.
- Quota-only 401 must be `UNKNOWN`, never `INVALID`.
- Zero balance must remain `QUOTA_ZERO`.
- A model-list 200 followed by a rejected minimal request must be `INVALID`.
- Business-auth vs billing vs rate-limit message ordering.
- Original panel `mode=all` + `routes=[]` request deserialization.
- Terminal manual results are committed and the encrypted request is consumed.

## Real HTTP Evidence

Before the fix, the running acceptance API returned 422:

```json
{"request":{"mode":"all"},"status":422,"message":"mode must be quota or models: all"}
{"request":{"mode":"quota","routes":[]},"status":422,"message":"routes: unknown field `routes`"}
```

After rebuilding and recreating only the existing acceptance API container:

- Container state: `running healthy`
- Host mapping: `127.0.0.1:18000 -> 8000/tcp`
- SiliconFlow finding `49`, `mode=quota`:
  - HTTP 200
  - `status=NO_QUOTA_ENDPOINT`
  - `method=manual_quota`
  - `quota_status=NO_QUOTA_ENDPOINT`
  - `quota_display=无额度接口`
- SiliconFlow finding `49`, `mode=all`:
  - HTTP 200
  - `status=VALID`
  - `method=manual_models`
  - `http_status=200`
  - selected model was returned
  - finding outcome `valid`
- DeepSeek finding `51`, `mode=quota` with a rejected key:
  - HTTP 200
  - `status=UNKNOWN`
  - `method=manual_quota`
  - `http_status=401`
  - `quota_status=QUOTA_ERROR`
  - `quota_display=额度查询失败`
  - finding outcome `pending`, not `invalid`

No raw key was printed in the acceptance output.

## Database Backfill

Using the same `PANEL_SECRET_KEY` (verified by SHA-256 equality without printing
the secret), the acceptance database was backfilled from the existing panel DB:

- scanrun: 11 rows
- finding: 57 rows
- validationrecord: 27 rows

Then the latest validation record was projected onto its finding:

```text
UPDATE 25
```

Verification showed `validation_status`, `validation_method`, `quota_status`,
`quota_kind`, and `quota_raw` populated from the latest record. No raw key was
selected or printed.

## Remaining Validation Parity Work

The quota/manual path in this report is covered end to end. Full provider
validation parity is not claimed complete yet: model-list URL/auth fallback
ordering, every business-error envelope, account-only endpoint edge cases, and
single-finding fake-response parity still need their own implementation and
acceptance pass.
