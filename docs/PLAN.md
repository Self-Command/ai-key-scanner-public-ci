# Rust 重写实施计划

> **状态：v1.0 生效（2026-12-06）。** 设计 v1.4 已通过三份子 agent 复检（PASS）；本计划作为并行开发基线。

> **For agentic workers:** REQUIRED SUB-SKILL: use `superpowers:subagent-driven-development`（推荐）或 `superpowers:executing-plans`，按任务逐个实现；每个任务结束必须能独立测试并提交。步骤用 `- [ ]` 跟踪。

**Goal:** 把 Gitee-only 的 `gitee-key-scan 0.3.0` 重写为纯 Rust 产品：CLI + 面板后端 + PostgreSQL，功能等价、0 Python、性能达标。

**Architecture:** workspace 多 crate；扫描器与面板以子进程解耦；head 用内置 72 条规则（另两种检测保留）；全历史调用外部 Kingfisher；验证层按 `bab5024` 移植；面板后端 axum + sqlx/PostgreSQL，前端保留。

**Tech Stack:** Rust 1.100（GNU target + static CRT）、tokio、axum、sqlx(PostgreSQL)、rusqlite(SQLite)、reqwest、regex/aho-corasick、serde、tracing、clap；外部 git、Kingfisher v2.20.0、Node 24。

**Spec:** `docs/SPEC.md` + `../DESIGN-RUST-REWRITE.md` v1.0

## Global Constraints

- 0 Python：不得新增 `.py`、`pyproject.toml`、Python 依赖。
- 面板前端只做“删除已下线发现入口”的最小改动，视觉/布局不改。
- 事实数据（72 规则、322 catalog、API 夹具）M0 冻结后只读。
- API 契约以 0.3.0 `openapi.json` + 44 端点夹具为准；字段只增不改。
- 扫描器状态库仍是 SQLite（0.3.0 schema）；面板库是 PostgreSQL 16（13 表）。
- 时间：内部 UTC；API 输出 naive UTC `YYYY-MM-DDTHH:MM:SS`。
- 验证层不误判：无真实 HTTP 证据不产生 `INVALID`。
- 每个任务：`cargo fmt --check`、`cargo clippy -D warnings`、`cargo test -p <crate>` 通过后提交。
- 严禁提交真实 key/token；测试 key 运行时构造。

## Review Focus

1. **72 条规则的等价性**：18 个唯一 pattern、55 条共用 `sk-` 泛化、上下文/key-label/lookbehind 语义；优化后候选集合必须逐字节一致。
2. **两种 SSE 格式**：`/api/events/stream` 是 data-only；`/api/runs/{id}/events/stream` 是 `id/event/data`。写错一个前端就整页失效。
3. **PostgreSQL 时间语义**：0.3.0 前端按 naive 字符串 `new Date()`；`timestamptz` 若序列化出 `+00:00` 会改列表/图表行为。
4. **Kingfisher 超时/partial**：单次调用语义；超时杀进程树、仓库 partial、不伪造 coverage、不投影 completed。
5. **target-success 与 reveal/raw export**：前者按 `done` 仓库数；后者是显式例外（CSRF+审计），默认仍脱敏。

## 执行方式

- **并行执行（2026-12-06 用户恢复授权）**：按文件所有权拆波次并行，同时最多 3–4 个 agent。
- 子 agent 只改自己任务的 crate/文件；不跨 crate 改接口；冻结数据只读；不执行 `git add/commit`。
- 每个波次结束由集成者统一 `cargo fmt/clippy/test` 并提交，再进入下一波。
- 若本机负载过高，临时降为 1–2 个 agent（用户可随时要求）。

### 波次

| 波次 | 任务 | 并行度 |
|---|---|---|
| W0/W1（已完成） | 0.x 事实冻结、1.1–1.5、2.4 | — |
| W2a | 2.1 gitee、2.3 git、2.5 classify | 3 |
| W2b | 2.2 discover、2.6 scan、1.6 PG | 3 |
| W2c | 2.7 API 模式、2.8 Kingfisher HEAD、2.9 pipeline | 3 |
| W3 | 3.x history + 4.x verify | 3 |
| W4 | 5.x 面板 | 3–4 |
| W5 | 6.x 联调发布 | 2–3 |

