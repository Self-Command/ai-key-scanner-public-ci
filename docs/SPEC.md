# 工程规范（SPEC）

> **状态：v1.0 生效（2026-12-06）。** 设计报告 v1.4 已通过架构/需求/独立终审三份子 agent 复检（PASS）；本规范作为开发基线。设计依据：`docs/DESIGN.md`。

> 本规范约束 `ai-key-scanner-rust` 仓库的全部代码、数据与交付物。设计依据见 `../DESIGN-RUST-REWRITE.md` v1.0。任何冲突以设计报告为准；规范只负责“怎么做”，不重新定义产品。

## 1. 范围与优先级

1. 功能等价 0.3.0（Gitee-only）；发现只保留关键词；验证层按 `bab5024`。
2. 0 Python：仓库内不得出现 `.py`、`pyproject.toml`、Python 运行时依赖。
3. 面板前端保留；只允许删除已下线发现入口的最小改动（D3/D4）。
4. 性能是验收项（D15）：关键吞吐 ≥ 0.3.0 的 1.5×，延迟/内存有界（§12）。
5. 外部依赖：系统 `git`、Kingfisher v2.20.0、Node 24（仅前端）、PostgreSQL 16。

优先级：正确性 > 兼容性 > 性能 > 代码优雅。任何优化不得改变候选集合、状态投影或 API 契约。

## 2. 仓库结构

```
Cargo.toml                  workspace（resolver=2）
rust-toolchain.toml         Windows GNU + 静态 CRT
.cargo/config.toml          target-feature=+crt-static
crates/<crate>/src/lib.rs   单 crate 单职责
crates/akc-cli/src/main.rs  唯一二进制入口
crates/akc-rules/data/      冻结的 72 条规则 + 18 pattern
crates/akc-verify/data/     冻结的 catalog.json（322/77/63/68/307+15）
crates/akc-panel/migrations 内嵌 SQL 迁移
fixtures/                   控制仓库、API 夹具、Kingfisher 桩
docs/                       SPEC/PLAN
```

规则：

- 新文件必须属于某个 crate 的明确职责；禁止 `utils.rs` 垃圾桶。
- 跨 crate 只通过公开类型/函数交互；`pub(crate)` 默认，公开面最小化。
- `akc-core` 不依赖 IO；`akc-verify` 不依赖数据库；面板不依赖扫描器状态库（启动迁移除外）。
- 事实数据（规则、catalog、preset）以 JSON/常量入库，生成物入库；运行时不得下载规则。

## 3. 工具链与构建

- Rust `stable`，edition 2021；本机固定 `stable-x86_64-pc-windows-gnu` + `+crt-static`。
- CI 可用宿主默认工具链；Windows 构建必须用 GNU target。
- 格式化：`cargo fmt --all -- --check`。
- Lint：`cargo clippy --workspace --all-targets -- -D warnings`。
- 测试：`cargo test --workspace`；性能基准单独 `--release`。
- 依赖：只用 workspace 依赖；新增依赖需在 crate 的 `Cargo.toml` 用 `workspace = true`，并在 PR 说明用途。
- 禁止 `unsafe`（除非有 `// SAFETY:` 说明并经评审）。

## 4. 代码规范

- 命名：类型 `PascalCase`，函数/变量 `snake_case`，常量 `SCREAMING_SNAKE_CASE`；错误码字符串 `UPPER_SNAKE`。
- 模块：按职责拆分（`client`/`engine`/`store`/`routes`），单文件 > 800 行需拆分。
- 错误：库用 `thiserror` 定义具体错误；CLI/面板边界用 `anyhow` 包装；禁止生产路径 `unwrap()/expect()`（测试可用）。
- 异步：IO 用 tokio；阻塞操作（git/Kingfisher/rusqlite/文件）一律 `spawn_blocking` 或专用线程池。
- 时间：内部 `chrono::DateTime<Utc>`；API 序列化为 naive UTC 字符串 `YYYY-MM-DDTHH:MM:SS`（兼容 0.3.0 前端）。
- 文本：扫描按字节处理，命中后才 `from_utf8_lossy`；行长/上下文窗口以字节计。
- 规则：`akc-rules/data/rules.json` 保留 Python 原始 pattern（含负向后视）；Rust `regex` 不支持 lookaround，引擎必须剥离固定宽度后视并用手写 `boundary_ok` 复刻，且用 golden 证明 `raw_key` 逐字节一致；禁止修改冻结数据来绕过。
- 注释：只解释“为什么”，不复述代码；公共 API 必须有 `///`。

## 5. 错误模型

```rust
pub struct AppError { pub code: ErrorCode, pub message: String, pub source: Option<...> }
pub enum ErrorCode { TokenMissing, ApiRateLimited, CloneFailed, ScanTimeout, KingfisherMissing, KingfisherTimeout, KingfisherInvalidJson, DbBusy, Internal }
```

- 错误码稳定，不随文案变化；日志字段 `code`。
- 用户可见 `detail` 文案保持 0.3.0 原样（含中文），由 fixtures 断言。
- 重试：仅 `ApiRateLimited`/网络/超时；最多 1 次，指数退避上限 30s。
- 禁止把 key、token、header 写入错误消息。

