# 并行流水线工程规范

- 对应设计：`docs/DESIGN-PARALLEL-PIPELINE.md` v0.6（两份独立复检 PASS，无 BLOCKER）
- 状态：Normative
- 日期：2026-12-06

## 1. 范围

本规范定义发现、扫描、过滤、验证、报告五阶段的持久队列、状态机、事务边界、接口、资源与验收。实现必须同时满足本规范与设计报告；冲突时以设计报告 v0.6 为准。

不包含：Kafka/Redis、跨机房 HA、网络探测 exactly-once、修改 0.3.0 CSV 22 列契约、并行拆分关键词引擎。

## 2. 不变量

1. PostgreSQL 是唯一事实源；进程内存队列一律禁止承载未落库工作。
2. finding 与 validationmember 同事务提交；validationrecord + member/finding + group done + report revision 同事务。
3. 每个队列 claim 必须产生 `claim_token` 并递增 `lease_epoch`；续约/成功/失败必须带 token/epoch/state/lease 守卫，rowcount=0 时丢弃本地结果。
4. `max_deliveries` 只回收过期 claim 或 queued 超限，绝不杀有效 lease 的最终尝试。
5. 假 Key/context-suspect/canary 永不入 validationgroup；验证闸门只有一个函数。
6. 终态（completed/partial/failed/stopped/deleted）写入后不可回退；验证与报告 revision 只更新读模型。
7. 任何 worker 可被 `kill -9`；重启后队列可恢复，不丢已提交数据。
8. 原始 Key 只以密文入库；日志、事件、死信、审计禁止明文。
9. 4C/8G 共享机器：进程/连接/内存/磁盘必须有上限，队列积压必须背压。

## 3. 状态机

### 3.1 队列

`queued → claimed → done | dead`；`queued → cancelled`；`claimed → cancelled`（cancel_requested_at 守卫后）。

- `done/dead/cancelled` 终态。
- `claimed` 超 lease 可被 reaper 回 `queued`（epoch+1，delivery+1；超 max_deliveries 则 dead）。
- 失败：retryable → queued（failure_attempts+1，退避+jitter）；不可重试 → dead（error_class）。
- 限额/预算 defer：回 queued，`delivery_attempts-1`，不耗 failure。
- 重放：attempts/failure=0，`replay_of`，审计；generation 不变。

### 3.2 运行

`queued → running → stopping → stopped`；`running → completed | partial | failed`；`deleted` 由 `deleted_at` 派生，终态不可回退。

终态矩阵见设计 §9；本规范要求：
- failed/partial 必须 `scan_pending=0`；
- completed 需要 discovery done、report done、无 dead；
- validation 不参与终态；
- discovery dead 可由 finalizer 以 `finalized_reason='discovery_dead'` finalize，进入 failed/partial，不得 completed；
- stop 不把 done discovery 降为 stopping；report drain 后 stopped。

## 4. 队列表

字段/索引/约束以设计 §3/§18 为准。实现必须包含：

- `pipelinejob`：stage scan/filter/report、dedupe_key、payload、priority、claim/lease、delivery/failure、error_class、pipeline_mode。
- `validationgroup`/`validationmember`：base_key/generation/probe_group、成员 `(group_id,finding_id)`、member cancel、applied_generation。
- `manualrequest`：整包加密 options、TTL、一次性、group 关联。
- `eventoutbox`、`runevent.outbox_seq` 唯一。
- `run_metrics`（finalized/finalized_reason）、`run_report_latest`、`run_repo_state`、`run_owner_counter`。
- `rate_limit`、`validation_budget`、`budget_reservation`、`provider_slot`、`clone_semaphore`、`slot_lease`。
- `worker_heartbeat`、`backfill_progress`、`sentinel`、`key_error`。
- `scanrun` 扩展；`finding.is_canary/path_hash`；`validationrecord.applied_generation`；`user.role`；`auditlog.actor_user_id`。

## 5. 阶段契约

### 5.1 discovery

