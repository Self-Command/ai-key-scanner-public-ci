# 企业级并行流水线设计报告

- 版本：v0.6（第五轮收敛，待复审）
- 日期：2026-12-06
- 范围：发现、扫描、过滤、验证、写入/报表
- 前置：`docs/DESIGN.md` v1.4、`docs/SPEC.md`
- 审阅：v0.1–v0.5 均 FAIL；本版修复报告门禁、finalizer、report 重试、DDL、slot 锁、admin 迁移
- 当前代码：仅 `0002_validation_queue.sql` 雏形；本报告是目标设计

## 1. 目标与非目标

目标：PostgreSQL 唯一事实源；发现/扫描/过滤/验证/报告独立并行；事务性 outbox；fencing + 租约；停止/重启/删除不丢数据；假 Key 不进验证；4C/8G 可运行；面板不伪造状态。

非目标：Kafka/Redis、跨机房 HA、网络探测 exactly-once、改变 CSV 22 列契约、并行拆分自适应关键词引擎。

## 2. 决策摘要

- 统一队列 `pipelinejob`（scan/filter/report）+ 独立 `validationgroup`（probe 代际）。
- 发现单协调器 `discoverycoordinator`；关键词引擎保持单写者。
- 验证成员 `(group_id,finding_id)`；全局 `validation_generation`；一个 `base_key` 最多一个 active 组。
- 报告任务随 run 创建；`report_dirty/report_revision` 单飞；finalizer 置 `run_metrics.finalized`。
- 事件 outbox；`outbox_seq` 幂等。
- 停止 = 停新增 + drain；`discard` 直接取消 queued、标记 claimed。
- claim_token/lease_epoch/续约/rowcount 守卫；`max_deliveries` 只回收过期 claim。
- 手动请求整包加密；slot/budget 用行锁/守卫，不泄漏。
- 密钥信封/轮换；RBAC admin/operator/viewer。

## 3. 统一队列

```sql
CREATE TABLE pipelinejob (
  id bigserial PRIMARY KEY,
  run_id text NOT NULL,
  pipeline_mode text NOT NULL DEFAULT 'queue' CHECK (pipeline_mode IN ('legacy','queue')),
  stage text NOT NULL CHECK (stage IN ('scan','filter','report')),
  dedupe_key text NOT NULL,
  payload jsonb NOT NULL,
  priority int NOT NULL DEFAULT 100,
  state text NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued','claimed','done','dead','cancelled')),
  cancel_requested_at timestamptz,
  claim_token uuid,
  lease_epoch bigint NOT NULL DEFAULT 0,
  delivery_attempts int NOT NULL DEFAULT 0,
  failure_attempts int NOT NULL DEFAULT 0,
  max_deliveries int NOT NULL DEFAULT 5,
  max_failures int NOT NULL DEFAULT 3,
  available_at timestamptz NOT NULL DEFAULT now(),
  lease_until timestamptz,
  claimed_by text NOT NULL DEFAULT '',
  last_error text NOT NULL DEFAULT '',
  error_class text NOT NULL DEFAULT '',
  dead_at timestamptz,
  replay_of bigint,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (stage, dedupe_key)
);
CREATE INDEX ix_pipelinejob_ready ON pipelinejob(stage,pipeline_mode,state,available_at,priority,id);
CREATE INDEX ix_pipelinejob_lease ON pipelinejob(stage,lease_until) WHERE state='claimed';
CREATE INDEX ix_pipelinejob_run ON pipelinejob(run_id,stage,state,id);
CREATE INDEX ix_pipelinejob_dead ON pipelinejob(stage,state,updated_at) WHERE state='dead';
CREATE INDEX ix_pipelinejob_reap ON pipelinejob(stage,state,delivery_attempts,lease_until)
  WHERE state IN ('queued','claimed');
```

`dedupe_key`：scan `scan:{run}:{repo_key}:{scan_mode}:{scope}`；filter `filter:{run}:{repo_key}:{scope}:{blob_oid}:{path_hash}:{line}:{fingerprint}`；report `report:{run}`。

