# Task Detail Live Pipeline Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 将任务详情页升级为以逐仓库实时流水为主的运营视图，并补齐历史查询、清理状态、实时性和信息分层。

**Architecture:** 后端从既有 `runevent` 可重建逐仓库快照，提供分页只读 API；CLI 补齐清理/跳过元数据；前端以快照 + run SSE 增量维护表格，事件日志保留为诊断视图。既有扫描事务和 CSV/API 字段不变。

**Tech Stack:** Rust/Axum/sqlx、Next.js/TypeScript、Playwright、Node test runner。

**Spec:** `docs/superpowers/specs/2026-12-07-run-detail-live-pipeline-design.md`

## Global Constraints

- 不改变 22 列 CSV。
- 不删除或重命名既有 44 个 API 字段；新增字段必须可选、向后兼容。
- 原始 Key 只允许密文入库；页面、事件、导出只能出现掩码。
- 不泄露 `config.toml` Gitee token。
- 实现子 agent 不执行 `git add`、`git commit`、`git push`。
- 不启动 Compose 生产栈、不重建 Docker、不改生产数据库数据。
- Gitee only，不实现 GitLab。
- 清理状态来自真实扫描生命周期，不能用前端猜测代替。
- 500 仓库历史页必须可搜索、筛选和分页，不能一次渲染无限事件。

## Review Focus

- 同一仓库重复事件、乱序事件、缺失 `repo_scan_start`、失败后重试不能被折叠成错误状态。
- 运行中断/停止时，扫描中仓库必须显示为中断或失败，不能永久绿色扫描中。
- SSE 重连后不能重复行、漏掉仓库或把旧快照覆盖新事件。
- 清理事件必须区分成功、失败和残留；删除失败不能显示“已清理”。
- 页面隐藏后恢复、浏览器离线再上线、历史已结束任务都不能错误显示“实时”。
- 500 行过滤和每行耗时刷新不能造成整页卡顿或无限 DOM 增长。

---

### Task 1: Run Repository Snapshot API

**Files:**
- Modify: `crates/akc-panel/src/runs.rs`
- Modify: `crates/akc-panel/src/app.rs`
- Test: `crates/akc-panel/tests/api_contract.rs`
- Test: `crates/akc-panel/tests/run_ingest.rs`

**Interfaces:**
- Consumes: `RunStore::list_events(run_id, after_id, limit)`, `RunEventRecord`.
- Produces: `GET /api/runs/{run_id}/repositories` returning
  `{items, total, page, page_size, last_seq}`.
- Produces: `RunRepositoryItem` with `repo`, `repo_id`, `web_url`, `status`,
  `stage`, `source`, `discovery_query`, `created_at`, `stars`, `forks`,
  `branch`, `discovered_at`, `started_at`, `finished_at`, `duration_s`,
  `raw`, `fake`, `survivors`, `unique`, `error`, `skip_reason`,
  `cleanup_state`, `last_event_seq`.
- Produces: `ListRunRepositoriesQuery { state, query, page, page_size }`.
- Produces: `fold_repository_events(&[RunEventRecord]) -> Vec<RunRepositoryItem>`.

- [ ] **Step 1: Write failing API tests**

Add tests that ingest this sequence for two repositories:

```text
repo_discovered a/b -> repo_scan_start a/b -> repo_scan_done a/b
repo_discovered c/d -> repo_scan_start c/d -> repo_scan_done c/d(error="clone failed")
```

Assert:

```text
a/b status=done, branch=main, raw=2, fake=1, survivors=1
c/d status=failed, error=clone failed
total=2, last_seq>0
state=failed returns only c/d
query=a/b returns only a/b
page_size=1 returns one row and total=2
unknown run => 404 run not found
```

Add a fold unit test for duplicate/out-of-order events:

```text
done before start, duplicate discovered, missing start
=> one row, final done values retained, no duplicate
```

- [ ] **Step 2: Run tests and verify failure**

Run:

```powershell
cargo test -p akc-panel --test api_contract run_repositories -- --test-threads=1
cargo test -p akc-panel --test run_ingest run_repository_snapshot -- --test-threads=1
```

Expected: route/type not found or 404.

- [ ] **Step 3: Implement event folding**

In `runs.rs`, read all run events in pages of `MAX_EVENT_LIMIT` until exhausted.
Keep only `repo_discovered`, `repo_scan_start`, `repo_scan_done`,
`repo_cleanup_done`, `repo_cleanup_failed`.
Use `repo` as identity, apply events in ascending `seq`, and default unknown
state to `discovered`. `repo_scan_done` with non-empty `error` becomes
`failed`; otherwise `done`. `repo_cleanup_failed` sets `cleanup_state=failed`;
`repo_cleanup_done` sets `cleanup_state=done`.