---

## M0 事实冻结

### Task 0.1 API 契约夹具

**Files:**
- Create: `fixtures/api/openapi.json`、`fixtures/api/endpoints.md`、`fixtures/api/sse/*.txt`
- Create: `crates/akc-panel/tests/contract.rs`（后续任务填充）

**Interfaces:**
- Produces: 44 端点的方法/路径/状态码/JSON 形状；两种 SSE 的字节序列样例。

- [ ] 用 0.3.0 基线导出 `/openapi.json`（`python -m uvicorn app.main:app` 后 `GET /openapi.json`），只提交 JSON，不提交脚本。
- [ ] 逐端点记录成功/401/403/409/429/分页响应到 `fixtures/api/`。
- [ ] 记录 `/api/events/stream` 与 `/api/runs/{id}/events/stream` 的原始字节（含 heartbeat）。
- [ ] 写 `endpoints.md`：14 组 44 端点 + 方法 + 说明。
- [ ] 提交：`docs(contract): freeze 0.3.0 api fixtures`。

### Task 0.2 规则与 preset 冻结

**Files:**
- Create: `crates/akc-rules/data/rules.json`、`crates/akc-rules/data/magpie_presets.json`
- Create: `crates/akc-rules/data/README.md`

**Interfaces:**
- Produces: 72 条规则（23 基础 + 49 Magpie 派生）、71 厂商、18 唯一 pattern、55 条 `sk-`；每条含 provider/key_type/pattern/confidence/require_context/context_patterns/match_reason。

- [ ] 从 0.3.0 的 `providers.py` + `magpie_presets.json` 导出规则，含派生规则。
- [ ] 写 `README.md` 记录计数与派生规则（provider id/host 上下文）。
- [ ] 断言脚本（`xtask` 或测试）：72/71/18/55。
- [ ] 提交：`docs(rules): freeze 0.3.0 rule set (72 rules / 71 providers)`。

### Task 0.3 验证目录冻结

**Files:**
- Create: `crates/akc-verify/data/catalog.json`、`crates/akc-verify/data/README.md`

**Interfaces:**
- Produces: 322 route / 77 provider / 63 preset / 68 region-plan / 307 supported + 15 special / 16 region 族；`RouteSpec` 13 字段。

- [ ] 从 `bab5024` 的 `validation.py` + `verification/registry.py` 导出 catalog。
- [ ] 写计数断言：322/77/63/68/307/15/16 与协议分布（openai_chat 133、anthropic 102、responses 64、decision 14、multi_field 9）。
- [ ] 记录 `adapter_version`、region/plan、supported/special 原因。
- [ ] 提交：`docs(verify): freeze 322-route catalog`。

### Task 0.4 控制仓库 / Kingfisher 桩 / 基线

**Files:**
- Create: `fixtures/repos/`（脚本生成的小型 git 仓，含 HEAD/历史植入 key）
- Create: `fixtures/kingfisher/kingfisher-stub.*`（固定 JSON 输出）
- Create: `fixtures/perf/`（1000 仓清单/大仓样本说明）

- [ ] 生成控制仓库：HEAD key、历史 key、假 key、二进制/大文件各一。
- [ ] 写 Kingfisher 桩：正常/超时/非 0/非法 JSON/重复 coverage 五种模式。
- [ ] 跑 0.3.0 基线：记录 head/history/验证/ingest 的 P50/P95、RSS、请求数。
- [ ] 提交：`test(fixtures): add control repos, kingfisher stub, baseline numbers`。

---

## M1 骨架

### Task 1.1 `akc-core`

**Files:** `crates/akc-core/src/{lib,config,error,models,mask,fingerprint,time,events}.rs`

**Interfaces:**
- `Candidate`（0.3.0 字段）、`RepoInfo`、`RunParams`、`ScanStats`。
- `AppError`/`ErrorCode`；`mask_key(&str) -> String`；`fingerprint(key, pepper) -> String`（HMAC-SHA256 前 32 hex）。
- `format_rfc3339(DateTime<Utc>) -> String`（aware；微秒非 0 才带）。
- `Event` 枚举（0.3.0 实测 12 个事件名，见 SPEC §8）+ `to_json_line()`；payload 以 ingest 字段为准。