filter payload 含完整 22 列来源：`repo,repo_key,repo_id,repo_source,web_url,scan_scope,blob_oid,path,path_hash,line,fingerprint,provider,provider_hint,key_type,raw_key_encrypted,line_text_encrypted,match_reason,confidence,discovery_query,source_ref,source_ref_kind,source_url,is_canary,route_options_hash,route_context_hash`。payload 用 Rust enum 校验。

## 4. 发现协调器

```sql
CREATE TABLE discoverycoordinator (
  run_id text PRIMARY KEY,
  pipeline_mode text NOT NULL DEFAULT 'queue',
  state text NOT NULL CHECK (state IN ('queued','running','stopping','done','dead')),
  claim_token uuid,
  lease_epoch bigint NOT NULL DEFAULT 0,
  lease_until timestamptz,
  last_query text NOT NULL DEFAULT '',
  cursor int NOT NULL DEFAULT 0,
  engine_state jsonb NOT NULL DEFAULT '{}',
  last_error text NOT NULL DEFAULT '',
  updated_at timestamptz NOT NULL DEFAULT now()
);
```

- run 创建插入 queued；startup reconciler 领取 queued/过期租约。
- 专用连接 advisory lock；写 checkpoint/scanjob 前校验 claim。
- batch 事务：校验 claim → 若 scanrun 非 queued/running/stopping 或 deleted/stop，则 coordinator=stopping，不插 scanjob → 否则 engine/cursor → 插 scanjob + 更新 coordinator。
- gate 计数持久化 `run_owner_counter/run_repo_state`；target_success 用 PG 计数。
- 单协调器，不拆 query/page。

## 5. 验证组

```sql
CREATE SEQUENCE validation_generation_seq;

CREATE TABLE validationgroup (
  id bigserial PRIMARY KEY,
  base_key text NOT NULL,
  generation bigint NOT NULL,
  probe_group text NOT NULL UNIQUE,
  pipeline_mode text NOT NULL DEFAULT 'queue',
  provider text NOT NULL,
  fingerprint text NOT NULL,
  route_options_hash text NOT NULL,
  route_context_hash text NOT NULL,
  mode text NOT NULL CHECK (mode IN ('auto','manual')),
  manual_request_id bigint,
  priority int NOT NULL DEFAULT 100,
  member_revision bigint NOT NULL DEFAULT 0,
  state text NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued','claimed','done','dead','cancelled')),
  cancel_requested_at timestamptz,
  claim_token uuid,
  lease_epoch bigint NOT NULL DEFAULT 0,
  delivery_attempts int NOT NULL DEFAULT 0,
  failure_attempts int NOT NULL DEFAULT 0,
  max_deliveries int NOT NULL DEFAULT 5,
  max_failures int NOT NULL DEFAULT 3,
  available_at timestamptz NOT NULL DEFAULT now(),
  lease_until timestamptz,
  claimed_by text NOT NULL DEFAULT '',
  last_error text NOT NULL DEFAULT '',
  error_class text NOT NULL DEFAULT '',
  dead_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX uq_validationgroup_active_base
  ON validationgroup(base_key) WHERE state IN ('queued','claimed');
CREATE INDEX ix_validationgroup_ready
  ON validationgroup(pipeline_mode,state,available_at,priority,id);
CREATE INDEX ix_validationgroup_lease
  ON validationgroup(lease_until) WHERE state='claimed';

CREATE TABLE validationmember (
  group_id bigint NOT NULL REFERENCES validationgroup(id) ON DELETE CASCADE,
  finding_id bigint NOT NULL REFERENCES finding(id) ON DELETE CASCADE,
  run_id text NOT NULL,
  state text NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued','done','cancelled')),
  cancel_requested_at timestamptz,
  applied_generation bigint NOT NULL DEFAULT 0,
  PRIMARY KEY (group_id,finding_id)
);
CREATE INDEX ix_validationmember_finding ON validationmember(finding_id,state);
CREATE INDEX ix_validationmember_run ON validationmember(run_id,state);
```

