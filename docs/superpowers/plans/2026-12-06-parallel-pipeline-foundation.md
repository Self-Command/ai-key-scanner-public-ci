# 并行流水线 Phase 0/1 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在现有 Rust 面板中落地持久队列基础设施与“验证组”这一条完整独立流水线；为后续 scan/filter/discovery/report 阶段提供可复用的 fencing 队列协议与 DDL。

**Architecture:** 新增 `crates/akc-panel/src/pipeline/` 模块：通用 `Queue` 原语、`validation_group` 仓储、持久 validation worker、report revision/finalizer 雏形、manual request 队列、startup reconciler/bootstrap。所有状态写 PostgreSQL；现有 `validations.rs` 的进程内循环被移除或改为仅复用 `manual_validate` 执行函数。测试用真实 PostgreSQL（`AKC_TEST_DATABASE_URL`）验证并发、租约与恢复。

**Tech Stack:** Rust 2021、axum 0.8、sqlx 0.8/PostgreSQL 16、tokio、akc-classify、akc-verify、现有 panel stores。

**New dependency:** `uuid = { version = "1", features = ["v4","serde"] }` 加到 `crates/akc-panel/Cargo.toml`（claim token）；`Cargo.lock` 一并提交。

**Spec:** `docs/DESIGN-PARALLEL-PIPELINE.md` v0.6 + `docs/SPEC-PARALLEL-PIPELINE.md`

## Global Constraints

- 不引入 Kafka/Redis；PostgreSQL 唯一事实源。
- 所有队列写入必须与业务写入同事务；禁止内存队列承载未落库工作。
- 每个 claim 必须生成 `claim_token`、递增 `lease_epoch`；续约/成功/失败必须 rowcount 守卫。
- 假 Key/context/canary 永不入 validationgroup。
- 原始 Key 只以密文入库；日志/事件/死信/审计不得出现明文。
- 4C/8G：单进程连接 ≤8，总连接 ≤36；报告/队列批量 ≤50。
- 门禁：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- 不在子 agent 中 `git add/commit`；lead 统一提交。

## Review Focus

1. 同一 finding 被并发 filter/手动验证同时入组时，不得创建两个 active group。
2. worker 被杀/租约过期后，旧 claim 的 done/failure 不得覆盖新 claim。
3. 删除/停止 run 时，claimed validationgroup 的成员不得再写 record/report revision。
4. 报告在 discovery 未结束或 scan/filter 仍有 queued 时不得生成；零 finding/零 repo 必须有报告。
5. 解密失败/错误 key 不得把 finding 重分类为 fake；必须 fail-closed。

---

### Task 1: 基础设施迁移与 schema 契约

**Files:**
- Create: `crates/akc-panel/migrations/0003_pipeline_infra.sql`
- Modify: `crates/akc-panel/tests/schema.rs`
- Test: `crates/akc-panel/tests/schema.rs::pipeline_infra_tables_and_columns_exist`

**Interfaces:**
- Produces tables/columns from design §18: `pipelinejob`, `validationgroup`, `validationmember`, `manualrequest`, `eventoutbox` + `runevent.outbox_seq`, `run_report_latest`, `run_metrics`, `run_owner_counter`, `run_repo_state`, `worker_heartbeat`, `backfill_progress`, `sentinel`, `key_error`, `rate_limit`, `validation_budget`, `budget_reservation`, `provider_slot`, `clone_semaphore`, `slot_lease`; `scanrun`/`finding`/`validationrecord`/`user`/`auditlog` alters.

- [ ] **Step 1: Write failing schema test**

在 `schema.rs` 增加 PG-gated 测试：查询 `information_schema.tables` 必须包含上述表；查询 `pipelinejob` 的列包含 `claim_token/lease_epoch/delivery_attempts/error_class`；`validationmember` 主键为 `(group_id,finding_id)`；`scanrun` CHECK 接受 `deleted`。

- [ ] **Step 2: Run test to verify it fails**

Run: `$env:AKC_TEST_DATABASE_URL='postgres://...'; cargo test -p akc-panel --test schema pipeline_infra_tables_and_columns_exist`
Expected: FAIL（表不存在）。

- [ ] **Step 3: Implement migration**

按设计 §18 写 `0003_pipeline_infra.sql`，包括：
- 所有 CREATE TABLE/INDEX/UNIQUE；
- `ALTER TABLE scanrun`（不得重复 `deleted_at`；DROP/ADD `ck_scanrun_status` 含 deleted）；
- `finding.is_canary/path_hash`；
- `validationrecord.applied_generation` + dedupe + `uq_validationrecord_finding`；
- `user.role` + `UPDATE ... WHERE username='admin'`（启动 bootstrap 再补自定义管理员）；
- `auditlog.actor_user_id`；
- 队列 ready/lease/run/dead/reap 索引。