- [ ] 写测试：mask 边界（≤8/≤16/>16）、fingerprint 稳定、时间格式无时区后缀、错误码字符串稳定。
- [ ] 运行 `cargo test -p akc-core` 确认失败。
- [ ] 实现类型/配置/错误/工具。
- [ ] 测试通过；`cargo fmt/clippy`。
- [ ] 提交：`feat(core): domain types, config, errors, masking`。

### Task 1.2 `akc-keyrules`

**Files:** `crates/akc-keyrules/src/lib.rs`

**Interfaces:** `PROVIDER_FAMILIES`、`canonical_family(provider) -> Option<&str>`、`KeyVariantRule`。

- [ ] 测试：家族映射、变体规则、未知 provider 返回 None。
- [ ] 实现；测试通过。
- [ ] 提交：`feat(keyrules): provider families and key variants`。

### Task 1.3 `akc-store`（SQLite）

**Files:** `crates/akc-store/src/lib.rs`、`tests/state.rs`

**Interfaces:** `StateStore::open(path)`；`add_repo/mark_started/mark_done/counts/pending_repos`；启动恢复 `scanning→discovered`。

- [ ] 测试：schema 与 0.3.0 一致、恢复、计数、重复 add 幂等。
- [ ] 实现；测试通过。
- [ ] 提交：`feat(store): sqlite repo state compatible with 0.3.0`。

### Task 1.4 `akc-report`

**Files:** `crates/akc-report/src/{lib,csv,json,markdown}.rs`

**Interfaces:** `write_csv(rows, masked)->io::Result<()>`、`write_json`、`write_markdown`；22 列常量；流式写出。

- [ ] 测试：22 列顺序、默认明文、`--masked`、最长 key 优先替换、空结果。
- [ ] 实现；测试通过。
- [ ] 提交：`feat(report): streaming csv/json/markdown with masking`。

### Task 1.5 `akc-cli` 骨架

**Files:** `crates/akc-cli/src/{main,args,commands}.rs`

**Interfaces:** 7 子命令 + `serve`/`migrate`；退出码 0/2/3；`--help` 文案。

- [ ] 测试：`--help` 含 7 子命令；未知参数退出码 2；`providers` 输出 72 条。
- [ ] 实现 clap 骨架（命令调用 stub）。
- [ ] 测试通过。
- [ ] 提交：`feat(cli): command skeleton`。

### Task 1.6 PostgreSQL schema + 面板 db 模块

**Files:** `crates/akc-panel/migrations/0001_init.sql`、`crates/akc-panel/src/db.rs`、`tests/db.rs`

**Interfaces:** `Db::connect(url)`、`migrate()`；13 张表 + 索引 + `schema_migrations`。

- [ ] 用 testcontainers 或本地 PG 建库；断言 13 张业务表、唯一键、索引存在。
- [ ] 实现迁移与连接池。
- [ ] 测试通过。
- [ ] 提交：`feat(panel): postgres schema and migrations`。

---

## M2 发现 + head

### Task 2.1 `akc-gitee`
客户端/token pool/QPS/widget 搜索/详情/API tree+blob。测试用 mock server。提交 `feat(gitee): client with token pool and qps`。

### Task 2.2 `akc-discover`
query packs/反馈/冷却/补货/gate/target-success(done)。测试：空查询、冷却、owner cap、target 达成即停。提交 `feat(discover): keyword-only discovery engine`。

### Task 2.3 `akc-git`
tier 化 clone/fetch、`ls-tree -z`、常驻 `cat-file --batch-command`（双线程、in-flight ≤8MB）、超时/杀树。测试：浅/全缓存隔离、非 shallow 断言、Windows 管道。提交 `feat(git): tiered cache and streaming cat-file`。