- `base_key = sha256(provider|fingerprint|route_options_hash|route_context_hash|mode[|manual_request])`；`probe_group=base_key:generation`。
- 组创建：`SELECT ... WHERE base_key=$1 AND state IN ('queued','claimed') FOR UPDATE`；有则加 member；无则 `generation=nextval`，`INSERT ... ON CONFLICT (base_key) WHERE state active DO NOTHING`，冲突则重查加入。
- 小组不绑定 run；成员用 `run_id`；worker 加载成员时检查 `scanrun.deleted_at`，删除的 member 标 cancelled，全部 cancelled → group done。
- 组 claimed 时新 member：`member_revision+1`；worker 在 probe 前重读；probe 后若 revision 变化，在 group done **同一事务**创建下一代组并迁移 queued member。
- 组 done/dead 后新 member：新 generation 组。
- `validationrecord.applied_generation` 守卫；只有更高 generation 覆盖（全局序号，manual 新组更高）。
- **删除/取消的成员闸门**：worker 在 probe 前和成功事务内都 `SELECT scanrun.deleted_at/status FOR UPDATE` 并检查 `validationmember.cancel_requested_at`；已删除/取消的 member 标 cancelled、跳过 probe 和 record 写入，且不 bump 该 run 的 report revision。组成员可跨 run，逐个 run 检查（同一事务）。
- 组成功事务（含 manual）在写 validationrecord/finding/member 的同一事务内，对每个**未删除**的受影响 `run_id` bump `report_revision`、`report_dirty=true`，并做 claim-safe report job upsert；否则 completed 之后的验证结果不会进入新报告 generation。组成员可跨 run，逐个 run 更新（同一事务）。
- 失败/超限/dead 语义同队列；组重试不新建 generation。
- 预算 `validation_budget(day,provider,used,limit)`；claim 前原子预占；reservation 带 owner/lease，成功 consume/失败 refund。

## 6. 手动验证

```sql
CREATE TABLE manualrequest (
  id bigserial PRIMARY KEY,
  group_id bigint NOT NULL REFERENCES validationgroup(id) ON DELETE CASCADE,
  options_encrypted text NOT NULL,
  options_fingerprint text NOT NULL,
  state text NOT NULL DEFAULT 'pending'
    CHECK (state IN ('pending','consumed','done','expired')),
  expires_at timestamptz NOT NULL,
  consumed_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_manualrequest_expiry ON manualrequest(state,expires_at);
CREATE INDEX ix_manualrequest_group ON manualrequest(group_id);
```

- manual group `priority=0`，高 generation；`options_encrypted` 整包（endpoint/header/key）。
- API 等待 group done，上限 manual timeout；超时 504 返回 group id；worker 离线 503。
- 过期 → group cancelled/request expired；done/dead 擦除 options；cleanup 60s。
- 响应组装 0.3.0 `{finding, manual}`；custom endpoint/header/key fixture。
- bulk 100 条逐 request/组；逐条结果。

## 7. 报告生命周期

`scanrun` 增 `report_revision/report_dirty/report_finalized`（`report_finalized` 或 `run_metrics.finalized`）。

- run 创建：`INSERT pipelinejob(stage='report',dedupe_key='report:'||run_id,state='queued',payload='{"revision":0}')`。
- **阶段写读模型**：
  - discovery：`run_metrics.keyword_engine`；
  - scan：`run_metrics.counters/coverage`、`run_repo_state`；
  - filter：finding 计数 counters；
  - validation/manual：validationrecord + 各 member run 的 validation 列 + counters/validation_pending；
  - 每个阶段 `UPDATE run_metrics SET counters = run_metrics.counters || $delta`（或 keyword/coverage/validation 字段各自 merge），同一事务 bump `report_revision/report_dirty` 并 upsert report job。
- **finalizer（aggregator）**：输入 `discoverycoordinator.state` + `scan_filter_pending`。
  - `discovery state in ('queued','running')` 视为 pending，不 finalize；
  - `done` 或 `dead` 且 `scan_filter_pending=0` → 事务内 `run_metrics.finalized=true, finalized_reason=$reason`、bump revision、upsert report job；`dead` 只允许 failed/partial，绝不 completed；
  - stop 且 discovery 已 done（或 stopping 且队列已空）→ `finalized_reason='stop'` 也允许 finalize，报告可生成；
  - run 创建/发现结束若从未产生 scan/filter job，同样等 discovery done/dead 后 finalize；
  - discovery 后续写 scan/filter job 时同一事务 `finalized=false` 并 bump revision，重新打开 finalizer 门。