## 6. 日志与可观测性

- `tracing`；默认 `info`，`RUST_LOG` 覆盖；JSON 输出可选。
- 每条日志必须可关联 `run_id`/`repo`/`stage`；高频文件事件不进日志，只进 `events.jsonl`。
- 脱敏：任何日志/DB/API 出现 key 必须走 `mask_key`；`raw_key` 只在显式 reveal/raw export 路径。
- 事件账本：`events.jsonl` 追加写，行内 `{event, ts, ...payload}`；**不写 `run_id`**（run 由目录/面板上下文标识，与 0.3.0 一致）；事件名冻结在 `akc-core::events`。

## 7. 配置

优先级：CLI 参数 > 环境变量 > `config.toml` > 默认值。

- Gitee token：`GITEE_TOKEN` 或 `config.toml [gitee].token`（gitignored）。
- 面板：`PANEL_*` 环境变量保持 0.3.0 名称；新增 `DATABASE_URL`。
- Kingfisher：`--kingfisher-bin` > `PANEL_KINGFISHER_BIN` > `tools/kingfisher/kingfisher` > PATH。
- 所有默认值集中在 `akc-core::config`，不得散落魔法数。

## 8. 领域契约

**Candidate**：字段与 0.3.0 一致（22 列视图），`raw_key` 仅内存/导出；DB 存 `raw_key_encrypted` + fingerprint（HMAC-SHA256(pepper, raw_key) 取前 32 hex，对齐 `util.fingerprint`）。

**Run 状态**：`queued → running → (completed | partial | failed | stopped)`；停止中 `stopping`。
**仓库状态**：`discovered → scanning → done | failed`（0.3.0 语义）；`partial` 仅 run 级（覆盖率不足/shortfall），不写 `repos.status`。
**target-success**：按 `repos.status='done'` 计数；面板 `_completion_shortfall` 按 `max_repos`，两者分开。

**事件**：0.3.0 实测名 = `pipeline_start`、`pipeline_done`、`discovery_error`、`discovery_done`、`repo_discovered`、`repo_detail_error`、`seed_missing`、`repo_scan_start`、`repo_scan_done`、`repo_retry`、`rate_limit_wait`、`finding`；`range_*` 删除；payload 以 0.3.0 `ingest._apply_progress_event` 读取字段为准，M0 用真实 `events.jsonl` 冻结。新增事件只能追加。字段顺序与浮点展示不作为契约（按 JSON 对象比较）；数值舍入由 emit 侧按 0.3.0 处理。

## 9. 存储规范

### 9.1 扫描状态库（SQLite）

- `rusqlite` bundled；WAL、`synchronous=NORMAL`、`busy_timeout=30s`。
- 单表 `repos`，schema 与 0.3.0 一致；启动 `scanning → discovered`。
- 写入按 50 条/事务批量；崩溃最多丢最后一批（可重扫）。
- 事件不落 SQLite，只写 `events.jsonl`。

### 9.2 面板库（PostgreSQL 16）

- `sqlx` + `runtime-tokio-rustls`；连接池默认 10，`acquire_timeout=10s`。
- 13 张业务表（0.3.0 的 9 + 验证层 4）；`schema_migrations` 不计入。
- 时间列 `timestamptz`；API 输出 RFC3339 aware UTC，按 0.3.0 `isoformat()` 条件：微秒非 0 带 `.ffffff`，为 0 不带；字符串列保持 `text`（`Repository.created_at`、`KeywordStat.last_hit`）。
- JSON 列 `jsonb`；状态列 `text + CHECK`；业务 ID `text`，自增 `bigserial`。
- 迁移：`crates/akc-panel/migrations/NNNN_*.sql`，只追加不修改；`akc-panel migrate` 执行。
- 唯一键：`finding (run_id, fingerprint, repo, path, line, scope)`；`verificationevidence.cache_key`。
- 索引按设计报告 §6.2；新增查询必须带索引或 `EXPLAIN` 证明可接受。
- 写路径：单语句 UPSERT；批量用多值 INSERT/COPY；事务提交后再发 SSE。

### 9.3 旧数据导入

- 0.3.0 SQLite 9 表 → PostgreSQL 13 表；逐列映射。
- `raw_key_encrypted`/`line_text_encrypted` 与 `appsetting.encrypted=true` 的 `value_json`（如 `gitee_token`）：旧 `secret_key` 解密 → 新 `secret_key` Fernet 加密；`encrypted` 标志列保持 bool。
- 幂等 upsert；失败可重跑；导入不阻塞扫描。
- 导入工具输出统计（每表行数/跳过数/错误），不打印明文。

## 10. API 规范

- 契约源：0.3.0 的 `openapi.json` + 44 端点夹具；字段只增不改。
- 路由按 0.3.0 的 14 组；不实现 `/api/tokens`、`/api/schedules` CRUD、`/api/validations/bulk|{id}`。
- SSE：
  - `/api/events/stream`：首帧 `event: ready\ndata: {"status":"connected"}`，之后仅 `data: {topic,data,ts}`（无 `id:`）。
  - `/api/runs/{id}/events/stream`：`id/event/data`，`after_id` 从 DB 重放。