- [ ] **Step 4: Update schema assertions**

`schema.rs` 的迁移数/业务表断言改为“13 业务表 + 基础设施表显式列表”；不得再用固定 1 个迁移。

- [ ] **Step 5: Run schema + migration tests**

Run: `cargo test -p akc-panel --test schema -- --test-threads=1`
Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add crates/akc-panel/migrations/0003_pipeline_infra.sql crates/akc-panel/tests/schema.rs
git commit -m "feat(panel): pipeline infrastructure schema"
```

---

### Task 2: 通用队列原语

**Files:**
- Create: `crates/akc-panel/src/pipeline/mod.rs`
- Create: `crates/akc-panel/src/pipeline/queue.rs`
- Modify: `crates/akc-panel/src/lib.rs`（`pub mod pipeline;`）
- Test: `crates/akc-panel/src/pipeline/queue.rs`（`#[cfg(test)]`，PG-gated）

**Interfaces:**
- `pub enum QueueStage { Scan, Filter, Report }`
- `pub struct ClaimedJob { pub id: i64, pub claim_token: Uuid, pub lease_epoch: i64, pub payload: Value }`
- `pub async fn claim(pool:&PgPool, stage:QueueStage, worker:&str, batch:i64, lease:Duration) -> StoreResult<Vec<ClaimedJob>>`
- `pub async fn renew(pool:&PgPool, stage:QueueStage, id:i64, token:Uuid, epoch:i64, lease:Duration) -> StoreResult<bool>`
- `pub async fn finish_in_tx(tx:&mut Transaction<'_,Postgres>, stage:QueueStage, id:i64, token:Uuid, epoch:i64) -> StoreResult<bool>`（调用方在同一事务先写下游，再调用；返回 rowcount=1）
- `pub async fn defer_in_tx(tx:&mut Transaction<'_,Postgres>, stage, id, token, epoch, until:DateTime<Utc>) -> StoreResult<bool>`（delivery_attempts-1）
- `pub async fn fail(pool:&PgPool, stage, id, token, epoch, retryable:bool, error_class:&str, error:&str) -> StoreResult<()>`

- [ ] **Step 1: Write failing test for claim/fencing**