- **report worker 门禁**：
  - `scan_filter_pending` 只统计 scan/filter，不含 report；`scan_pending`（scan/filter/report）只供终态矩阵；
  - 若 `discovery state in ('queued','running')`、`scan_filter_pending>0` 或 `finalized=false`：释放租约，`available_at=now()+5s`，`delivery_attempts=greatest(delivery_attempts-1,0)`，回 queued；不耗 failure；
  - stop/delete 的 drain 策略允许 report 继续；`discard` 在 stop 事务里直接取消 report。
- 生成 `runs/{id}/reports/{revision}/...` 六个 artifact；`run_metrics` 快照；`run_report_latest` CAS（generation）。
- 完成事务：`UPDATE scanrun SET summary_json=$summary, report_dirty=false WHERE report_revision=$rev`；`INSERT run_report_latest ... ON CONFLICT DO UPDATE WHERE generation < EXCLUDED.generation`；原子 latest；job done；若 revision 更新则重置 attempts 再 queued。
- 旧 generation 不覆盖 latest/summary；CAS 失败丢弃；旧文件 GC 保留 3 个。
- 下载 latest/revision；六个 artifact；缺 latest 回退旧根目录。

## 8. 停止/取消/删除

- `POST /api/runs/{id}/stop` 锁 scanrun：终态 409；stop_requested_at/stopping；scan queued → cancelled；discovery 仅 queued/running → stopping，已 done 保持 done；filter/validation/report queued drain；claimed 完成；finalizer 以 `finalized_reason='stop'` finalize；aggregator 在 scan_pending=0 置 stopped（validation 不计）。
- claim 查询排除 deleted run、cancel_requested_at 非空、pipeline_mode 不匹配。
- `cancel_mode=discard`（admin，事务）：
  - pipelinejob/validationgroup queued → cancelled + cancel_requested_at；
  - claimed → cancel_requested_at；worker 守卫/续约检查后丢弃并 cancelled；
  - validationmember queued → cancelled；
  - 审计；raw finding 保留。
- delete：默认 stop+drain；admin discard；`deleted_at` 派生 deleted（CHECK 兼容旧 status='deleted'）；delete 事务要求 scan_pending=0；同时 `UPDATE validationmember SET state='cancelled', cancel_requested_at=now() WHERE run_id=$id AND state='queued'`，并对 claimed group 的成员标 cancel_requested_at；worker 在 probe 前/成功事务内复查 run deleted，丢弃结果且不 bump report。claimed 等 grace 后强制取消并审计。

## 9. 运行终态矩阵

终态写入后不可回退；后续验证/report revision 只更新读模型/报告。aggregator 只处理非终态。

输入：`discovery_state`（queued/running/stopping/done/dead）、`scan_dead_nr`（scan/filter/report 非重试 dead）、`scan_dead_retry`、`report_unrecoverable`、`usable`（CANDIDATE 且非 fake）、`report_done`、`coverage_partial/shortfall`、`stop_requested_at`、`deleted_at`、`scan_pending`（scan/filter/report queued/claimed，cancelled 不计；不含 validation）。

| 顺序 | 条件 | 终态 |
|---|---|---|
| 1 | `deleted_at IS NOT NULL` 且 `scan_pending=0` | deleted |
| 2 | stop 且 `scan_pending=0` | stopped |
| 3 | `scan_pending=0` 且 `discovery_state='dead'` 且 `!usable` | failed |
| 4 | `scan_pending=0` 且 (`!usable` 且 (`scan_dead_nr>0` 或 `report_unrecoverable`)) | failed |
| 5 | `scan_pending=0` 且 (`coverage_partial/shortfall` 或 `scan_dead_nr>0` 或 `scan_dead_retry>0` 或 `report_unrecoverable` 或 `discovery_state='dead'`) | partial |
| 6 | `discovery_state='done'` 且 report_done 且 `scan_pending=0` 且无 dead | completed |
| 7 | 其他 | queued/running/stopping |

- 零 finding + coverage partial → partial。
- completed 允许 validation pending。
- 终态 sticky；`UPDATE ... WHERE status IN ('queued','running','stopping')`。
- failed/partial 也必须 `scan_pending=0`；`report_unrecoverable` 时 report job 已 dead（不计 pending），可直接终态；否则等 report drain。
- 终态事务同时把剩余 queued scan/filter 取消，防止终态后继续产出；report dead 保留失败 artifact/错误。
- discovery 只能写 scanjob 当 `scanrun.status in ('queued','running','stopping')`；终态后拒绝。

