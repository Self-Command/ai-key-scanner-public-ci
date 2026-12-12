# Verification log — M6 (Task 6.2/6.3)

Date: 2026-12-06 (Asia/Shanghai). Operator: `m6-diff` (test/performance subagent).
Scope: differential candidates/statistics vs 0.3.0, API operation contract, and
the head-scan performance record. Only tests and documentation were changed.

## Environment

| item | value |
|---|---|
| host | Windows 11 专业工作站版 |
| CPU / RAM | Intel Core i7-11800H (8C/16T) / 15.8 GiB |
| Rust | `rustc 1.100.1`, `cargo 1.100.1` |
| Python (baseline only) | 3.12.10 at `E:\Dev\Python\3.12\python.exe` |
| Git | 2.56.0.windows.4 |
| Rust baseline target | HEAD of `ai-key-scanner-rust` at verification time |
| Python baseline | frozen product commit `e2911a8` (0.3.0); sibling checkout was at `bab5024` (0.4.0) |
| fixtures | `fixtures/repos/.generated/` (pre-generated; 4 of the 5 are used by the differential) |

The sibling Python checkout at `C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner`
is **not** a 0.3.0 tree: its `pyproject.toml` says `0.4.0` and `HEAD` is `bab5024`
(the validation-layer baseline). Its candidate-policy v5 also emits reasons
(`provider_variant_mismatch`, `prowl_placeholder`) that 0.3.0 (`e2911a8`) did
not. The differential test therefore pins the product baseline:

- in-place if `pyproject.toml` reports `0.3.0`;
- otherwise `git archive e2911a8:src` extracted to a temporary directory with
  `tar` (no writes to the baseline checkout);
- otherwise the test prints `SKIP:` and returns.

This was verified in both directions: with a missing baseline root and with an
absent pinned commit the test prints `SKIP:` and reports `1 passed` without
inventing a comparison.

## Differential gate (Task 6.2)

Command:

```text
cargo test -p akc-cli --test differential -- --nocapture
```

Result: **1 passed / 0 failed**, 6.4–6.8 s (the exact completion command
`cargo test -p akc-cli differential` exits 0). The test logs:

```text
differential: 0.3.0 baseline pinned e2911a8 from git archive; interpreter `python`
differential[head-key-repo]: 0.3.0=1 rows, rust=1 rows (17 columns, sorted)
differential[fake-key-repo]: 0.3.0=4 rows, rust=4 rows (17 columns, sorted)
differential[clean-repo]: 0.3.0=0 rows, rust=0 rows (17 columns, sorted)
differential[history-key-repo]: 0.3.0=0 rows, rust=0 rows (17 columns, sorted)
differential: OK — 5 candidate rows across 4 repositories matched the 0.3.0
baseline on all 17 columns; 20 summary counters matched
```

What is compared:

- `candidates.csv`, all 22 frozen columns parsed; the 17 non-validation columns
  (`repo`, `repo_source`, `provider`, `key_type`, `status`, `reasons`,
  `raw_key`, `fingerprint`, `path`, `line`, `line_text`, `scope`, `blob_oid`,
  `confidence`, `match_reason`, `is_canary`, `discovery_query`) are compared
  row-by-row after sorting. The five validation columns are exempt by design
  (separate `bab5024` baseline).
- `report.json` `summary` (0.3.0) vs `summary.json` `counters` (Rust): 20
  counters including `blobs_scanned`, `raw_candidates`,
  `obvious_fake_dropped`, survivors, rates, `by_provider`, `by_scope` and
  `drop_reasons`.
- Only one transformation is allowed: 0.3.0 names a local `--repo` by its
  directory basename (`head-key-repo`), while the Rust manual-repo normalizer
  uses `local/<basename>`; the `repo` column is compared after stripping
  `local/`. Every other value is byte-for-byte. Raw keys and line text are
  masked in failure output.

Difference output on failure: repository, post-sort row index, column name,
expected and actual value (up to 100 lines, then an omission marker), plus
summary-counter differences.

Lint gate for the new test code:

```text
cargo clippy -p akc-cli --tests --no-deps -- -D warnings
```

exit 0 (2026-12-06).

## API operation contract (Task 6.1 cross-check)

