# 并行流水线后续阶段路线图（Program Roadmap）

- 对应设计：`docs/DESIGN-PARALLEL-PIPELINE.md` v0.6（复检 PASS）
- 规范：`docs/SPEC-PARALLEL-PIPELINE.md`
- 前置：`docs/superpowers/plans/2026-12-06-parallel-pipeline-foundation.md` 全部任务 PASS 后才开工
- 说明：本文件是阶段边界与依赖，不是逐步实施计划；每个阶段开工前另写 `docs/superpowers/plans/YYYY-MM-DD-<phase>.md`，仍走 TDD/子 agent 复检

## Phase 2：scan job 与扫描 worker

**依赖：** Phase 1 的 `QueueStage::Scan`、`ClaimedJob`、`claim/finish/fail`、run 状态/迁移。

**任务：**
1. `pipeline/scan.rs`：把 scan payload 写入 pipelinejob；面板 launcher 不再 spawn CLI，改为 enqueue。
2. `akc-worker --stage scan`：claim → 复用 `akc-scan`/`akc-history` → 写 filter jobs + scan done 同事务。
3. stop/delete 门禁：run 终态、deleted、stop；SIGTERM 子进程组。
4. 测试：两 worker 只扫一次；kill 后重领；run stop 不再新增 scan；filter job 不丢。
5. 部署：Compose scan service、资源上限、health。

**出口：** 面板 scan 队列可观测；scan 阶段完全由队列驱动；CLI pipeline 仅离线。

## Phase 3：filter job 与过滤 worker

**依赖：** Phase 2 的 filter payload 契约、`validation_eligible`、validationgroup 仓储。

**任务：**
1. `pipeline/filter.rs`：写完整 22 列 payload（provider/key_type/is_canary/path_hash/route hashes）。
2. `akc-worker --stage filter`：claim → classify/apply_min_confidence → finding + validationgroup/member + eventoutbox + done 同事务。
3. 去重键 fingerprint/path_hash；假 Key 入组拒绝；late member 处理。
4. 测试：100 同 key 只建 1 active 组；并发 filter 唯一；上下文不同不合并；kill 无半写。
5. 部署：filter service、批 16、资源。

**出口：** finding 只由 filter 写入；scan 不直接写 finding。

## Phase 4：discovery coordinator

**依赖：** Phase 1 `discoverycoordinator` 表、run_owner_counter/run_repo_state、rate_limit。

**任务：**
1. `pipeline/discovery.rs`：checkpoint/engine_state 持久化、gate 计数、batch 事务。
2. `akc-worker --stage discovery`：专用连接 advisory lock + 租约；stop/terminal 门禁。
3. 迁移 `target_success` 从 SQLite 到 PG 计数；SQLite 镜像。
4. 测试：kill 后从 checkpoint 继续；stop 后不新增 scan；owner cap/max_repos 并发正确；关键词引擎结果与 0.3.0 一致。
5. 部署：discovery service、QPS 限流。

**出口：** 关键词发现只由 coordinator 驱动；扫描队列持续有输入。

## Phase 5：report/aggregator/pipeline API/UI

**依赖：** Phase 1 report revision/finalizer；Phase 2-4 队列。

**任务：**
1. `pipeline/report_worker.rs`：claim/gate/repeatable read/六个 artifact/`run_report_latest` CAS/原子 latest。
2. `pipeline/aggregator.rs`：终态矩阵、discovery/finalizer、stop/delete、stale 清理。
3. `pipeline/dispatcher.rs`：eventoutbox → runevent/JSONL/SSE，outbox_seq 幂等。
4. `/api/pipeline/*` 与下载 latest/revision；OpenAPI fixtures。
5. 前端运行详情/队列/验证状态真实化；去掉假“验证中”。
6. 测试/运维：kill at commit boundary、报告并发 revision、500 仓/50 万 finding、恢复演练。

**出口：** 五阶段全队列、全链路可观测、无进程内队列；满足设计 §16 验收。

## 并行策略

- Phase 1 内部：Task 1 必须先；Task 2/3 可在迁移后并行；Task 4 依赖 2/3；Task 5/6/7 可与 4 并行；Task 8 最后。
- Phase 2-4：在 Phase 1 门禁通过后，scan/filter/discovery 可按接口并行，但 launch 只允许一个 stage 合并到 main 前跑契约测试。
- Phase 5：report/aggregator/API 可与 Phase 2-4 后期并行；UI 最后。
- 每个 stage 合入前跑 `cargo fmt/clippy/test` + 对应 E2E；lead 统一提交，子 agent 不 commit。