## 10. 队列协议

### 10.1 claim

```sql
WITH picked AS (
  SELECT id FROM pipelinejob
  WHERE stage=$stage AND pipeline_mode=$mode
    AND cancel_requested_at IS NULL
    AND NOT EXISTS (SELECT 1 FROM scanrun r WHERE r.id=pipelinejob.run_id AND r.deleted_at IS NOT NULL)
    AND (stage NOT IN ('scan','filter') OR EXISTS (
         SELECT 1 FROM scanrun r2 WHERE r2.id=pipelinejob.run_id
           AND r2.status IN ('queued','running','stopping')))
    AND ((state='queued' AND available_at<=now())
      OR (state='claimed' AND lease_until<now()))
    AND delivery_attempts < max_deliveries
  ORDER BY priority, id
  LIMIT $batch
  FOR UPDATE SKIP LOCKED
)
UPDATE pipelinejob j SET
  state='claimed', claimed_by=$worker, claim_token=$token,
  lease_epoch=lease_epoch+1, lease_until=now()+$lease,
  delivery_attempts=delivery_attempts+1, updated_at=now()
FROM picked WHERE j.id=picked.id
RETURNING ...;
```

- reaper 只处理 `claimed AND lease_until<now() AND delivery_attempts>=max_deliveries` 或 queued 超限；不杀有效 lease。
- 续约每 lease/3；rowcount=0 停止本地工作。
- 成功先守卫 rowcount=1，同事务写所有下游；失败回滚。
- 失败 retryable → queued + failure+1；不可重试/超限 → dead + error_class/dead_at；租约过期不算 failure。
- 限额/预算 defer 回 queued 时 `delivery_attempts-1`，不耗 failure。
- 重放 attempts/failure 归零 + replay_of + 审计；generation 不变。

### 10.2 validationgroup 协议

与 10.1 同套；单独 SQL 使用 `validationgroup`，claim 不按 run 过滤；worker 加载 member 后检查 `scanrun.deleted_at`，删除成员 cancelled。续约/守卫/失败/取消同上；priority=0 manual。terminal group 的 queued member 在 done 事务迁移新 generation，reconciler 兜底。

### 10.3 startup reconciler

过期 claimed → queued；CHECKING 无有效组清空；terminal group queued member 迁移；discovery queued/过期领取；未完成 run 交 aggregator；heartbeat 告警；批处理 + advisory lock。

## 11. 事件 outbox

```sql
CREATE TABLE eventoutbox (
  seq bigserial PRIMARY KEY,
  run_id text NOT NULL,
  event text NOT NULL,
  payload jsonb NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  published_at timestamptz
);
CREATE INDEX ix_eventoutbox_pending ON eventoutbox(seq) WHERE published_at IS NULL;
ALTER TABLE runevent ADD COLUMN outbox_seq bigint;
CREATE UNIQUE INDEX uq_runevent_outbox ON runevent(run_id,outbox_seq);
```

- 业务事务插 outbox；dispatcher 单写者，事务内 `INSERT runevent ... ON CONFLICT DO NOTHING` + `published_at`；`run_seq` 由 scanrun.next_event_seq 分配；JSONL 从 runevent 重建；SSE after_id。
- payload 不含 key；outbox 保留 30 天。

## 12. 限流/预算/并发

```sql
CREATE TABLE rate_limit (
  scope text PRIMARY KEY,
  tokens double precision NOT NULL,
  refill_per_sec double precision NOT NULL,
  burst double precision NOT NULL,
  next_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE validation_budget (
  day date NOT NULL, provider text NOT NULL, used int NOT NULL DEFAULT 0,
  limit int NOT NULL, PRIMARY KEY(day,provider)
);
CREATE TABLE budget_reservation (
  id uuid PRIMARY KEY, day date NOT NULL, provider text NOT NULL,
  group_id bigint NOT NULL, owner_worker_id text NOT NULL,
  state text NOT NULL CHECK (state IN ('reserved','consumed','refunded')),
  expires_at timestamptz NOT NULL, lease_until timestamptz NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_budget_reservation_expiry ON budget_reservation(state,expires_at);
CREATE INDEX ix_budget_reservation_owner ON budget_reservation(owner_worker_id,lease_until);

CREATE TABLE provider_slot (provider text PRIMARY KEY, max_inflight int NOT NULL, updated_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE clone_semaphore (id int PRIMARY KEY DEFAULT 1 CHECK (id=1), max_inflight int NOT NULL, updated_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE slot_lease (
  id uuid PRIMARY KEY, resource text NOT NULL, owner_worker_id text NOT NULL,
  lease_until timestamptz NOT NULL, created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_slot_lease_resource ON slot_lease(resource,lease_until);
```