- [ ] **Step 4: Implement query validation, filtering, pagination and route**

Accept `page>=1`, `page_size in 1..=500`, state in
`all/discovered/queued/scanning/done/failed/skipped`.
`query` is case-insensitive substring over repo, source and discovery query.
Sort active rows first (`scanning`, `queued`, `discovered`), then latest event
sequence descending. Register the route in `app.rs`.

- [ ] **Step 5: Run focused tests**

Run:

```powershell
cargo test -p akc-panel --test api_contract run_repositories -- --test-threads=1
cargo test -p akc-panel --test run_ingest run_repository_snapshot -- --test-threads=1
cargo check -p akc-panel
cargo clippy -p akc-panel --all-targets -- -D warnings
```

Expected: PASS.

- [ ] **Step 6: Report**

Write `.superpowers/sdd/2026-12-07-run-detail-live-pipeline/task-1-report.md`
with changed files, command outputs, and any remaining gap. Do not commit.

---

### Task 2: Complete Repository Lifecycle Event Fields

**Files:**
- Modify: `crates/akc-cli/src/pipeline.rs`
- Test: `crates/akc-cli/tests/pipeline.rs`

**Interfaces:**
- Consumes: existing discovery/scan/cleanup channels.
- Produces: optional fields consumed by Task 1:
  `repo_discovered.discovery_query`,
  `repo_scan_start.scan_scope`, `repo_scan_start.queued_at`,
  `repo_scan_done.files_scanned`, `repo_scan_done.bytes_scanned`,
  `repo_scan_done.skip_reason`, `repo_scan_done.cleanup_state`,
  `repo_scan_done.cleanup_ms`, `repo_scan_done.retry_count`.
- Produces: `repo_cleanup_done` and `repo_cleanup_failed` events.

- [ ] **Step 1: Add failing lifecycle-event test**

Use a simulated one-repository scan and assert:

```text
repo_discovered includes discovery_query when supplied
repo_scan_start includes scan_scope=head and queued_at
repo_scan_done includes cleanup_state=pending before cleanup completes
repo_cleanup_done includes repo, duration_ms, residual=false
```

Add a cleanup failure test asserting `repo_cleanup_failed` includes `error`
and `residual=true`.

- [ ] **Step 2: Run test and verify failure**

Run:

```powershell
cargo test -p akc-cli --test pipeline repository_lifecycle_events -- --test-threads=1
```

Expected: FAIL because fields/events are absent.

- [ ] **Step 3: Add optional fields without changing existing event names**

Populate only when the source value is available; use empty string/zero for
unknown numeric fields rather than omitting a known required UI field.
Keep existing payload keys unchanged.

- [ ] **Step 4: Emit cleanup outcome**

After the per-repository cache deletion completes, write
`repo_cleanup_done` on success or `repo_cleanup_failed` on error to the same
run event sink. Do not fail the scan solely because the cleanup event write
fails; record the cleanup failure in the remaining existing error path.

- [ ] **Step 5: Run focused tests and checks**

Run:

```powershell
cargo test -p akc-cli --test pipeline repository_lifecycle_events -- --test-threads=1
cargo test -p akc-cli --test pipeline -- --test-threads=1
cargo check -p akc-cli
cargo clippy -p akc-cli --all-targets -- -D warnings
```

Expected: PASS.

- [ ] **Step 6: Report**

Write `.superpowers/sdd/2026-12-07-run-detail-live-pipeline/task-2-report.md`.
Do not commit.

---

### Task 3: Live Repository Board and Detail Page Redesign

**Files:**
- Modify: `panel/frontend/lib/types.ts`
- Modify: `panel/frontend/lib/api.ts`
- Create: `panel/frontend/components/runs/live-repo-board.tsx`
- Create: `panel/frontend/components/runs/run-stage-rail.tsx`
- Modify: `panel/frontend/app/(panel)/runs/[id]/page.tsx`
- Test: `panel/frontend/tests/run-detail-live.test.mts`
- Test: `panel/frontend/tests/e2e/run-detail-live.spec.ts`

**Interfaces:**
- Consumes: `GET /api/runs/{run_id}/repositories` and run SSE events.
- Produces: `api.runRepositories(runId, params)`.
- Produces: `LiveRepoBoard` props:
  `{ runId: string; active: boolean; currentRepo?: string }`.
- Produces: `RunStageRail` props:
  `{ progress: RunProgress; active: boolean; lastEventAt?: string }`.

- [ ] **Step 1: Add failing frontend contract tests**

Test the repository API client sends:

```text
/api/runs/run-1/repositories?page=1&page_size=50&state=scanning&query=acme
```