`fixtures/api/openapi.json` freezes **44 operations / 38 paths**. The addition
`crates/akc-panel/tests/openapi_routes.rs` statically parses the literal
`.route("…")` chain in `crates/akc-panel/src/app.rs::build_router` and asserts
exact set equality; missing/extra operations are listed in the failure message.

Static check at 2026-12-06 14:17 (same parsing logic, run without compiling):

```text
openapi operations: 44; paths: 38
router operations:  44; paths: 38
missing from router: 0
extra in router: 0
```

Committed test (run at 2026-12-06 14:36, after the concurrent panel edits landed):

```text
cargo test -p akc-panel --test openapi_routes
```

Result: **1 passed / 0 failed**; 44 operations / 38 paths match exactly, no
missing and no extra operations.

## Performance (Task 6.3)

Full commands, sample shape and numbers are in [`docs/PERF.md`](PERF.md).
Headline:

- Four control repositories, Rust release, 3 runs each: P50 508.9–540.0 ms,
  P95 510.9–564.6 ms, RSS peak 25.3–26.1 MiB, candidate counts correct.
- Same repositories, pinned 0.3.0 Python: P50 507.0–656.7 ms, P95 511.8–691.3 ms,
  RSS peak 31.9–35.3 MiB.
- 2000-file / 95.4 MiB sample, Rust release, 3 runs: P50 **64 229.9 ms**,
  P95 **64 237.5 ms**, RSS peak 27.4 MiB, 0 candidates. This **misses the SPEC
  §12 budget** (P50 ≤2.5 s, P95 ≤6 s) by ≈25.7×; no tuning was applied because
  scanner business code is outside this task's allowed changes. 0.3.0 on the
  same large sample was not measured (its first run was still running after
  ~60 s and was stopped by the time box), so the "Rust ≥1.5× 0.3.0" claim is
  unproven for the large sample.

The committed harness `crates/akc-cli/tests/perf.rs` was run successfully on the
four control repositories (14.65 s, 1 passed):

```text
cargo test --release -p akc-cli --test perf -- --ignored --nocapture
```

Set `AKC_PERF_LARGE_REPO=<path>` to add the large scenario; the recorded large
sample numbers come from the equivalent PowerShell harness (same release binary,
same `scan` arguments, 25 ms `WorkingSet64` sampling) because the Python phase
of the in-test harness was too slow for the time box.

## Files added

- `crates/akc-cli/tests/differential.rs` — gated 0.3.0 differential.
- `crates/akc-cli/tests/common/mod.rs` — baseline pinning, CSV parser,
  measurement helpers.
- `crates/akc-cli/tests/perf.rs` — ignored performance harness.
- `crates/akc-panel/tests/openapi_routes.rs` — OpenAPI vs router contract.
- `docs/PERF.md`, `docs/VERIFICATION.md`.

No `git add`/`git commit` was performed. No scanner, panel or frontend
production code was modified by this task (the concurrent `akc-panel` changes
visible in `git status` belong to another workstream).

## Open items

1. Task 6.3 tuning: the 2000-file head scan is ≈64 s; investigate the per-file
   matching cost (≈30 ms/file) and the 72-pattern pass. The 100-file capped run
   took 3.95 s (`status=partial`, `coverage_blobs=100`), i.e. the cost scales
   with files scanned after the clone.
2. 0.3.0 large-sample timing and the 1000-repository queue / full-history rows
   in `fixtures/perf/baseline.md` remain unmeasured (待测).
3. 72-rule golden is a Task 6.2 deliverable owned by the rules workstream; this
   task covered the CLI differential, statistics and contract/performance
   checks only.

## 2026-12-06 live/container verification (executed)

- **PostgreSQL-gated panel tests**: against a real PostgreSQL 16 container
  (`AKC_TEST_DATABASE_URL=postgres://...@127.0.0.1:55432/akc`) all panel tests
  passed (77 lib + auth 13 + api_contract 7 + evidence 8 + import 5 + ingest 8 +
  runs 5 + schema 5 + sse 10). The shared-database `schema` fixture was made
  idempotent after a re-run exposed a leftover `gitee_token` row.
- **Real panel run**: `POST /api/runs` on
  `fixtures/repos/.generated/head-key-repo` completed with `raw=1`, `survivors=1`;
  the finding (`openai`, `config/settings.env:3`) was ingested, exposed masked by
  `/api/findings`, and the run detail reported coverage 4 blobs / 2437 bytes.