- token 原子扣减/next_at；覆盖 discovery、scan API/tree/blob、validation、manual/bulk。
- slot 获取事务：`SELECT ... FOR UPDATE` 配置行 → 删除过期 lease → count → insert；并发串行；kill 后租约过期回收。
- slot 续租：worker heartbeat 每 lease/3 执行 `UPDATE slot_lease SET lease_until=now()+lease WHERE id=$id AND owner_worker_id=$worker`；rowcount=0 停止操作；初始 lease 大于最大 clone/probe 时间。
- 预算：`INSERT INTO validation_budget(day,provider,used,limit) VALUES($today,$provider,0,$limit) ON CONFLICT DO NOTHING` 在每次 reservation 事务内先执行（日切自动建行）；再 `UPDATE validation_budget SET used=used+1 WHERE day=$1 AND provider=$2 AND used<limit RETURNING`；reservation owner/lease 续租，过期 refund；成功 consume。`day` 用 UTC 或配置时区，固定一个定义。
- provider/clone 用 slot_lease；scan 本地也限；429/403 Retry-After 写 next_at；defer 不耗 delivery。
- 资源（4C/8G）：API/Web 0.4G 总/6 连接；discovery .3/4；scan 1.5/4（head/fetch 1/2，Kingfisher 1）；filter .3/4；validation 2×.3/8；report .3/4；aggregator .2/2；dispatcher .1/2；cleanup .1/2；PG .6/max 60。合计 4.4G/36；5.5G 门禁余 1.1G；8G 余 2.5G 给 OS/page cache。
- worker 二进制/Compose service；mem/cpus/pids；/data；panel-data 配额/GC；队列年龄 P95>120s 或 depth>1000 暂停 discovery，<500 恢复；85% 磁盘停领；SIGTERM 30s；report 流式。

## 13. 密钥/安全/RBAC

- 信封 `v1:{key_id}:{fernet}`；key ring；sentinel 启动 fail-fast。
- 加密范围：finding raw/line、pipelinejob filter 字段、manualrequest options、credential/appsetting、死信；eventoutbox 禁 key。
- 裸 Fernet 旧 token 视为 legacy，双读包装；轮换批处理+双读；测试 in-flight/dead/expired manual。
- `key_error`；解密失败 fail-closed；reclassify dry-run 失败即中止。
- RBAC：user.role admin/operator/viewer；auditlog.actor_user_id；系统 actor `system:worker`；端点矩阵：admin（pipeline retry/dead/raw/reveal/delete/key rotate/user）、operator（start/stop/manual/bulk/settings 非 token）、viewer（read/masked download）。
- raw 默认密文入库；--raw artifacts 0600/加密卷；下载默认脱敏；admin raw CSRF+审计；日志/死信 redact；审计 365 天，死信 90 天，done 30 天。

## 14. 迁移/兼容

Phase 0 DDL 见附录 A；Phase 1 validationgroup；Phase 2 scanjob；Phase 3 filterjob；Phase 4 discovery；Phase 5 report/aggregator/API/UI。`pipeline_mode` 记 run/job，禁止跨模式；旧 CLI 离线保留；迁移只增表/列（唯一键变更兼容旧索引）。

## 15. Pipeline API / artifacts

- `GET /api/pipeline/queues`：pipelinejob 三 stage + validationgroup，state/oldest/dead/P95。
- `GET /api/pipeline/jobs?stage=&state=dead`：脱敏投影；stage=validation。
- `POST /api/pipeline/jobs/{stage}/{id}/retry`：admin 审计，attempts 归零。
- `GET /api/pipeline/workers`：heartbeat/lease。
- 新契约组，更新 openapi/endpoints fixtures；已有 44 操作不变。
- 下载 latest/revision；六个 artifact；缺 latest 回退旧根目录；generation 目录 + latest.json hash。