Test the fold/update helper:

```text
repo_discovered -> row queued/discovered
repo_scan_start -> row scanning
repo_scan_done -> row done with raw/fake/survivors/duration
duplicate event with same last_event_seq -> no duplicate row
cleanup_failed -> cleanup_state=failed
```

- [ ] **Step 2: Run tests and verify failure**

Run:

```powershell
npm --prefix panel/frontend run typecheck
node --test panel/frontend/tests/run-detail-live.test.mts
```

Expected: FAIL because the API and component do not exist.

- [ ] **Step 3: Implement API client/types**

Add `RunRepository` and `RunRepositoriesResponse` types. Preserve existing
`Run` and `RunProgress` contracts. Add `api.runRepositories`.

- [ ] **Step 4: Implement the live table**

The board must:

- fetch the first page on mount and whenever filters change;
- subscribe to `/api/runs/{id}/events/stream` while active;
- merge repo events by `repo` and `last_event_seq`;
- show active rows first and highlight `currentRepo`;
- show state, stage, branch, source, created/stars/forks, duration,
  raw/fake/survivors, cleanup and error;
- provide search, state filter, refresh, pause-follow, and CSV export;
- keep a bounded client row set and never render raw key material.

- [ ] **Step 5: Redesign the detail page**

Make `实时流水` the default tab. Add stage rail and normalized summary cards.
Move raw summary JSON into a collapsed advanced section. Keep events,
parameters and downloads as secondary tabs. Ensure task actions and error
state remain visible while loading rows.

- [ ] **Step 6: Add Playwright test**

Mock `/api/runs`, `/api/runs/{id}/repositories`, and run SSE. Assert:

```text
default tab is 实时流水
a/b appears and changes discovered -> scanning -> done
duration text advances while scanning
cleanup state appears after cleanup event
filtering the table hides non-matching rows
stopped/failed run does not show live badge
```

- [ ] **Step 7: Run frontend gates**

Run:

```powershell
npm --prefix panel/frontend run typecheck
npm --prefix panel/frontend run build
node --test panel/frontend/tests/run-detail-live.test.mts
npx --prefix panel/frontend playwright test tests/e2e/run-detail-live.spec.ts
```

Expected: PASS.

- [ ] **Step 8: Report**

Write `.superpowers/sdd/2026-12-07-run-detail-live-pipeline/task-3-report.md`.
Do not commit.

---

### Task 4: Integration Verification and Documentation

**Files:**
- Modify: `.superpowers/acceptance/run-detail-audit-2026-12-07.md` only if audit evidence needs correction.
- Create: `.superpowers/acceptance/run-detail-live-acceptance.md`

- [ ] **Step 1: Run Rust workspace focused gates**

Run:

```powershell
cargo fmt --all -- --check
cargo test -p akc-panel --tests -- --test-threads=1
cargo test -p akc-cli --test pipeline -- --test-threads=1
cargo clippy -p akc-panel -p akc-cli --all-targets -- -D warnings
```

- [ ] **Step 2: Run real task-detail smoke test**

Start one short real Gitee keyword scan, open the detail page, and record:
first repo latency, SSE updates, stage changes, cleanup events, final counts,
and screenshot/evidence path. Do not use synthetic repositories.

- [ ] **Step 3: Write Chinese acceptance report**

Include commands, timestamps, run id, screenshots, failures and remaining
known limitations. Do not claim 500-repo acceptance unless actually run.

---

### Task 5: Secure Artifact Downloads

**Files:**
- Modify: `crates/akc-panel/src/runs.rs`
- Modify: `crates/akc-panel/src/ingest.rs` only if a reusable masking helper must be exposed
- Test: `crates/akc-panel/tests/api_contract.rs`
- Test: `crates/akc-panel/tests/run_ingest.rs`

**Reason:** The detail-page audit found that the panel launches the CLI with
`--raw` and serves `events.jsonl`/`candidates.csv`/`report.json` bytes directly.
Those files may contain cleartext Key material although the page labels downloads
as masked. This is P0.

**Required behavior:**
- Never serve a byte stream that contains a candidate raw Key.
- `events.jsonl` download must apply the same masking as `ingest::mask_event`,
  preserving JSONL structure.
- `candidates.csv` must preserve the fixed 22 columns/BOM/CRLF but replace the
  `raw_key` field and occurrences in `line_text` with masked values.
- `report.json`, `report.md` and `validation.json` must be generated or
  sanitized with the full raw-key set before transmission.
- Add tests using sentinel keys asserting the response body does not contain the
  sentinel for every allowed artifact.
- Keep the existing download URL shape unless a versioned masked route is
  required; old URLs must not remain leaking.