### Task 2.4 `akc-rules`
72 条规则编译（18 pattern）、单遍匹配、上下文扇出、边界/key label。注意：`rules.json` 保留 Python 原始负向后视，Rust `regex` 不支持 lookaround → 引擎侧剥离固定宽度后视（`(?<![A-Za-z0-9_-])`）并用 `boundary_ok` 复刻语义，数据不可改。测试：golden 72 × 样本，`raw_key/path/line/provider` 与 0.3.0 逐字节一致。提交 `feat(rules): single-pass 72-rule matching`。

### Task 2.5 `akc-classify`
fake filter + candidate policy + context class + 短路顺序。测试：三条负向合同、verdict 快照。提交 `feat(classify): fake filter and candidate policy`。

### Task 2.6 `akc-scan` 内置
路径优先级/跳过/行首索引/字节匹配/统计；repo 只写 done/failed，partial 记 run 级。测试：控制仓、大文件、二进制、partial。提交 `feat(scan): builtin head scanner`。

### Task 2.7 head API 模式
Gitee tree/blob API 取文件；`max_files=250`、`tree.truncated` 记 partial/coverage；同一规则/判定；`--head-mode api`。测试：mock API、限流、截断。提交 `feat(scan): api head mode`。

### Task 2.8 Kingfisher HEAD（可选）
`--git-history none` + checkout/worktree；大仓 `--large-repo-mode builtin|checkout`；`detector=kingfisher+builtin`。测试：桩正常/超时/大仓两模式。提交 `feat(scan): optional kingfisher head detector`。

### Task 2.9 pipeline + canary
发现→gate→clone→scan 流水线、双车道、事件账本（0.3.0 实测事件名，见 SPEC §8）、canary、`scan --repo`。测试：端到端控制仓、崩溃恢复、target-success、events.jsonl 与 0.3.0 夹具逐字段比对。提交 `feat(pipeline): end-to-end run with canary`。

### Task 2.10 前端最小删改
按设计 §0.4 的 6 改 + 1 验证不动：`types.ts`（discovery_mode 用 string）、`run-form.tsx`、`components/runs/scan-parameter-catalog.ts`、`runs/[id]/page.tsx`（仅历史只读）、`labels.ts`、`runs/page.tsx`；keywords 不改。测试：`npm ci && npm run build` + `tsc --noEmit` + Playwright 冒烟。提交 `feat(web): remove retired discovery inputs`。

---

## M3 全历史

### Task 3.1 Kingfisher 适配器
命令构造、单次调用、超时杀树、版本检查、stderr 排空。测试：桩五种模式。提交 `feat(history): kingfisher process adapter`。

### Task 3.2 JSON 解析与映射
流式多文档、coverage max、AI 过滤、provider 映射、路径过滤、去重、脱敏、partial。测试：桩样例逐条。提交 `feat(history): stream parsing and normalization`。

### Task 3.3 pipeline 集成
`--scan-mode full-history`、`since-commit` 增量下界、`--history-since-hours/until/max-commits/pages`、续跑；`_resolve_history_since_commit` 两种路径（Gitee `list_commits` / 本地 `rev-list`）产出同一 SHA。测试：控制仓历史 + deep 预设。提交 `feat(history): integrate full-history mode`。

---

## M4 验证层

### Task 4.1 目录与模型
`routes_data.rs` 生成、`RouteSpec`、322 断言、family 回退、multi_field。提交 `feat(verify): route catalog`。
### Task 4.2 probes/quota/model discovery
5 协议 payload/header、HTTP 分类、额度解析、模型发现单飞/两档缓存。测试：真值表/桩。提交 `feat(verify): probes, quota, model discovery`。
### Task 4.3 三轴状态机
枚举、project、classify_all/aggregate、FAKE_STATUSES、verdict_channel_label。测试：真值表 + 不误判合同。提交 `feat(verify): tri-axis state machine`。
### Task 4.4 证据缓存 + PG 持久化
cache_key（含版本）、强度校验、UPSERT、短锁；`akc-panel::evidence`。测试：并发同 key、复用下限、崩溃复位。提交 `feat(verify): evidence cache and postgres persistence`。
### Task 4.5 worker/SSE/手动/复验
批量、并发、超时/退避、`validation_minimal`、手动验证（自定义 endpoint 合成 RouteSpec）、`validate.csv` 17 列 + BOM、bulk `all`、revalidation、SSE 进度、`unprobed_routes`。提交 `feat(verify): worker, manual validation and revalidation`。