## 16. 验收

1. fencing：两 worker；过期 claim 续约/成功/失败 rowcount=0；无重复 probe。
2. kill at each commit boundary：finding+member、validationrecord+member/finding、report+summary+latest、outbox；重启无半写。
3. 组：100 finding 同 key 只 probe 1；并发 filter 只建 1 active；迟到 member 同事务新 generation；kill 后无 stranded。
4. 手动：整包加密/TTL/一次性；离线 503；超时 504；过期不探测；擦除；headers/endpoint key 不泄漏。
5. 停止：stop 后无新 scan；filter/validation/report drain；stopped；discard 审计；delete 后 claim 拒绝；delete 在 group 已 claimed、probe 前/commit 前时 member cancelled、无 record/report bump；多 run 组只取消被删 run 成员。
6. 假 Key/context/canary 不入组；manual 422；claim 后复查。
7. 报告：gate scan_filter_pending/finalized/discovery；run 创建时 discovery 仍 queued 不 finalize；discovery gap/dead 不 completed；零 finding run 有报告；post-done revision 重新入队；验证在 report done 后完成也生成新 generation 并更新 validation 列；>5 readiness 不 dead；stale latest 不覆盖；kill 一致。
8. 事件：outbox 重投不重复 runevent；JSONL 重建；dispatcher 单写。
9. 限额：多进程 QPS；429 退避；slot 并发 acquire 不超 max；long clone/probe 续租不被回收；budget 并发不超 limit；kill 后 slot/reservation 回收；跨 UTC 日切预算自动建行。
10. backfill：50 万行分批/kill/resume；reclassify 同步组；legacy 裸 token 迁移；key rotation in-flight/dead/expired manual；sentinel fail-fast。
11. RBAC：admin/operator/viewer；死信/raw/重放/删除；actor 审计；既有 admin 迁移后仍可登录。
12. 恢复：pgBackRest/WAL RPO 15min/RTO 2h；schema fail-fast。
13. 500 仓/50 万 finding：probes/key=1、重复 job=0、queue age P95<120s、report lag<60s、drain≤4h、WAL≤50GB、RSS≤5.5G、连接≤60。
14. schema/CSV：22 列 round-trip；pipeline API fixture（含 validation）；13 业务表断言；附录 A 全部 DDL 升级/回滚。
15. 资源：RSS≤5.5G、连接≤60、磁盘 85% 背压、SIGTERM 30s、slot/reservation 无泄漏。

## 17. 当前状态

仅 `0002` 验证队列雏形；本报告是目标设计，代码未完成。按 Phase 0/1 先实现验证组与基础设施，再进入计划/并行开发。

## 18. 附录 A：完整 DDL