- 每个 run 单协调器；专用连接 advisory lock + `discoverycoordinator` lease。
- batch 事务校验 claim、run 状态（queued/running/stopping）；terminal/deleted 不写 scanjob。
- gate 计数持久化；`target_success` 用 PG；SQLite 仅镜像。
- 写 scanjob + coordinator checkpoint 同事务。

### 5.2 scan

- claim scan job；clone/HEAD/history；成功写 filter jobs + scan job done 同事务。
- 成功事务检查 run deleted/stop/status；deleted 不写；stop 写 filter（drain）但不新增 scan。
- SIGTERM 杀进程组，释放租约。

### 5.3 filter

- claim filter job；解密 payload；`classify_candidate` + `apply_min_confidence`。
- 成功写 finding（provider/key_type/is_canary/path_hash）、eventoutbox、eligible 时 validationgroup/member、job done 同事务。
- 不满足 gate：写 finding/event；取消未 claimed 的 member；claimed 组标 member cancel。
- 入组唯一闸门：`validation_eligible()`（设计 §10）。

### 5.4 validation

- claim group（令牌/租约/epoch），加载 member，删除/取消闸门，evidence cache，probe，事务 fan-out。
- 成功写 validationrecord（applied_generation 守卫）、member/finding、group done、eventoutbox、每个未删除 run 的 report revision/dirty/upsert。
- 失败 retryable → queued；不可重试 → dead；member 保留 queued 供重放。
- 组 terminal 的 late member 在 done 事务创建新 generation；reconciler 兜底。

### 5.5 report

- run 创建时创建 report job；finalizer 在 discovery done/dead 且 scan_filter_pending=0 时 finalized=true。
- worker 门禁：discovery 非 queued/running、scan_filter_pending=0、finalized=true；否则 defer（delivery-1）。
- 生成 revision 目录六个 artifact；CAS summary + run_report_latest；stale 不覆盖。
- validation/manual 成功 bump revision 并 requeue report。

## 6. API

- 既有 44 操作字段不变。
- 新增 `/api/pipeline/queues|jobs|workers`，`POST /api/pipeline/jobs/{stage}/{id}/retry`；stage 含 validation；脱敏。
- 手动验证保持 0.3.0 同步形状：入队 priority=0，等待上限 timeout，504 返回 group id；worker 离线 503。
- 下载 latest/revision，六个 artifact；admin raw 导出 CSRF+审计。

## 7. 安全

- 信封 `v1:{key_id}:{fernet}`；sentinel 启动 fail-fast；解密失败 fail-closed，不空 key 重分类。
- 轮换覆盖 finding/pipelinejob payload/manualrequest/credential/appsetting/死信；双读。
- RBAC admin/operator/viewer；管理员迁移；审计 actor；死信无密文；原始导出审计。
- 日志/错误统一 redact。

## 8. 资源与运维

- 预算：进程内存合计 4.4G，连接 36，RSS 门禁 5.5G；scan 1 进程（head/fetch 1/2，Kingfisher 1）。
- worker 独立 stage；Compose mem/cpus/pids、共享 /data、healthcheck。
- 队列年龄 P95>120s 或 depth>1000 暂停 discovery；<500 恢复；磁盘 85% 停领。
- SIGTERM 30s；报告流式；retention 如设计。

## 9. 迁移

- Phase 0 DDL 见设计 §18；业务表 13 + 基础设施表分开断言。
- 唯一键变更兼容旧索引；backfill 分批、可 kill/resume、advisory lock。
- `pipeline_mode` run/job；旧 CLI 离线；回滚保留队列。

## 10. 验收

以设计 §16 为准，必须包含：

- fencing/lease 过期/stale 写拒绝；
- 每个提交边界 kill -9；
- 100 finding 同 key 1 次 probe + fan-out；
- 并发 filter 只建 1 active group；late member 生成新 generation；
- delete 在 group claimed/probe 前后 member cancel、无 record/report；
- report gate 零 job/discovery dead/stop drain/validation after report；
- slot/budget 并发、租约续约、日切；
- key rotation/sentinel/legacy token；
- 500 仓/50 万 finding 的 probes/key=1、queue age P95<120s、report lag<60s、RSS≤5.5G、连接≤60。

任何验收项失败不得标记完成；修复后重新跑完整门禁。