用两个连接：claim 一次（token A/epoch 1），模拟租约过期（SQL 把 lease_until 设为过去），第二连接 claim（token B/epoch 2）；断言 A 的 `finish` 返回 false、B 的 finish 返回 true；`failure_attempts` 不因过期增加。

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p akc-panel pipeline::queue::tests::stale_claim_cannot_finish`
Expected: FAIL（模块不存在）。

- [ ] **Step 3: Implement queue primitives**

按设计 §10 SQL 实现；`claim` 过滤 `delivery_attempts < max_deliveries`、cancel/deleted/run-active（scan/filter）与 `pipeline_mode`；`finish_in_tx` 先执行守卫 UPDATE，rowcount 必须 1，否则返回 `Ok(false)` 且调用方不得写下游。`fail` 区分 retryable/error_class，回 queued 或 dead；defer 使用独立 `defer_in_tx` 把 delivery_attempts-1。

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p akc-panel pipeline::queue::tests -- --test-threads=1`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/akc-panel/src/pipeline crates/akc-panel/src/lib.rs
git commit -m "feat(panel): fenced PostgreSQL queue primitives"
```

---

### Task 3: validationgroup/member 仓储

**Files:**
- Create: `crates/akc-panel/src/pipeline/validation.rs`
- Test: `crates/akc-panel/src/pipeline/validation.rs`（PG-gated）

**Interfaces:**
- `pub struct ValidationInput { run_id, finding_id, provider, fingerprint, route_options_hash, route_context_hash, confidence, reasons, is_canary }`
- `pub async fn enqueue_member(tx:&mut Transaction<'_,Postgres>, input:&ValidationInput, min_confidence:f64) -> StoreResult<Option<i64>>` 返回 group_id；不合格返回 None。
- `pub fn validation_eligible(status:&str, candidate_class:&str, key_verdict:&str, confidence:f64, min_confidence:f64, is_canary:bool, reasons:&[String]) -> bool`

- [ ] **Step 1: Write failing tests**

1. 同一 base_key 连续 enqueue 100 个 finding → 只有 1 个 active group，100 个 member，group.member_revision=100。
2. 两个连接并发 enqueue 同一 base_key → active group 唯一索引不报错，最终 1 组 2 成员。
3. 组 done 后新 finding → 新 generation 组。
4. `validation_eligible` 对 fake/context/canary/low-confidence 返回 false。

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p akc-panel pipeline::validation::tests -- --test-threads=1`
Expected: FAIL。

- [ ] **Step 3: Implement repository**

按设计 §5：`SELECT active FOR UPDATE`；无则 `nextval` + `INSERT ... ON CONFLICT (base_key) WHERE state active DO NOTHING`，冲突重查；插入 member `ON CONFLICT (group_id,finding_id) DO NOTHING`；`member_revision+1`。组 done/dead 时创建新 generation（调用方可在同一事务调用 `enqueue_member` 的 `attach_or_create` 分支）。`validation_eligible` 使用 `akc_classify::CandidateClass/KeyVerdict` 常量，不手写字符串。

- [ ] **Step 4: Run tests**

Run: `cargo test -p akc-panel pipeline::validation::tests -- --test-threads=1`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/akc-panel/src/pipeline/validation.rs
git commit -m "feat(panel): validation group generations and eligibility gate"
```

---

### Task 4: 持久 validation worker

**Files:**
- Create: `crates/akc-panel/src/pipeline/validation_worker.rs`
- Modify: `crates/akc-panel/src/app.rs`（spawn 新 worker；移除旧 `validations::validation_worker` 调用）
- Modify: `crates/akc-panel/src/validations.rs`（只保留 `manual_validate`/transport，删除旧循环）
- Test: `crates/akc-panel/src/pipeline/validation_worker.rs`（PG-gated + fake transport）

**Interfaces:**
- `pub async fn run(state: AppState)`：每 2s claim 最多 8 组，4 并发；heartbeat/lease 续约。
- 使用 `crate::validations::manual_validate` 执行 probe；`validation_write` 写 record。
- 成功事务：record UPSERT（applied_generation 守卫）、member/finding、group done、eventoutbox、每个未删除 run 的 report revision/dirty/upsert。

- [ ] **Step 1: Write failing tests**

1. group claimed 后 kill/租约过期 → 第二 worker 接管；旧 token 的 finish rowcount=0。
2. 100 member 同 group 只调用 fake transport 1 次；100 条 record 写入。
3. record 已有 generation=5，旧组 generation=4 的写入被拒；generation=6 接受。
4. delete run 后 member cancel：probe 前/commit 前均不写 record、不 bump report；多 run 组只取消被删 run。
5. 成功事务写 report revision/dirty。

- [ ] **Step 2: Run tests to verify fail**

Run: `cargo test -p akc-panel pipeline::validation_worker::tests -- --test-threads=1`
Expected: FAIL。

- [ ] **Step 3: Implement worker**

claim group → 加载 member → 删除/取消闸门 → evidence cache → `spawn_blocking(manual_validate)` → 事务 fan-out。续约任务每 lease/3；rowcount=0 立即丢弃结果。失败 retryable/不可重试映射 error_class；`cancel_requested_at`/run deleted 检查在 probe 前和成功事务内。组成员跨 run 时逐个 `scanrun FOR UPDATE` 检查。

- [ ] **Step 4: Run tests**

Run: `cargo test -p akc-panel pipeline::validation_worker::tests -- --test-threads=1`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/akc-panel/src/pipeline/validation_worker.rs crates/akc-panel/src/app.rs crates/akc-panel/src/validations.rs
git commit -m "feat(panel): durable fenced validation worker"
```

---

### Task 5: 报告任务/revision/finalizer 基础

**Files:**
- Create: `crates/akc-panel/src/pipeline/report.rs`
- Modify: `crates/akc-panel/src/pipeline/mod.rs`
- Test: `crates/akc-panel/src/pipeline/report.rs`（PG-gated）

**Interfaces:**
- `pub async fn ensure_job(tx, run_id) -> StoreResult<()>`
- `pub async fn bump_revision(tx, run_id) -> StoreResult<()>`（bump + dirty + claim-safe upsert）
- `pub async fn finalize(tx, run_id, discovery_state, scan_filter_pending) -> StoreResult<bool>`
- `pub async fn can_generate(pool, run_id) -> StoreResult<bool>`（discovery 非 queued/running、scan_filter_pending=0、finalized）

- [ ] **Step 1: Write failing tests**

1. run 创建 ensure_job 后有 report 行；零 finding run finalize 后 can_generate=true。
2. discovery queued/running 时 finalize=false；done/dead 且 scan_filter_pending=0 时 true（dead reason）。
3. finding/validation bump 后 done report 行回 queued、attempts=0；claimed 时只 bump dirty。
4. report worker 门禁在 scan/filter queued 时 false；defer 后 delivery_attempts 不增加。

- [ ] **Step 2: Run fail**

Run: `cargo test -p akc-panel pipeline::report::tests -- --test-threads=1`

- [ ] **Step 3: Implement report lifecycle**

按设计 §7；`can_generate` 明确用 `scan_filter_pending`（scan/filter only），terminal 用 `scan_pending`。`finalize` 由 aggregator 调用，不在 worker。

- [ ] **Step 4: Run pass + commit**

```bash
cargo test -p akc-panel pipeline::report::tests -- --test-threads=1
git add crates/akc-panel/src/pipeline/report.rs crates/akc-panel/src/pipeline/mod.rs
git commit -m "feat(panel): report revision and finalizer"
```

---

### Task 6: manual request 队列与 API

**Files:**
- Create: `crates/akc-panel/src/pipeline/manual.rs`
- Modify: `crates/akc-panel/src/findings.rs`（validate handler 改为入队并等待）
- Modify: `crates/akc-panel/src/bin/akc-panel.rs`（cleanup? 由 worker）
- Test: `crates/akc-panel/src/pipeline/manual.rs`（PG-gated）

**Interfaces:**
- `pub struct ManualOptions { mode, endpoint, headers, api_key }`
- `pub async fn enqueue(pool, finding_id, options:&ManualOptions, ttl:Duration) -> StoreResult<i64>`（返回 group_id；整包加密）
- `pub async fn wait_for_group(state:&AppState, group_id, timeout) -> ApiResult<ManualReport>`
- cleanup：每 60s `expires_at<now()` → request expired、group cancelled、擦除 options。

- [ ] **Step 1: Write failing tests**

1. enqueue 写 manualrequest/options_encrypted，group priority=0；finding 不合格返回 None/422。
2. TTL 过期后 worker 不 probe，request expired，options 空。
3. API 等待超时 504；worker 离线 503；成功后返回 0.3.0 `{finding, manual}` shape。
4. 组/ finding 已被 auto group 覆盖时 manual 创建更高 generation，最终 record 以 manual 为准。

- [ ] **Step 2: Run fail**

Run: `cargo test -p akc-panel pipeline::manual::tests -- --test-threads=1`

- [ ] **Step 3: Implement**

使用现有 `manual_validate`/`validation_write`；API handler 不再直接调用 `manual_validate`。manual options 整包 Fernet；不落明文。

- [ ] **Step 4: Run pass + commit**

```bash
cargo test -p akc-panel pipeline::manual::tests -- --test-threads=1
git add crates/akc-panel/src/pipeline/manual.rs crates/akc-panel/src/findings.rs
git commit -m "feat(panel): durable manual validation requests"
```

---

### Task 7: bootstrap/reconciler/role

**Files:**
- Create: `crates/akc-panel/src/pipeline/bootstrap.rs`
- Modify: `crates/akc-panel/src/app.rs`（serve 时 spawn reconciler/bootstrap）
- Modify: `crates/akc-panel/src/bin/akc-panel.rs`（create-admin role/admin）
- Test: `crates/akc-panel/src/pipeline/bootstrap.rs`

**Interfaces:**
- `pub async fn bootstrap(pool, config) -> StoreResult<()>`：slot/rate/budget/sentinel 幂等；缺失 admin 时按 `PANEL_ADMIN_USERNAME` 或唯一用户提升 admin。
- `pub async fn reconcile(pool) -> StoreResult<()>`：过期 claim → queued；CHECKING 无组清空；terminal group 的 queued member 迁移；未完成 run 交 aggregator。

- [ ] **Step 1: Write failing tests**

fresh DB bootstrap 两次幂等；自定义管理员名被提升 admin；过期 claim 回收；CHECKING 清理。

- [ ] **Step 2: Run fail / implement / run pass**

Run: `cargo test -p akc-panel pipeline::bootstrap::tests -- --test-threads=1`

- [ ] **Step 3: Commit**

```bash
git add crates/akc-panel/src/pipeline/bootstrap.rs crates/akc-panel/src/app.rs crates/akc-panel/src/bin/akc-panel.rs
git commit -m "feat(panel): bootstrap slots, sentinel, roles and reconciler"
```

---

### Task 8: Phase 0/1 端到端与门禁

**Files:**
- Test: `crates/akc-panel/tests/pipeline_validation_e2e.rs`
- Modify: `docs/VERIFICATION.md`

- [ ] **Step 1: Write E2E test**

真实 PG：建 run/finding → 入组 → 启动两个 worker 实例 → 一个被 kill/租约过期 → 另一个完成；断言 1 次 probe、100 条 record、report revision 增加；删除 run 后 claimed group 不写 record。

- [ ] **Step 2: Run E2E**

Run: `$env:AKC_TEST_DATABASE_URL='...'; cargo test -p akc-panel --test pipeline_validation_e2e -- --test-threads=1`

- [ ] **Step 3: Full gates**

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- [ ] **Step 4: Commit + record**

```bash
git add crates/akc-panel/tests/pipeline_validation_e2e.rs docs/VERIFICATION.md
git commit -m "test(panel): validation queue kill/lease/report e2e"
```

---

## 后续阶段

Phase 2/3/4（scan/filter/discovery）和 Phase 5（report/API/UI）另立计划，依赖本计划的 `QueueStage`/`ClaimedJob`/`validation_eligible`/report revision 接口；在本计划门禁通过前不得并行开工这些阶段。