```sql
-- business tables (0001 already has scanrun.deleted_at)
ALTER TABLE scanrun ADD COLUMN stop_requested_at timestamptz;
ALTER TABLE scanrun ADD COLUMN report_revision bigint NOT NULL DEFAULT 0;
ALTER TABLE scanrun ADD COLUMN report_dirty boolean NOT NULL DEFAULT false;
ALTER TABLE scanrun ADD COLUMN next_event_seq bigint NOT NULL DEFAULT 0;
ALTER TABLE scanrun ADD COLUMN pipeline_mode text NOT NULL DEFAULT 'legacy'
  CHECK (pipeline_mode IN ('legacy','queue'));
ALTER TABLE scanrun DROP CONSTRAINT IF EXISTS ck_scanrun_status;
ALTER TABLE scanrun ADD CONSTRAINT ck_scanrun_status
  CHECK (status IN ('queued','running','stopping','completed','partial',
                    'failed','stopped','deleted'));
ALTER TABLE finding ADD COLUMN is_canary boolean NOT NULL DEFAULT false;
ALTER TABLE finding ADD COLUMN path_hash text NOT NULL DEFAULT '';

ALTER TABLE validationrecord ADD COLUMN applied_generation bigint NOT NULL DEFAULT 0;
DELETE FROM validationrecord a USING validationrecord b
 WHERE a.finding_id=b.finding_id AND a.id<b.id;
CREATE UNIQUE INDEX IF NOT EXISTS uq_validationrecord_finding ON validationrecord(finding_id);

ALTER TABLE "user" ADD COLUMN role text NOT NULL DEFAULT 'viewer'
  CHECK (role IN ('admin','operator','viewer'));
UPDATE "user" SET role='admin' WHERE username='admin';
ALTER TABLE auditlog ADD COLUMN actor_user_id bigint;
CREATE INDEX ix_auditlog_actor ON auditlog(actor_user_id,created_at);

-- read models / ops
CREATE TABLE run_report_latest (
  run_id text PRIMARY KEY, generation bigint NOT NULL, path text NOT NULL,
  content_hash text NOT NULL, updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE run_owner_counter (
  run_id text NOT NULL, owner text NOT NULL, accepted int NOT NULL DEFAULT 0,
  PRIMARY KEY(run_id,owner)
);
CREATE TABLE run_repo_state (
  run_id text NOT NULL, repo_key text NOT NULL,
  status text NOT NULL CHECK (status IN ('queued','scanning','done','failed','skipped')),
  parsed jsonb NOT NULL DEFAULT '{}', updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY(run_id,repo_key)
);
CREATE INDEX ix_run_repo_state_status ON run_repo_state(run_id,status);
CREATE TABLE run_metrics (
  run_id text PRIMARY KEY, counters jsonb NOT NULL DEFAULT '{}',
  coverage jsonb NOT NULL DEFAULT '{}', keyword_engine jsonb NOT NULL DEFAULT '{}',
  finalized boolean NOT NULL DEFAULT false, finalized_reason text NOT NULL DEFAULT '',
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE worker_heartbeat (
  worker_id text PRIMARY KEY, stage text NOT NULL, host text NOT NULL DEFAULT '',
  pid int NOT NULL DEFAULT 0, last_seen timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX ix_worker_heartbeat_stage ON worker_heartbeat(stage,last_seen);
CREATE TABLE backfill_progress (
  name text PRIMARY KEY, last_id bigint NOT NULL DEFAULT 0,
  state text NOT NULL DEFAULT 'running' CHECK (state IN ('running','done','failed')),
  detail text NOT NULL DEFAULT '', updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE sentinel (
  id int PRIMARY KEY DEFAULT 1 CHECK(id=1), ciphertext text NOT NULL,
  key_id text NOT NULL, created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE key_error (
  id bigserial PRIMARY KEY, source_table text NOT NULL, source_id text NOT NULL,
  key_id text NOT NULL DEFAULT '', error text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX ix_pipelinejob_retention ON pipelinejob(state,updated_at) WHERE state IN ('done','dead','cancelled');
CREATE INDEX ix_validationgroup_retention ON validationgroup(state,updated_at) WHERE state IN ('done','dead','cancelled');
CREATE INDEX ix_eventoutbox_published ON eventoutbox(published_at) WHERE published_at IS NOT NULL;
```

- `create-admin` 必须写 role='admin'；启动 `bootstrap_admin`：优先把 `PANEL_ADMIN_USERNAME` 对应用户提升 admin；否则若没有 admin 且仅有一个用户，提升该用户；其他 viewer。测试自定义管理员名。
- 启动 bootstrap（幂等）：
  - `INSERT INTO clone_semaphore(id,max_inflight) VALUES(1,$n) ON CONFLICT DO NOTHING`；
  - `provider_slot` 按配置的 provider 列表 `INSERT ... ON CONFLICT DO NOTHING`；
  - `rate_limit` 按配置 scope `INSERT ... ON CONFLICT DO NOTHING`；
  - `validation_budget` 按当天/provider 配置 `INSERT ... ON CONFLICT DO NOTHING`；
  - `sentinel` 不存在则用 sealer 写 `v1:keyid:...`；已存在但解密失败 fail-fast；
  - run 创建时 upsert `run_metrics(run_id)` 和 report job。
- 旧 `validationrecord` composite 唯一键保留，新 finding 唯一索引并存，rollback 安全。
- `pipeline_mode` 旧 run legacy，新 run queue；job/group 必须匹配。
- 表/索引/唯一键迁移在事务内；backfill_progress + advisory lock 分批。