---

## M5 面板

### Task 5.1 axum 骨架 + auth/CSRF + health
会话 cookie、CSRF 双提交、登录限流、`/api/auth/*`、`/api/health`。测试：夹具。提交 `feat(panel): auth, csrf, health`。
### Task 5.2 迁移/导入
13 表迁移、0.3.0 SQLite 导入、Fernet 重加密（含 `appsetting.encrypted=true`）、`validationrecord.unprobed_routes` 旧行 NULL/unknown、幂等。测试：副本导入、重跑、round-trip。提交 `feat(panel): migration and legacy import`。
### Task 5.3 runs API + launcher
创建/列表/详情/停止/重试/删除/下载；子进程启动；上限 4/同模式 1。提交 `feat(panel): runs api and launcher`。
### Task 5.4 ingest
seek(offset)、批量 upsert、聚合噪声事件、提交后 publish。测试：断线重放、offset 恢复。提交 `feat(panel): incremental ingest`。
### Task 5.5 findings/repositories/coverage
窄列查询、SQL 排序下推、keyset 内部、`page/page_size`、reveal/export、覆盖度。测试：50 万行 P95。提交 `feat(panel): findings and coverage api`。
### Task 5.6 其余 API
keywords/meta/settings/audit/schedule/validations/revalidation。测试：44 端点夹具。提交 `feat(panel): remaining 0.3.0 api surface`。
### Task 5.7 dashboard
summary/timeseries 单查询/索引。测试：P95。提交 `feat(panel): dashboard queries`。
### Task 5.8 SSE
两种格式：events 首帧 `event: ready` + data-only；runs `id/event/data` + `after_id` DB 重放；broadcast/ring、心跳。测试：字节序列。提交 `feat(panel): sse streams`。
### Task 5.9 前端 E2E
`pnpm build` + Playwright（删改后）对 Rust 后端。提交 `test(web): e2e against rust backend`。

---

## M6 联调发布

### Task 6.1 契约套件
44 端点 × 成功/错误 + SSE 字节；CI 门禁。提交 `test(contract): full api fixture suite`。
### Task 6.2 差分 + golden
0.3.0 vs Rust 候选/统计/报告（验证列豁免）；72 规则 golden。提交 `test(diff): differential and rule golden`。
### Task 6.3 性能基准与调优
按 §12 指标跑控制集；不达标依次应用 O1–O9。提交 `perf: meet throughput and latency budgets`。
### Task 6.4 Compose/镜像
api/web/postgres、健康检查、Kingfisher 内置、迁移启动。提交 `build: compose images`。
### Task 6.5 文档/发布
README、DEPLOY、CHANGELOG；验收清单。提交 `docs: release notes`。

---

## 首轮串行派发（已完成）

| 顺序 | Agent | 任务 | 状态 |
|---|---|---|---|
| 1 | fact-rules | 0.2 | 已提交 |
| 2 | fact-verify | 0.3 | 已提交 |
| 3 | keyrules | 1.2 | 已提交 |
| 4 | fact-api | 0.1 | 已提交 |
| 5 | fixture-perf | 0.4 | 已提交 |
| 6 | core | 1.1 | 已提交 |
| 7 | store | 1.3 | 已提交 |
| 8 | report | 1.4 | 已提交 |
| 9 | cli | 1.5 | 已提交 |
| 10 | rules | 2.4 | 已提交 |

## 当前波次（并行）

| Agent | 任务 | 文件所有权 |
|---|---|---|
| history | 3.1–3.3 + 2.8 | `crates/akc-history/**`、`crates/akc-cli/src/{pipeline,commands}.rs` |
| verify-engine | 4.1–4.3 | `crates/akc-verify/**` |
| frontend | 2.10 | `panel/frontend/**` |

下一波：4.4 证据持久化/worker（akc-panel::evidence）、5.1–5.9 面板、M6 联调。