- **Real Gitee**: `/api/v5/repos/oschina/git-osc` with the configured token
  returned HTTP 200. The `so.gitee.com` widget search was answered with Gitee's
  captcha page (HTTP 405) from this IP, so live keyword discovery is blocked by
  anti-bot, not by the client (API fallback works).
- **Real Kingfisher**: v2.20.0 Windows binary downloaded and `--version`
  verified; the CLI `--scan-mode full-history --kingfisher-bin ...` invoked it
  successfully and parsed its JSON. The control repository's synthetic key does
  not match Kingfisher's rule corpus (0 findings); stub coverage exercises the
  mapping path.
- **Playwright**: 10 passed / 2 failed / 3 skipped / 4 did not run against the
  live panel+web. The two failures are the seeded finding-detail row click
  navigating to the repo link instead of opening the sheet; settings and
  keywords tests pass after the fixes below.
- **Compose**: `gitee-key-scan-api:0.1.0` (360 MB) and `gitee-key-scan-web:0.1.0`
  (305 MB) built; `docker compose up -d` brought up postgres + api + web, all
  healthy, and login through `http://127.0.0.1:3000` returned 200.
- **Bugs found and fixed by running**: `/api/auth/csrf` replaced the session and
  logged users out; panel validation transport used `reqwest::blocking` and
  panicked on shutdown (now `ureq`); schedule PUT omitted worker fields and
  failed `>= 1` validation (now 0.3.0 defaults); the imported frontend sent
  `credentials: "same-origin"`, so cookies were never sent (now `"include"`).

## 2026-12-06 validation queue E2E (Task 8)

Database: dedicated local PostgreSQL 16 database `akc_task8` on
`127.0.0.1:55433` (authentication omitted). The test is serialized by both its
in-process lock and `--test-threads=1`. Per-test run IDs, fingerprints and worker
labels carry UUID suffixes; group and finding IDs are database sequences. A
transactional `task8-*` fixture reset runs before each test in FK-safe order, so
the next run recovers after a panic; final cleanup also deletes the exact run
and group created by the test.

Command:

```powershell
$env:AKC_TEST_DATABASE_URL='postgres://...@127.0.0.1:55433/akc_task8'
cargo test -p akc-panel --test pipeline_validation_e2e -- --test-threads=1
```

Result: **2 passed / 0 failed on both serial runs** (1.26 s and 1.35 s).
Between and after the runs, a direct database check returned zero
`task8-*` runnable groups, runs, findings, report jobs and outbox rows.

Covered:

- 100 findings inserted with `enqueue_member` in the same transaction as each
  finding produced one active group, 100 members and `member_revision=100`.
- Worker A's short claim was expired with SQL; worker B received a different
  token, the next lease epoch, and `delivery_attempts=2`.
- Processing stale A after B reclaimed returned `GroupOutcome::Stale` with zero
  transport calls and zero record/member/report/outbox writes.
- Stale A never probed. Once B probed, network exactly-once was not asserted
  because that delivery property is outside the spec; the test instead asserts
  100 validation records at the group generation, one done group, 100 done
  members, a cleared lease,
  `report_revision=1`, `report_dirty=true`, and one queued report job whose
  payload is `{"revision": 1}`.
- A separately claimed group for a soft-deleted run returned
  `GroupOutcome::Cancelled`: zero probes, records, report revision change,
  report jobs and outbox rows; its member was marked cancelled.

The test's sensitivity was checked with a temporary mutation that made
`prepare_group_probe` ignore the claim token and lease epoch. The E2E failed at
the zero-probe assertion (`left: 1`, `right: 0`), proving it detects a stale
worker that escapes fencing. The production predicate was restored unchanged
before the green run.

Final gates:

- `cargo fmt --all -- --check`: exit 0.
- `cargo clippy --workspace --all-targets -- -D warnings`: exit 0. Cargo also
  printed the existing unused-workspace-dependency manifest warnings.
- `cargo test --workspace` with `AKC_TEST_DATABASE_URL` unset: exit 0, no
  failures. The `akc-panel` library ran 141/141 tests, including
  `findings::tests::outcomes_follow_the_0_3_0_priority`; PostgreSQL-gated suites
  and the new E2E skipped by design.