- 认证：会话 cookie + CSRF 双提交；`GET /api/auth/csrf` 必须保留；登录限流 5/60s。
- 错误：`{"detail": "..."}`；HTTP detail 英文（0.3.0 原文），`run.error`/summary 中文；401/403/409/429 语义；文案 fixtures 断言。
- 分页：`page/page_size`，默认 runs 20 / findings 50 / audit 100 / repositories 50 / run events 500；上限对应 200/200/500/200/2000。
- reveal/`masked=false` 导出：CSRF + 审计 + 显式参数。
- 手动验证：`POST /api/findings/{id}/validate` 体 `{mode: quota|models（默认 quota）, endpoint, api_key, headers}`；bulk 体 `{ids≤100, action, state, mode: all|auto|quota|models（默认 auto）, endpoint, headers}`（无 `routes`）。
- CLI `validate`：17 列 `validation.csv`（BOM + `str(list)` attempts），输入只取空/UNVERIFIED 行并按 `(provider, raw_key)` 去重。

## 11. 并发与资源

- tokio 多线程；git/Kingfisher/文件/rusqlite 在 blocking 池。
- 池大小：IO 6–8、CPU `ncpu/2`、验证 8、SSE 无阻塞。
- 有界 channel（64）；满则反压发现层。
- 子进程全局 semaphore ≤ `ncpu`；fd 预算 ≤ 256；单仓 in-flight ≤ 8 MB。
- 取消：run 级 `CancellationToken`；停止时先取消再杀子进程树。
- 超时：clone 180s、Kingfisher 180s、验证 6s（手动 30s）、DB acquire 10s。

## 12. 性能预算（M0 实测后冻结）

| 指标 | 预算 |
|---|---|
| head 吞吐 | ≥ 0.3.0 ×1.5；P50 ≤2.5s/仓、P95 ≤6s（2000 文件/100MB） |
| 规则匹配 CPU | ≤ 0.3.0 ×0.6（18 pattern 单遍） |
| repos/min（1000 仓） | ≥ 0.3.0 ×1.5；首 finding −40% |
| full-history | 5k 提交 ≤10min；coverage 100%；partial <5%；RSS ≤1GB |
| 验证 | ≥30 凭据/min；P95 <2s/探测；route 数 = `_candidate_specs` 选中数（不设固定上限） |
| ingest | 10k findings ≤2s；读 ≤2MB/s；写 ≥5000 行/s |
| 面板 | findings P95 <100ms@100k；summary P95 <60ms；SSE 200 订阅 p99 <500ms |
| 资源 | head RSS ≤512MB；峰值 ≤1.5GB；24h 增长 <5% |

基准门禁：同一控制集上任何指标不得差于 0.3.0 的 0.9×；关键吞吐未达 1.5× 需说明。

## 13. 安全

- token 只存 `config.toml`/env/Fernet 密文；不进 URL、日志、DB 明文。
- clone 优先 `http.extraHeader`；URL 含 token 时必须脱敏。
- 面板容器内 `0.0.0.0`，宿主只发布 `127.0.0.1`。
- 列表/详情默认 `mask_key`；reveal/raw export 显式 + CSRF + 审计。
- CLI 默认明文（D11），启动/导出打印警告。
- 依赖审计：`cargo audit`；Kingfisher 固定版本 + 校验和。

## 14. 测试与 CI

- 单元测试与代码同文件或 `tests/`；每个 crate 至少覆盖公开 API。
- 集成：`fixtures/repos/` 控制仓库（HEAD/历史植入 key）；`fixtures/kingfisher/` 桩。
- 契约：`fixtures/api/` 夹具逐端点断言（状态码/JSON/SSE 字节）。
- Golden：72 条规则 × 样本矩阵，输出与 0.3.0 一致。
- 差分：扫描候选/统计/报告 vs 0.3.0；验证列豁免。
- 性能：`benches/` 或 `xtask bench`；CI 跑冒烟，nightly 跑完整。
- CI 顺序：fmt → clippy → test → contract → golden → perf-smoke。
- 禁止提交真实 key；测试 key 运行时构造。

## 15. 提交、评审与 DoD

- Conventional Commits：`feat|fix|perf|refactor|test|docs|chore(scope): ...`。
- 每个任务一个提交；提交前必须 `cargo fmt/clippy/test`。
- PR 描述：改了什么、为什么、如何验证、契约影响、性能影响。
- DoD：测试通过、契约不变（或显式说明）、无明文密钥、无未使用依赖、文档更新。

## 16. 子 agent 协作规则

- 每个 agent 只改自己任务列出的文件/目录；跨 crate 接口以 `akc-core` 的公开类型为准。
- 不得修改他人 crate 的 `Cargo.toml`（依赖在各自 crate 内声明）。
- 不得改冻结数据（`akc-rules/data`、`akc-verify/data`、`fixtures/api`），只能读；需要变更先报告。
- 并发构建时若 `Cargo.lock` 冲突，以仓库最新提交为准重新生成。
- 任务完成输出：改动文件、接口、测试命令/结果、遗留问题。
