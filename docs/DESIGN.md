# ai-key-scanner Rust 重写设计报告

| 项目 | 内容 |
|---|---|
| 文档版本 | v1.4（第四轮复检修复版） |
| 日期 | 2026-12-06 |
| 产品基线 | `gitee-key-scan 0.3.0`（内层仓库提交 `e2911a8`，2026-11-25） |
| 验证层基线 | `ai-key-scanner bab5024`（内层仓库 main，2026-12-05） |
| 交付形态 | 纯 Rust 扫描器 + Rust 面板后端；面板前端保留（仅删已下线入口）；**0 Python** |
| 面板数据库 | **PostgreSQL 16**（新库 + 迁移/导入工具；替代 0.3.0 的 SQLite） |
| 仓库形态 | 新建干净仓库（不复用 gscanner 的 git 历史） |
| 全历史扫描 | 复用外部 Kingfisher v2.20.0（单次调用语义，不做自研分块游标） |
| 状态 | 三份子 agent 复检均 PASS（2026-12-06） |

---

## 0. 摘要与复检记录

把 Gitee-only 的 `gitee-key-scan 0.3.0` 整体替换为 Rust 实现：

- **扫描器**：关键词发现 → 仓库过滤 → 浅克隆/API 模式 → 内置 72 条规则；全历史调用 Kingfisher。
- **面板**：Next.js 前端保留（只删除已下线的发现入口）；FastAPI 后端以 axum 按 0.3.0 真实契约重写。
- **验证层**：完整移植 `bab5024`（322 route / 77 厂商 / 63 preset / 68 region-plan）。
- **发现通道**：只保留关键词检索；删除 range-id / manual / live-widget / owner-prefix 扩展。
- **性能**：功能不变前提下做流水线、规则引擎、git IO、PostgreSQL、SSE、验证并发的优化，指标纳入验收（D15）。

### 0.1 已锁定决策

| ID | 决策 | 依据 |
|---|---|---|
| D1 | 产品功能面以 0.3.0 为准，Gitee-only | 用户指定 |
| D2 | 扫描器与面板后端全部 Rust，0 Python | 用户指定 |
| D3 | 面板布局/视觉风格不变；允许删除已下线发现入口（交互元素减少）；其余零改动 | 用户指定 + D4 约束 |
| D4 | 发现只保留关键词检索；range-id/manual/live-widget/owner-prefix 删除 | 用户指定 |
| D5 | Key 验证层以 `bab5024` 为准，完整移植 | 用户指定 |
| D6 | full-history 复用外部 Kingfisher v2.20.0，不自研 | 用户决定 |
| D7 | 仍依赖系统 `git` CLI（与现有 gscanner 一致） | 工程约束 |
| D8 | head 扫描使用内置 Rust 规则，对齐 0.3.0 的 **72 条规则（71 厂商）** | 等价性要求 |
| D9 | 新建干净仓库，不复用 gscanner 历史 | 用户决定 |
| D10 | 面板库改用 PostgreSQL，允许新库 + 迁移工具 | 用户决定 |
| D11 | CLI 明文导出保持 0.3.0 兼容（默认明文，`--masked` 可选） | 用户决定 |
| D12 | 保留 `scan --repo` 作为显式仓库扫描（非发现通道） | 用户决定 |
| D13 | 删除 owner/prefix 扩展；关键词发现仅保留 query 检索 | 本人决定 |
| D14 | 不兼容旧面板会话：重写后重新登录 | 本人决定 |
| D15 | 功能不变前提下做性能优化，并以可测指标验收 | 用户追加 |
| D16 | head 保留 0.3.0 的三种检测：内置/`--head-mode api`/可选 Kingfisher HEAD | 功能等价 |
| D17 | full-history 默认单次 Kingfisher 调用；`--since-commit` 只是增量下界，不做分块游标 | 复检 B6 |
| D18 | `--target-success` 按“已完成仓库数”计数（0.3.0 语义） | 复检 M5 |
| D19 | 面板表 = 0.3.0 的 9 张 + bab5024 验证层 4 张 = **13 张** | 复检 M6 |
| D20 | reveal / 明文导出是显式例外，需 CSRF + 审计；其余 API 一律脱敏 | 复检 B4 |
| D21 | 容器内绑 `0.0.0.0`，宿主机只发布 `127.0.0.1` | 复检 B5 |
| D22 | 验证不做“每凭据请求预算/截断”；按 `_candidate_specs` 选路，全部选中 route 探测，优化只用连接池/缓存/排序 | 复检 C4 |
| D23 | API 时间输出 RFC3339（aware UTC，含微秒），与 0.3.0 `.isoformat()` 字节一致 | 复检 C2 |
| D24 | 手动验证（`mode=quota|models`）与批量验证契约保留，走同一证据入口 + 审计 | 复检 S1 |
| D25 | 前端最小 diff 清单（6 改 + 1 验证不动）**默认执行**；用户可在 M2 前书面否决 | 复检 #8 |
| D26 | Kingfisher HEAD 运行前必须 checkout/worktree；大仓按 `large_repo_files` gate | 复检 C1 |
| D27 | 跨仓 blob 去重键含 `repo_key`；差分门禁扩到 repo/class/status/confidence | 复检 C5 |

### 0.2 复检修复记录

| 编号 | 复检问题 | 修复 |
|---|---|---|
| B1 | 前端零改动 vs 删除发现入口 | D3 改为“视觉/交互不变，允许删除已下线入口的最小改动”；前端改动清单进 M2/M5 |
| B2 | head 只写 23 条规则，漏 Kingfisher HEAD / API 模式 | D8 改为 72 条（23 基础 + 49 Magpie 派生）；D16 保留三种检测；验收加规则 golden |
| B3 | 端点/状态值与 0.3.0 不符 | §7 改为 0.3.0 实测 14 组 44 端点；run 状态 `completed/partial/failed/stopped` |
| B4 | “面板绝不返回明文”与 reveal/raw export 冲突 | D20；§6.3 不变量 4 增加显式例外；§10 写 CSRF + 审计 |
| B5 | 面板绑 127.0.0.1 导致 web 容器不可达 | D21；§11 写容器内 0.0.0.0、宿主 loopback |
| B6 | `since_commit` 无法作为分块游标 | D17；§5.3 改为单次调用 + 增量下界；删除虚构分块参数 |
| M1 | PostgreSQL 仍用 SQLite 思维 | §6.2 改为 sqlx 连接池、无 WAL/busy_timeout；逐列类型映射 |
| M2 | finding 去重键会丢位置 | §6.2/§6.3 改为 `(run_id, fingerprint, repo, path, line, scope)` |
| M3 | 面板不读扫描状态库与启动回填冲突 | §3.3 允许迁移阶段写；业务期只读；或由 CLI `migrate-state` 执行 |
| M4 | 证据全局锁串行 + 缓存键缺版本 | §5.4 改为 Postgres UPSERT + 短锁；缓存键含 adapter/evidence 版本 |
| M5 | target-success 语义未定义 | D18：按 `done` 仓库计数 |
| M6 | 9→13 表迁移与 Fernet 重加密未设计 | §6.2 给映射与重加密；迁移工具幂等 |
| M7 | 验证“证据”归属不清 | `akc-verify` 纯引擎；`akc-panel::evidence` 负责持久化 |

### 0.3 第二批复检修复（v1.1）

| 编号 | 问题 | 修复 |
|---|---|---|
| S1-a | 手动验证契约缺失 | D24；§5.4/§7 补 `ManualValidationRequest{mode: quota|models（默认 quota）, endpoint, api_key, headers}` 与 bulk `{ids≤100, action: set_state|revalidate, mode: all|auto|quota|models（默认 auto）, endpoint, headers}`（无 routes） |
| S1-b | `validate` 子命令契约缺失 | §2.1/附录 A 补 `--input/--output/--timeout/--concurrency/--no-minimal-request/--validation-provider/--provider-endpoint/--provider-header` + `validation.csv` 列 |
| S1-c | keywords config/live 快照未列 | §7 补 18 个 config 字段；明确 `/api/keywords/live` 是关键词快照，不是 live-widget |
| S1-d | Kingfisher 命令漏 path/exclude/extension 且多 clone-dir | §2.3 按 0.3.0 实际命令重写 |
| S1-e | runevent 保留期违反 D15 | 删除 O3 的保留期/分区 |
| S1-f | 每凭据 12 请求预算与全 route 冲突 | D22 删除预算；按 `_candidate_specs` 选中 route 全探测 |
| S1-g | 参数面缺 skip/extension/validation-timeout | 附录 A 补齐 |
| S1-h | D3 无最小 diff 清单 | §0.4 列 6 改 + 1 验证不动；默认执行、M2 前可书面否决 |
| U1 | findings 索引与 bab5024 不符 | §6.2 改为 `(validation_status,created_at)/(quota_status,created_at)/(provider,fingerprint)/(run_id,created_at)` |
| U2 | 启动回填不能只读 | §3.3 改为“启动迁移阶段可写；业务期只读” |
| U3 | SSE ready 帧/分页默认/detail 语言 | §5.6/§7 补 `event: ready`；分页逐端点；detail 保持英文 |
| U4 | 180s 超时与 5k ≤10min 冲突 | §5.3：默认 180s；5k 场景 `--kingfisher-timeout 600s`；验收按 600s |
| U5 | 24 端点组/事件账本/吞吐口径/O6 分块 | 全文修正为 14 组 44 端点；`akc-store` 只存 repos；写 ≥5000 行/s；删除“可选分块” |
| C1 | Kingfisher HEAD 跑在 no-checkout 克隆 | D26；§5.2 明确先 checkout/worktree、大仓 gate |
| C2 | 时间输出改 naive 会错 | D23；§6.2 改为 RFC3339 aware UTC（含微秒） |
| C3 | 403/402 分类被简化 | §5.4 逐行移植 `classify_http_status/classify_all_probe_failures/aggregate_route_evidence`；附录 B 只留聚合真值表 |
| C4 | 12 请求预算与 51-route provider 冲突 | D22；补 `bedrock-mantle` 51-route 测试 |
| C5 | 跨仓 OID 去重串 repo | D27；去重键加 `repo_key`；差分扩字段 |

### 0.4 前端最小 diff 清单（U0，默认执行；可在 M2 前否决）

| 文件/组件 | 具体改动 |
|---|---|
| `panel/frontend/lib/types.ts` | `ScanParams.discovery_mode` 改为 `string`（或保留旧 union 用于展示）；不要直接收窄成 `keyword`，否则 `runs/[id]` 的 `=== "range-id"` 会 TS2367 |
| `panel/frontend/components/runs/run-form.tsx` | 删除“范围顺序扫描（仓库 ID）”区块（约 524–552）、manual 开关（约 594–599）、range 游标（约 644+）；fast 预设改为实际行为并删除下线参数 |
| `panel/frontend/components/runs/scan-parameter-catalog.ts` | 删除 `--prefix/--per-prefix-pages/--prefix-batch/--prefix-offset/--live-widget/--live-pages/--expand-owners/--expand-users` 等下线项（约 147–430） |
| `panel/frontend/app/(panel)/runs/[id]/page.tsx` | 仅历史 run 只读展示：`discovery_mode` 按 `string` 比较、删 `manual_only` 编辑（约 480）；不新增 range/manual 能力 |
| `panel/frontend/lib/labels.ts` | 保留旧值 label 映射；可删“新增扫描”用的选项，不删展示映射 |
| `panel/frontend/app/(panel)/runs/page.tsx` | 删除已下线 discovery 筛选选项；保留旧 run 展示 |
| `panel/frontend/app/(panel)/keywords/page.tsx` | **不改**；`/api/keywords/live` 保留（关键词快照，不是 live-widget） |

只删入口/选项/文案，不改布局、样式、组件结构；其余前端零改动。**按本清单默认执行**，用户可在 M2 前书面否决；验收必须 `npm ci && npm run build` + `tsc --noEmit` + Playwright 通过（与 0.3.0 Dockerfile 一致）。若用户否决，则后端把旧 discovery_mode 值映射为 keyword 并返回警告，不能静默改变语义。

### 0.5 第三批复检修复（v1.2）

| 编号 | 问题 | 修复 |
|---|---|---|
| N1 | 前端 diff 路径错、漏 `runs/[id]`/`labels`/`runs`，收窄 union 触发 TS2367 | §0.4 修正路径、补 3 个文件、`discovery_mode` 用 `string`；验收加 `tsc --noEmit` |
| R1 | `--large-repo-mode` 漏保留，fast 预设会断 | §5.2/附录 A 补 `builtin|checkout`；验收加 fast 预设测试 |
| R2 | §5.2 去重键无 repo 作用域 | 明确“单仓内”；O11 跨仓键含 `repo_key` |
| R3 | `validate.csv` 列与 `ValidationResult` 不符 | §7 改为 17 字段（repo/provider/fingerprint/status/http_status/endpoint/latency_ms/quota_*/method/error/checked_at/attempts） |
| R4 | bulk 缺 `mode=all` 扩展 | §5.4/§7 接受 `all|auto|quota|models`；默认仍为 0.3.0 的 `auto`，`all` 为 bab5024 扩展 |
| R5 | `appsetting.encrypted` 是 bool 不是密文 | §6.2 改为“`encrypted=true` 的 `value_json` 才是密文” |
| R6 | 未探测 route 无落库字段 | `RouteEvidence` 加 `unprobed_routes`；`validationrecord`/API 返回 |
| R7 | 微秒输出未按 `isoformat()` 条件 | §6.2 改为“微秒非 0 才带 `.ffffff`”；夹具覆盖整秒/微秒 |

### 0.6 第四批复检修复（v1.3）

| 编号 | 问题 | 修复 |
|---|---|---|
| F1 | `validation.csv` 仍写 13 列 | §7 改为 `ValidationResult` 17 字段 + BOM/输入筛选/去重/attempts 序列化 |
| F2 | bulk 含不存在的 `routes` | §5.4/§7 删 `routes`；`mode` 接受 `all`（默认 `auto`，`all` 为 bab5024 扩展） |
| F3 | `run.error` 中文丢失 | §7 明确 `run.error`/summary 保持 0.3.0 中文 |
| F4 | 手动验证自定义 endpoint 的 route 身份未定义 | §5.4 合成 `RouteSpec(route_origin="manual")` + options 指纹含 endpoint/header hash |
| F5 | provider override 语法写错 | §7 改为 `provider=url` / `provider.header=value` |
| F6 | 22 列差分不完整 | §12.1 改为除 5 个验证列外 17 列全部逐值比对 |
| F7 | 附录 B 403 行与 §5.4 冲突 | 附录 B 拆 403 invalid/restricted 两行 |
| F8 | 348MB 基线不可复现 | §13 M0 记录来源/体积/行数 |
| F9 | U0 路径/默认执行/构建验收 | §0.4 修正路径、默认执行；§12 加 `pnpm build`/`tsc --noEmit` |

### 0.7 第四轮补充修复（v1.4）

| 编号 | 问题 | 修复 |
|---|---|---|
| G1 | `--history-pages` 漏保留，deep 预设/`history-max-commits` 断链 | §5.3/§2.1/附录 A 补 `--history-pages`；写明 `_resolve_history_since_commit` 用它做 `list_commits` 分页上限；加 deep 预设测试 |
| G2 | §5.4 “family 回退”不在 `_candidate_specs` | 删除该说法；family 逻辑归 `akc-panel::ensure_family_routes`；加 family 上下文 route golden |
| G3 | API 模式漏 `max_files=250`/`tree.truncated` | §5.2 补部分完成语义 |
| G4 | 手动验证 `mode` 默认值未写 | §5.4 补默认 `quota` |
| G5 | O11 只写重算 path/line | 改为重算 `repo_key/path/line/provider/context` |
| G6 | 构建命令与 0.3.0 Dockerfile 不一致 | 统一 `npm ci && npm run build` |
| G7 | validationrecord 缺 `unprobed_routes` 列 | §6.2 补列 |

---

## 1. 目标与非目标

### 1.1 目标

1. **功能等价**：0.3.0 的 CLI、面板、报告、状态库、调度、审计全部保留（发现方式除外）。
2. **0 Python**：无 Python 源码/运行时/依赖；`pip`/`uvicorn` 从镜像移除。
3. **面板可用**：布局/视觉不变；只删除已下线入口（交互元素减少）；API 契约按 0.3.0 冻结。
4. **验证完整**：`bab5024` 语义 + route 级证据 + 动态模型 + 额度/账户路由 + 复验。
5. **性能**：同一控制集上关键吞吐 ≥ 0.3.0 的 1.5×，延迟/内存有界（§8）。
6. **可运维**：Compose 一键起 api/web/postgres；断点续跑；审计；健康检查。
7. **可测试**：控制仓库、Kingfisher 桩、API 夹具、规则 golden、性能基准可离线复现。

### 1.2 非目标

- 不新增 GitLab / 其他平台。
- 不新增 range-id/manual/live-widget/owner-prefix 发现通道。
- 不自研全历史扫描引擎。
- 不重设计面板 UI；不做主题/布局改版。
- 不做分布式/多机调度。
- 不做 Kingfisher 本地分块游标（D17）。

---

## 2. 基线分析（按代码核准）

### 2.1 0.3.0 功能面

| 能力 | 0.3.0 事实 | 本设计处理 |
|---|---|---|
| CLI | `canary` / `scan` / `discover` / `pipeline` / `providers` / `validate` / `help` | Rust 全量重写 |
| 发现 | `--discovery-mode auto/keyword/range-id/manual` + live-widget + prefix/owner 扩展 | **只留 keyword**；其余删除（D4/D13） |
| head 检测 | 内置 72 条规则（默认）；`--head-mode api` 走 Gitee API；配置 Kingfisher 时先跑 Kingfisher HEAD（`detector=kingfisher+builtin`） | 三种都保留（D16） |
| 规则 | 23 条基础 + 49 条 Magpie 派生 = **72 条 / 71 厂商 / 18 个唯一 pattern / 55 条共用 `sk-` 泛化** | 冻结为 Rust 常量 + golden |
| 全历史 | 单次 `kingfisher scan --git-history full`；`--since-commit` 是增量下界；`--history-max-commits/since-hours/until/pages`；超时 180s | 保持单次语义（D17） |
| 判定 | fake filter + candidate policy（TEST_FIXTURE/EXAMPLE/BUILD/DOC/SUSPICIOUS） | Rust 等价移植 |
| 验证 | 0.3.0 `validation.py`（89,851 B，urllib 无池，CLI 并发 2 / 面板 8） | 弃用，改 `bab5024` |
| 报告 | CSV 22 列 / JSON / MD；默认明文，`--masked` 可选 | 保持（D11）；警告 + 审计 |
| 状态 | SQLite `repos` 表 + `events.jsonl` + run 产物 | 保持表结构/事件语义 |
| 面板 | 14 组路由 / 44 端点 / 9 张表；SQLite WAL；SSE 两种格式；调度=AppSetting | 前端保留；后端 Rust；库改 PostgreSQL（13 表） |
| 部署 | `api`（Python+Kingfisher）+ `web`（Next.js）；宿主 127.0.0.1 发布 | api 换 Rust + Postgres 服务（D21） |

### 2.2 验证层基线（`bab5024`）

| 组件 | 事实 |
|---|---|
| 目录规模 | **322 route / 77 provider / 63 preset / 68 region-plan / 307 supported + 15 special / 16 个可检索 region 族** |
| 路由模型 | `RouteSpec` 13 字段，含 `adapter_version`；`ProviderRateLimiter` |
| 三轴 | `AuthStatus`（VALID/INVALID/FORBIDDEN/UNCHECKED）× `CapabilityStatus`（OK/RESTRICTED/NOT_APPLICABLE/UNPROVEN）× `QuotaStatus`（HAS/ZERO/EXHAUSTED/NOT_APPLICABLE/NOT_RETURNED/QUERY_FAILED） |
| 公开状态 | `FAKE / VALID / VALID_NO_QUOTA / INVALID / PENDING / CHECKING`；`FAKE_STATUSES` 常量 |
| 证据 | 阶梯 NONE(0)/UNREACHED(1)/REJECTED(2)/VALID(3)/CAPABILITY_PROVEN(4)；缓存键含 `ADAPTER_VERSION`+`EVIDENCE_VERSION`+options 指纹；复用下限 `REJECTED` |
| 关键函数 | `classify_http_status`、`classify_all_probe_failures`、`aggregate_route_evidence`、`public_status_for`、`verdict_channel_label`、`resolve_quota_update`、`persist_route_evidence` |
| 家族/变体 | `key_rules.py` 的 `PROVIDER_FAMILIES / canonical_family / KeyVariantRule` 必须一起移植 |
| 面板侧 | `validation_worker`、`validation_results`、`revalidation`、`/api/validations`、`/api/revalidation`、SSE |

### 2.3 Kingfisher 复用边界

- 版本：v2.20.0，镜像内置 `/opt/kingfisher/kingfisher`；本地 `tools/kingfisher/kingfisher`；`PANEL_KINGFISHER_BIN`/`--kingfisher-bin`。
- 调用：

```
kingfisher scan <repo-or-path> --no-validate --git-history full --format json \
  --jobs 8 --max-file-size 2 --no-update-check --no-extract-archives --no-binary \
  [--rules-path ...] [--rule ...] [--branch ...] \
  [--path-prefix P ...] [--exclude GLOB ...] [--file-extension EXT ...] \
  [--skip-file-extension EXT ...] [--since-hours N] [--since-commit SHA]
```

- 0.3.0 的 `--path-prefix/--exclude/--file-extension/--skip-file-extension` 由 `include_paths/skip_paths/include_extensions/skip_extensions` 驱动；默认追加 `--exclude vendor/** --exclude node_modules/**`（除非 `--include-vendor`）。
- 0.3.0 **没有** `--git-clone-dir`/`--keep-clones`，设计不引入。
- Rust 侧仍做第二次路径过滤（相对化/扩展名/vendor），保证 coverage 与 0.3.0 统计口径一致。
- Rust 负责：进程生命周期、超时杀树、JSON 多文档流式解析、AI 规则过滤、provider 映射、候选判定、去重、脱敏、覆盖率、partial。
- 不做：历史遍历、规则引擎、Kingfisher 内部分块。
- 语义：单次调用；`--since-commit` 表示“从这个提交之后开始”，用于增量，不是“翻页到更老提交”的游标（D17）。

---

## 3. 总体架构

### 3.1 部署拓扑

```
┌──────────────────────────────┐          ┌────────────────────────────────┐
│ Next.js 面板前端（保留）       │  /api/*  │ Rust 面板后端（axum）            │
│ node:24 standalone :3000     ├─────────▶│ 容器内 0.0.0.0:8000             │
└──────────────────────────────┘          └───────┬────────────────┬───────┘
                                                  │ spawn 子进程     │ sqlx
                                                  ▼                  ▼
                                       ┌────────────────────┐   ┌────────────────┐
                                       │ Rust 扫描 CLI        │   │ PostgreSQL 16  │
                                       │ (gitee-key-scan)    │   │ panel db       │
                                       └───┬────────────┬───┘   └────────────────┘
                                           │            │
                                 ┌─────────▼──┐   ┌─────▼──────────────┐
                                 │ 系统 git    │   │ Kingfisher v2.20.0 │
                                 │ (clone/    │   │ (full-history 外挂) │
                                 │  cat-file) │   └────────────────────┘
                                 └────────────┘
```

### 3.2 数据流

```
关键词发现 → 仓库过滤(gate) → 状态库(repos) → 克隆/API/缓存
    → head 内置扫描 / Kingfisher HEAD / API 模式
    → Kingfisher 全历史（单次，可选增量）
    → 候选规范化/判假/分级 → events.jsonl + candidates.csv + report.*
    → 面板 ingest → PostgreSQL → 验证 worker → route 证据 → API / SSE → 前端
```

### 3.3 进程边界

- 面板不内嵌扫描逻辑，以子进程启动 CLI：`run_id`、`--out-dir`、`--state-db`、参数 JSON。
- CLI 按行写 `events.jsonl`；面板 `seek(offset)` 增量 ingest；退出后最终 ingest。
- **例外**：面板启动的**迁移阶段**可以写扫描状态库（0.3.0 `backfill_shared_scan_state` 会 merge `state-*.db` 并改写 `run.state_db`）；业务运行期只读。另一路径是由 CLI `migrate-state` 在启动前完成写迁移，面板只校验。
- 面板与扫描器共享领域类型（`akc-core`），不共享运行时状态。

---

## 4. 模块设计

### 4.1 Cargo workspace

| crate | 职责 | 关键内容 |
|---|---|---|
| `akc-core` | 领域模型/配置/错误/工具 | `Candidate`、`RepoInfo`、`ScanStats`、`RunParams`、`AppError`、mask/fingerprint/time/ID |
| `akc-keyrules` | 厂商/家族/变体规则 | `PROVIDER_FAMILIES`、`canonical_family`、`KeyVariantRule` |
| `akc-rules` | 检测规则 | 72 条规则、18 个唯一 pattern、key label、上下文、边界、单遍匹配 |
| `akc-classify` | 判假/分级 | fake filter、candidate policy、context class、置信度惩罚、短路顺序 |
| `akc-gitee` | Gitee 访问 | reqwest 客户端、token pool、QPS 桶、widget 搜索、API tree/blob、元数据 |
| `akc-discover` | 关键词发现 | query packs、反馈统计、adaptive rounds、冷却、补货、gate |
| `akc-git` | git 操作 | clone/fetch（tier 化）、`ls-tree -z`、常驻 `cat-file --batch-command`、超时/杀树 |
| `akc-scan` | head 扫描 | 路径优先级、过滤、行首索引、匹配、统计；内置/API/Kingfisher HEAD 三种检测 |
| `akc-history` | Kingfisher 适配 | 命令、单次调用、JSON 流解析、映射、覆盖率、partial |
| `akc-verify` | 验证引擎（纯） | 路由目录、probes、quota、model discovery、三轴状态机、证据评估、缓存键 |
| `akc-store` | 扫描状态库 | SQLite `repos` 状态、迁移；仅扫描器使用；事件只写 `events.jsonl` |
| `akc-report` | 报告 | CSV/JSON/Markdown、脱敏、raw 开关、流式导出 |
| `akc-panel` | 面板后端 | axum、auth/CSRF、SSE、jobs、ingest、调度、设置、audit；`evidence` 子模块负责 Postgres 持久化 |
| `akc-cli` | CLI | clap 子命令、参数校验、退出码、`serve`/`migrate` |
| `xtask` | 生成/校验 | 路由目录、规则 golden、契约夹具、性能基准入口 |

### 4.2 依赖方向

```
akc-cli ──▶ akc-discover ──▶ akc-gitee
   │            │
   ├──▶ akc-scan ──▶ akc-git
   ├──▶ akc-history ──▶ akc-git
   ├──▶ akc-verify ──▶ akc-keyrules / akc-core
   ├──▶ akc-store ──▶ akc-core
   └──▶ akc-report ──▶ akc-core
akc-panel ──▶ akc-verify / akc-core / PostgreSQL(sqlx)
```

约束：`akc-core` 无 IO；`akc-verify` 无数据库依赖（纯引擎）；证据持久化只在 `akc-panel::evidence`；面板业务期不读扫描状态库。

### 4.3 关键数据结构

**Candidate（对齐 0.3.0 字段）**

```
repo, repo_source, provider, key_type, raw_key, fingerprint,
path, line, line_text, redacted_line_text, scope, blob_oid,
confidence, status, reasons, match_reason, is_canary,
candidate_class, key_verdict, context_class, context_flags,
validation_status, validation_method, quota_status, quota_kind,
quota_raw, discovery_query
```

**Run 事件**：`{ "event": "...", "ts": "...", ... }`（不写 `run_id`，与 0.3.0 一致；run 由目录/面板上下文标识）

**RouteSpec（13 字段）**：`provider_id, family, preset_id, region, plan, protocol, base_url, auth_endpoint, models_endpoint, models_unauthenticated, supported, route_origin, adapter_version`

**RouteEvidence**：三轴 + `route_supported/checked/rate_limited/quota_exhausted/account_only/auth_protected/errors[]/attempts[]/unprobed_routes`（未探测 route 计数，落 `validationrecord` 并在 API 返回）

---

## 5. 关键流程

### 5.1 关键词发现（唯一通道）

- 输入：query 种子/后缀、内置 query packs、`--query`、分页/排序；星/fork/size/时间/language/topic/fork 规则；`--target-success`、`--max-repos`、owner cap。
- 循环：取 query → Gitee 搜索（独立 QPS 桶）→ **详情回源（固定 `detail_workers`，与 0.3.0 一致，不因字段齐全而跳过）** → gate → `repos(status=discovered)`。
- 反馈：命中率、空白轮、冷却、补货、探索比例；统计落 `keyword-engine.json`。
- `--target-success`：按 **`done` 仓库数** 计数（D18）；需要 `--state-db`；与 `max_repos`、`shortfall` 的关系按 0.3.0。
- 删除：range-id/manual/live-widget/prefix/owner 扩展；`--keyword-only` 仍接受（默认行为）。
- 性能：发现与扫描用有界 channel 重叠（预取 2 页 query）；不改变停止条件。

### 5.2 Head 扫描

**三种检测（D16）**

1. **内置（默认）**：浅克隆 + 72 条规则。
2. **API 模式**：`--head-mode api`，用 Gitee tree/blob API 取文件，不 clone；沿用 0.3.0 `HeadScanner` 的 `max_files=250` 与 `tree.truncated` 处理（截断即 partial/coverage 记录，不装完成）。
3. **Kingfisher HEAD（可选）**：配置 `--kingfisher-bin` 时先跑 `kingfisher scan --git-history none`，再跑内置；`detector=kingfisher+builtin`。**运行前必须 `git checkout`/worktree**（0.3.0 `shallow_scan._checkout`）；大仓行为按 `--large-repo-mode builtin|checkout`：`builtin` 跳过 Kingfisher、`checkout` 仍 checkout 后跑 Kingfisher；默认阈值 `large_repo_files=5000`；`--head-mode api` 与 Kingfisher HEAD 互斥（API 模式不落盘，无 checkout 对象）。

**内置流程**

1. clone：`--depth 1 --single-branch --no-checkout`，缓存 tier=`head`；token 不进 URL。内置模式不 checkout；Kingfisher HEAD 前单独 checkout/worktree（D26）。
2. 列举：`git ls-tree -r -z -l <ref>`；解析 NUL 分隔，避免路径转义。
3. 选择：路径优先级；跳过 vendor/node_modules/dist/build/target/venv、二进制后缀、lock；单文件 ≤ 2 MB；可选 include-vendor。
4. 读取：常驻 `git cat-file --batch-command`（stdin 写线程 + stdout 读线程，in-flight ≤ 8 MB）；二进制 NUL/非文本跳过并记录。
5. 匹配：18 个唯一 pattern 单遍扫描；55 条 `sk-` 规则按上下文扇出；上下文窗口 ±240；key label/边界；行号用预计算行首索引。
6. 判定：fake filter → candidate policy；**永不丢弃**，打标。
7. 统计：`blobs_total/scanned/skipped/bytes`；超预算 → run 级 `partial`（repos 仍按 done/failed 记账）。
8. 去重：单仓内 `(raw_key, path, line, blob_oid)` 取最高置信度；跨仓缓存键必须含 `repo_key`（D27）。

**优化**：IO（clone）与 CPU（扫描）分池；`fetch_workers=6`、CPU 池 `ncpu/2`；有界 channel 反压；blob OID 去重后再读。

### 5.3 Full-history（Kingfisher 单次调用）

- 前置：解析 binary；缺失 → `KINGFISHER_MISSING`（该 run 失败，与 0.3.0 一致）；`--version` 记事件。
- 克隆：history tier 的 bare mirror；若已有 shallow head 缓存则不复用（tier 隔离），并断言非 shallow。
- 调用：单次 `--git-history full`；`--since-commit` 仅在增量场景作为下界；`--since-hours`、`--history-until`、`--history-max-commits`、`--history-pages`（默认 10）按 0.3.0。`_resolve_history_since_commit` 用 `--history-pages` 作为 `list_commits` 分页上限来解析边界 SHA；Rust 实现走 Gitee `list_commits` 或本地 `rev-list`，两种路径必须产出同一 `since_commit`。
- 超时：默认 180s；5k 提交验收场景用 `--kingfisher-timeout 600s`；超时 → 杀进程树（Windows `taskkill /T /F`，Unix killpg）→ 仓库 `partial`，不伪造覆盖率。
- 解析：stdout 流式多文档 JSON；coverage 取各文档最大值；stderr 独立线程排空。
- 映射/过滤/去重/脱敏/覆盖率：同 §2.3 职责。
- **不做**：分块游标、`--until-commit`、块级 partial（D17）。

### 5.4 验证层（`bab5024` 完整移植）

**目录**：`catalog.json` 冻结 322/77/63/68/307+15/16 族；构建期生成 `routes_data.rs`；分布断言。

**选择（按 `bab5024` 真实算法，不做“全 route 盲扫”）**：

- 移植 `_candidate_specs`：按 context host/region 选 best route（`route_score`），再 `_expand_quota_routes` 追加额度/账户路由；**不含 family 回退**（family 逻辑在面板 `ensure_family_routes`，用于建 `credentialroute`，不进入验证选路）；`multi_field` 缺 endpoint → `INCOMPLETE_CREDENTIAL`。
- **不做每凭据请求预算/截断**（D22）；仅保留基线的“首个 VALID 短路”（额度可证时）。未探测 route 必须显式计数且不参与聚合；没有任何 route 证据时才投影 `PENDING/UNCHECKED`；首个 VALID 仍按基线返回 `VALID`；不得因“未探测”产生 `INVALID`。
- route 选择加 golden：同 context 下与 Python 选出的 route 集合一致（含 51-route 的 `bedrock-mantle`）。

**探测**：

1. 动态模型发现（单飞 + 两档缓存：公共 `models_unauthenticated` 按 `(provider,url)` 跨凭据共享；认证档按凭据）。
2. 认证探测：5 协议 payload/header；模型来自动态发现。
3. 额度/账户探测；失败不影响认证结论。
4. 分类：`classify_http_status` + provider 语义；`models` 200 不单独作为认证证据；`account_only` 例外。

**证据**：

- 三轴 → 公开状态：**逐行移植** `classify_http_status`、`classify_all_probe_failures`、`aggregate_route_evidence`、`public_status_for`，不写简化规则。
  - 402 本身不是 `VALID_NO_QUOTA`：先记 `UNCHECKED/QUOTA_*`，只有聚合出“认证有效 + 额度耗尽”才投影 `VALID_NO_QUOTA`。
  - 403 按 provider semantics：`invalid` → `AUTH_FORBIDDEN`；`restricted` → `AUTH_VALID + CAPABILITY_RESTRICTED`；400/404/405/422 在 `auth_evidence` 时可为 `AUTH_VALID + RESTRICTED`；429/5xx/网络 → `UNCHECKED`。
  - 无真实 HTTP 证据绝不 `INVALID`；未探测 route 显式计数并投影 `PENDING`。
  - 附录 B 只作为**聚合真值表**，不能替代上述函数。
- 缓存键：凭据 × route × options × `ADAPTER_VERSION` × `EVIDENCE_VERSION`；复用强度 ≥ `REJECTED`。
- 持久化：`akc-panel::evidence` 的 `persist_route_evidence`，Postgres `INSERT ... ON CONFLICT (cache_key) DO UPDATE`；每 key 短锁，不全局串行。
- 版本/家族：`key_rules.py` 一起移植。

**HTTP**：共享 `reqwest::Client`（keep-alive、池上限 32/host、TCP keepalive）；per-host 令牌桶；重试 1 次。

**Worker**：批量/并发/超时/退避、`validation_minimal`、`context_validation_mode`、模型缓存、额度刷新、复验间隔；SSE 进度。

**手动验证（D24）**：

- `POST /api/findings/{id}/validate`：`ManualValidationRequest{mode: quota|models（默认 quota）, endpoint, api_key, headers}`（`extra=forbid`）；保留 0.3.0 语义。
- `POST /api/findings/bulk`：`{ids: ≤100, action: set_state|revalidate, state, mode: all|auto|quota|models, endpoint, headers}`（**无 `routes`**；默认 `auto` 兼容 0.3.0 面板，`all` 为 bab5024 的 quota→models 完整 sweep 扩展）。
- 结果仍经 `persist_route_evidence` 单入口 + 审计事件；不得绕过不误判合同。
- **自定义 endpoint 的 route 身份**：合成 `RouteSpec{provider_id, protocol:"manual", base_url:endpoint, route_origin:"manual", adapter_version:"manual"}`；cache_key 的 options 指纹包含 endpoint、headers 的稳定 hash、**`api_key` 覆盖的 fingerprint（不存明文）**；审计记录 endpoint/override-key fingerprint（header 值脱敏）。`endpoint` 为空时按 `_candidate_specs` 选 catalog route。
- 前端已有手动验证 UI，E2E 必须覆盖自定义 endpoint/mode。

### 5.5 报告与脱敏

- CSV 22 列；JSON/MD 结构对齐；流式写出（不整表驻留）。
- 默认明文（D11），启动/导出打印显式警告；`--masked` 可用。
- 面板列表/详情默认脱敏；`POST /api/findings/{id}/reveal` 与 `GET /api/findings/export?masked=false` 是**显式例外**，需 CSRF + 审计（D20）。
- 指纹 `fingerprint(raw_key, pepper)`；`line_text` 按最长 key 优先 mask。

### 5.6 面板 ingest 与调度

- 启动：`POST /api/runs` → `scanrun(queued)` → 子进程 → `running` → `completed|partial|failed|stopped`；并发上限 4、同模式 1。
- ingest：`seek(offset)` 增量读；高频 `file_scanned/file_skipped` 只聚合计数，不逐条写 `runevent`；finding/validation 批量 upsert（COPY/多值 INSERT）；**事务提交后再 publish SSE**。
- 不删除历史 `runevent`（0.3.0 无保留期；O3 不做 retention）。
- SSE：
  - `/api/events/stream`：首帧 `event: ready\ndata: {"status":"connected"}`，之后仅 `data: {topic,data,ts}`（无 `id:`）。
  - `/api/runs/{id}/events/stream`：`id: ... / event: ... / data: ...`，支持 `after_id` 重放（DB 查询）。
- 调度：`GET/PUT /api/schedule` + `POST /api/schedule/run-now`；配置存 `appsetting`；字段 `enabled/mode/interval_minutes/daily_time/next_run_at`；本地时区。
- 设置/审计：沿用 0.3.0 接口与字段。
- 面板 `partial` 口径：`_completion_shortfall` 按 `max_repos`（0.3.0 行为）；CLI `target-success` 按 `done`（D18）；两者不混用，M0 夹具分别覆盖。

---

## 6. 数据模型

### 6.1 扫描状态库（SQLite，与 0.3.0 兼容）

`repos` 表：

```
full_name TEXT PRIMARY KEY,
created_at, stars, forks, source, status, error,
discovered_at, started_at, completed_at, duration_s,
files_total, files_scanned, detector
```

- 启动 `scanning → discovered`；状态 `discovered/scanning/done/failed`。
- 每 run 目录：`events.jsonl`、`candidates.csv`、`report.json`、`report.md`、`summary.json`。
- 事件只落 jsonl，不进 SQLite（与 0.3.0 一致）。

### 6.2 面板库（PostgreSQL 16，13 张表）

**表**：`user`、`scanrun`、`runevent`、`repository`、`finding`、`validationrecord`、`keywordstat`、`auditlog`、`appsetting`（0.3.0 的 9 张）+ `credential`、`credentialroute`、`verificationevidence`、`modelcatalogcache`（bab5024 验证层 4 张）。

说明：bab5024 另有 `scanschedule`/`scantoken` 两张表，**不移植**（0.3.0 无对应路由/UI；调度用 `appsetting`，token 用 `credential`/配置）。因此目标固定 13 张业务表。

**类型映射**：

| 旧类型/字段 | PostgreSQL |
|---|---|
| 时间戳 `*_at` | `timestamptz`；API 序列化为 **RFC3339 aware UTC**，按 0.3.0 `datetime.isoformat()` 的条件输出：微秒非 0 时带 `.ffffff`，为 0 时不带（D23） |
| `Repository.created_at`、`KeywordStat.last_hit`（字符串） | 保持 `text` |
| 一般 `*_json` 字段 | `jsonb` |
| `appsetting.value_json` | **`text` 或 JSON-string envelope**；`AppSetting.encrypted` 是 **bool 标志列**（不是密文）；仅 `encrypted=true` 的值（如 `gitee_token`）是 Fernet 密文，迁移需解密/重加密 |
| 状态/枚举 | `text` + `CHECK` |
| 自增主键 | `bigserial` |
| 业务 ID（run_id/username） | `text` |

**索引**：findings `(validation_status, created_at)`、`(quota_status, created_at)`、`(provider, fingerprint)`、`(run_id, created_at)`；runevent `(run_id, seq)` 唯一 + `(run_id, event)`；credential/evidence `cache_key` 唯一；keywordstat `(run_id, query)`；audit `(created_at)`。

**唯一键**：`finding` = `(run_id, fingerprint, repo, path, line, scope)`（M2）；`verificationevidence.cache_key` 唯一。

**validationrecord 追加列**：`auth_status/capability_status/quota_kind`（text）、`unprobed_routes`（int default 0）、`attempts_json`（jsonb）；迁移时旧列保留、新列补默认值。

**迁移**：

- `migrations/*.sql` 内嵌；`akc-panel migrate`；`schema_migrations` 表不计入 13 张业务表。
- 0.3.0 SQLite 导入：9 表逐列映射 → 13 表；`raw_key_encrypted`/`line_text_encrypted` 与 `appsetting` 中 `encrypted=true` 的 `value_json`（如 `gitee_token`）用旧 `secret_key` 解密、用新 `secret_key` 重新 Fernet 加密；`encrypted` 标志列保持 bool；round-trip 测试；幂等 upsert；失败可重跑。
- `--auto-migrate` 仅显式开启；默认启动只校验版本。

### 6.3 不变量

1. 覆盖率由事件/计数派生，禁止手写多桶恒等式。
2. 候选永不因“路径像测试”被丢弃；只降置信度或打标。
3. 证据只有一条落库路径；同一 `(credential, route, options, adapter, evidence)` 复用最强证据且强度 ≥ `REJECTED`。
4. 面板默认脱敏；**reveal / `masked=false` 导出是显式例外**，需 CSRF + 审计（D20）。
5. 仓库身份 `repo_key`（小写 `host/full_name`），跨 run 去重。
6. `partial` 绝不投影为 `completed`。
7. `target-success` 按 `done` 仓库数计数（D18）。

---

## 7. 面板 API 契约（0.3.0 实测）

**14 组 / 44 端点**（M0 用 `openapi.json` 冻结；下表为方法级清单）：

| 组 | 端点 |
|---|---|
| health | `GET /api/health` |
| auth | `GET /api/auth/csrf`、`GET /me`、`POST /login`、`POST /logout`、`POST /password` |
| dashboard | `GET /api/dashboard/summary`、`GET /timeseries` |
| events | `GET /api/events/stream`（首帧 `event: ready`，之后 data-only SSE） |
| runs | `GET /api/runs`、`POST /api/runs`、`GET /{run_id}`、`POST /{run_id}/stop`、`POST /{run_id}/retry`、`DELETE /{run_id}`、`GET /{run_id}/events`、`GET /{run_id}/events/stream`、`GET /{run_id}/download/{name}` |
| schedule | `GET /api/schedule`、`PUT /api/schedule`、`POST /api/schedule/run-now` |
| findings | `GET /api/findings`、`GET /{id}`、`POST /bulk`、`POST /{id}/validate`、`POST /{id}/reveal`、`PUT /{id}/state`、`GET /export` |
| repositories | `GET /api/repositories`、`GET /api/coverage` |
| keywords | `GET /api/keywords`、`GET /catalog`、`GET /config`、`PUT /config`、`GET /live` |
| meta | `GET /api/meta/catalog`、`/providers`、`/system` |
| validations | `GET /api/validations` |
| revalidation | `GET /api/revalidation`、`PUT /api/revalidation` |
| settings | `GET /api/settings`、`PUT /api/settings` |
| audit | `GET /api/audit` |

**兼容规则**：

- JSON 字段名/类型/时间格式与 0.3.0 一致；新增字段只追加。
- 分页按端点冻结（M0 夹具）：

| 端点 | 默认 page_size | 上限 |
|---|---|---|
| `/api/runs` | 20 | 200 |
| `/api/findings` | 50 | 200 |
| `/api/audit` | 100 | 500 |
| `/api/repositories` | 50 | 200 |
| `/api/runs/{id}/events` | 500 | 2000 |

- `runs` 支持 `status` 过滤、`events?after_id=`。
- 错误 `{"detail": "..."}`；**HTTP `detail` 保持 0.3.0 英文原文**（如 `run not found`），中文由前端 `labels` 映射；**`run.error`/summary 保持 0.3.0 中文**（如“未达到目标仓库数”），前端原样展示；401/403/409/429 语义不变。
- 认证：会话 cookie + CSRF 双提交；`GET /api/auth/csrf` 必须保留；登录限流；`allowed_hosts`。
- SSE 两种格式严格区分（§5.6）；run 流支持 `after_id` 重放；面板流无内存历史。
- reveal/`masked=false` 导出：CSRF + 审计，返回 `{raw_key,line_text}`。
- 手动验证：`POST /api/findings/{id}/validate` 体 `{mode: quota|models, endpoint, api_key, headers}`；`POST /api/findings/bulk` 体 `{ids≤100, action: set_state|revalidate, state, mode: all|auto|quota|models, endpoint, headers}`（无 `routes`；`auto` 默认，`all` 扩展；`routes` 不对外暴露）。
- keywords：`GET/PUT /api/keywords/config` 字段 = `custom_queries, custom_suffixes, disabled_queries, batch_size, explore_ratio, barren_rounds, low_quality_rate, cooldown_rounds, auto_replenish, replenish_rounds, replenish_batch, max_queries, max_stalled_rounds, context_mining, window_widening, widen_step_days, max_since_days, quality`（18 项）+ `apply_to_run_id`；`GET /api/keywords/live` 是关键词引擎快照（非 live-widget），前端用它初始化配置。
- `GET /api/coverage` 字段：`exhaustive_full_history/history_bounds/head_coverage`（按 0.3.0 形状）。
- 不实现 `/api/tokens`（0.3.0 无）、`/api/schedules` CRUD、`/api/validations/bulk|{id}`（0.3.0 无）。

**CLI `validate` 子命令**（0.3.0 兼容）：

```
validate --input findings.csv --output validation.csv \
  [--timeout 12] [--concurrency 2] [--no-minimal-request] \
  [--validation-provider P] \
  [--provider-endpoint provider=url] \
  [--provider-header provider.header=value]
```

语义（0.3.0）：

- 输入 `utf-8-sig`；只取 `status` 为空或 `UNVERIFIED` 的行；按 `(provider, raw_key)` 去重；`--validation-provider` 过滤。
- 输出 `utf-8-sig`（带 BOM）；17 字段顺序固定；`attempts` 按 Python `str(list)` 形态落格（M0 字节级 golden 冻结）。
- 列：`repo, provider, fingerprint, status, http_status, endpoint, latency_ms, quota_limit, quota_used, quota_remaining, quota_raw, quota_status, quota_kind, method, error, checked_at, attempts`。

**M0 契约夹具**：`openapi.json` + 每端点成功/401/403/409/429/分页/SSE 字节序列。

---

## 8. 性能与效率设计

### 8.1 目标（M0 实测后冻结）

| 指标 | 目标 |
|---|---|
| head 吞吐 | ≥ 0.3.0 的 1.5×；P50 ≤2.5s/仓、P95 ≤6s（2000 文件/100MB 控制仓） |
| head 匹配 CPU | ≤ 0.3.0 的 0.6×；规则单遍 |
| repos/min（1000 仓，4 worker） | ≥ 0.3.0 的 1.5×；首 finding 时间 −40% |
| full-history | 5k 提交 ≤10min；coverage 100%；partial <5%；RSS ≤1GB |
| 验证 | 8 worker ≥30 凭据/min；单次探测 P95 <2s；route 数 = `_candidate_specs` 选中数（不设固定上限）；false INVALID=0 |
| ingest | 10k findings ≤2s；稳态读 ≤2MB/s；DB 写 ≥5000 行/s |
| 面板 | findings 列表 P95 <100ms@100k（<300ms@1M）；summary P95 <60ms；SSE 200 订阅 p99 <500ms |
| 资源 | head RSS ≤512MB；1000 仓峰值 ≤1.5GB；fd ≤256；子进程 ≤ncpu；24h 增长 <5% |
| 无回归 | 22 列中除 5 个验证列外的 17 列逐值一致；API 夹具 100% |

### 8.2 架构级优化（O1–O9）

| # | 优化 | 预期收益 | 复杂度 |
|---|---|---|---|
| O1 | 发现/克隆/扫描有界 channel 流水线；IO 池与 CPU 池分离；fast/slow 车道独立 semaphore | repos/min 1.5–2×；首 finding −40–60%；内存有界 | M |
| O2 | git cache tier 化（head=shallow，history=bare full）；`ls-tree -z`；OID 去重；常驻 `cat-file --batch-command` 双线程 | 重复仓 clone −30–60%；RSS 常数；进程启动≈0 | M |
| O3 | PostgreSQL 组合索引 + 窄列查询；`count(*) FILTER` 单查询；`page/page_size` 用 OFFSET/LIMIT + 覆盖索引（深页可内部 keyset，但输出必须与 OFFSET 一致；不做 runevent 保留期/分区） | 列表 398ms→<100ms；summary 14 RT→1 | M |
| O4 | 规则引擎：18 唯一 pattern 单遍；55 条 `sk-` 按上下文扇出；字节级预筛；行首索引 | 匹配 CPU −55–75%；密集文件 −30–50% | M |
| O5 | 验证连接池 + per-host 令牌桶 + 模型单飞/两档缓存 + `_candidate_specs` 选路/首 VALID 短路 + 证据 UPSERT（**无请求预算/截断**） | 请求 −60–80%；吞吐 1.5–2×；锁等待≈0 | M |
| O6 | Kingfisher 单次调用（0.3.0 语义）+ 流式 JSON + stderr 排空（**不做分块**） | 进程启动 ×1；峰值 <100MB | S |
| O7 | 关键词查询调度：搜索/详情独立 QPS 桶；按 yield 排序；空白冷却；gate 前置 | discovered/min +30–50%；429 <1% | M |
| O8 | SSE：事件序列化一次 + broadcast/ring；慢消费者丢最旧；run 重放走 DB | CPU −30–50%；内存可算 | S |
| O9 | SQLite 状态批量提交（50/批）+ release LTO/strip | 事务数 −50×；吞吐 +10–15% | S |

### 8.3 算法级优化（O10–O14）

| # | 优化 | 预期收益 | 复杂度 |
|---|---|---|---|
| O10 | 分类器短路：字符类/长度 → 重复字符 → 占位词（Aho-Corasick）→ 熵（128 桶）→ 上下文；上下文延迟切片 | CPU −20–35% | S |
| O11 | blob 内容级跨仓去重（OID 命中只重算 `repo_key/path/line/provider/context`；去重键含 repo；同 blob 不同 path/context 必须重算） | 扫描字节 −20–40% | M |
| O12 | 流式导出（边判边写 CSV） | 峰值 RSS −50% | S |
| O13 | 状态库批量 upsert/事务边界 | 写放大 −50% | S |
| O14 | 规则 golden + 差分门禁（72 条 × 样本矩阵） | 防止优化改变候选集合 | S |

### 8.4 明确不做的优化

- head 用 `--filter=blob:none` partial clone（懒取 blob 反而慢一个数量级）。
- 对无字面前缀的泛化 pattern 上 Aho-Corasick（退化为全字符集）。
- 单文件内部再并行正则（2MB 上限下线程开销大于收益）。
- 跳过 context/key-label 校验换速度（改变候选集合）。
- 跨凭据复用验证结论（破坏不误判合同）。
- Kingfisher `--jobs` 超过核数（抢 CPU/带宽）。
- 激进 `git gc`/边扫边删镜像（破坏续跑）。
- `runevent` 提前分区/换 ClickHouse（先修 ingest 读全文件）。

---

## 9. 错误处理与状态机

**run 状态**：`queued → running → (completed | partial | failed | stopped)`；停止中 `stopping`（0.3.0 实际值）。

**仓库状态**：`discovered → scanning → done | failed`（0.3.0 `state.mark_done` 只写 done/failed）；`partial` 是 **run 级**状态（覆盖率不足/shortfall），不写入 `repos.status`；面板按 run 展示 partial。

**target-success**：按 `state.counts()["done"]` 计数；未达标在结束时给 `shortfall`，不伪装完成（D18）。面板的 `_completion_shortfall` 按 `max_repos`（0.3.0 行为），与 CLI 分开定义，M0 夹具分别覆盖。

**重试**：仓库级 `repo_retries` + 退避；`retry_failed` 控制失败仓；Kingfisher 超时只重试一次。

**崩溃恢复**：`scanning → discovered`；未完成 run 标 `failed`；证据 `CHECKING` 复位。

**错误码**（统一 UPPER_SNAKE）：`TOKEN_MISSING`、`API_RATE_LIMITED`、`CLONE_FAILED`、`SCAN_TIMEOUT`、`KINGFISHER_MISSING`、`KINGFISHER_TIMEOUT`、`KINGFISHER_INVALID_JSON`、`DB_BUSY`、`INTERNAL`。

**验证侧**：`CHECKING` 仅探测中；失败回 `PENDING` 并记 attempts；不产生假 `INVALID`。

---

## 10. 安全

| 面 | 措施 |
|---|---|
| Gitee token | `config.toml`（gitignore）/env/面板 Fernet 密文；不进 URL/日志/DB 明文；clone 优先 `http.extraHeader` |
| 面板凭据 | Argon2 PHC（兼容旧哈希）；`secret_key` 派生 Fernet；会话签名 + `auth_sig`；D14 旧会话失效 |
| 绑定 | 容器内 `0.0.0.0`，宿主机只发布 `127.0.0.1`；`allowed_hosts` |
| 认证 | 登录限流；CSRF 双提交；`/api/auth/csrf` 保留；登出清理 |
| 输出 | 列表/详情默认 mask；reveal/`masked=false` 例外需 CSRF + 审计（D20）；CLI 默认明文（D11）+ 警告 |
| 日志 | 统一脱敏；禁止 header/URL token |
| 供应链 | Kingfisher v2.20.0 + 校验和；`cargo audit`；依赖锁定 |
| 扫描伦理 | 仅限授权仓库提示；canary 自检 |

---

## 11. 部署与运维

**产物**：`gitee-key-scan`（CLI）、`gitee-key-scan serve/migrate`（面板）、Kingfisher、git、Node 24（前端）。

**镜像**

| 镜像 | 内容 |
|---|---|
| `api` | debian-slim + git + Rust 二进制 + Kingfisher v2.20.0；无 Python |
| `web` | 不变（Next.js standalone） |
| `postgres` | `postgres:16` + 数据卷 + `pg_isready` |

**配置**：`PANEL_*` 保留；新增 `DATABASE_URL`；`config.toml` 结构保持；CLI 参数保持（删除项除外）。

**数据库**：面板 PostgreSQL 16；`akc-panel migrate` 或显式 `--auto-migrate`；`panel-data/panel.db` 仅作导入源；扫描状态库仍 SQLite。

**健康检查**：`/api/health` 由 Rust 提供；compose 用 curl/二进制探针。

**日志**：tracing（JSON 可选）；`events.jsonl` 为 run 审计事实源。

**Windows**：GNU + 静态 CRT；`taskkill /T /F`；`core.longpaths=true`。

---

## 12. 测试与验收

### 12.1 测试层次

| 层 | 内容 |
|---|---|
| 单元 | 72 条规则/18 pattern/边界、fake filter、candidate policy、HTTP 分类真值表、证据阶梯、quota、路径优先级、mask |
| 规则 golden | 72 条 × 样本矩阵，与 0.3.0 同输入同输出（raw_key/line/provider） |
| 集成 | 本地 git 控制仓库（HEAD/历史植入 key）；head 三种检测；history 单次 |
| Kingfisher 桩 | 正常/超时/非 0/非法 JSON/重复 coverage |
| 契约 | `openapi.json` + 44 端点成功/错误/分页 + 两种 SSE 字节序列（含 `event: ready`、时间含微秒）+ 真实 `events.jsonl` 事件名/payload |
| 验证 | 322/77/63/68 断言；51-route `bedrock-mantle` 无截断；未选中/未探测 route 不参与聚合且不得投影 INVALID；family 上下文 route 集合与 `_candidate_specs` 一致；手动验证/bulk `mode=all`；8 worker 同 cache_key 并发；`unprobed_routes` 落库/API |
| 迁移 | 0.3.0 `panel.db`（348MB / 142k runevent / 4.5k finding）导入；Fernet 解密→重加密 round-trip（含 `appsetting.encrypted=true`）；重跑幂等；整秒/微秒两种时间字节 |
| 扫描 | 同 blob 跨两 repo，O11 后 `repo_key` 不串；head 三检测（shallow/api/Kingfisher HEAD）+ `large_repo_mode builtin/checkout` + fast/deep 预设参数（含 `--history-pages`）+ API 模式 `max_files=250`/`tree.truncated`；`validate.csv` 17 列 golden；`run.error`/summary 中文断言 |
| 差分 | 扫描候选/统计/报告 vs 0.3.0；**22 列中除 5 个验证列（validation_status/validation_method/quota_status/quota_kind/quota_raw）外的 17 列全部逐值比对**；验证列另立 bab5024 基线 |
| 前端 | `npm ci && npm run build` + `tsc --noEmit` + 0.3.0 Playwright（删除入口后）跑 Rust 后端；覆盖手动验证/自定义 endpoint |
| 性能 | 微基准 + 1000 仓队列 + 50 万 finding 面板 + 200 SSE |
| 可靠性 | kill -9 恢复、CHECKING 复位、offset 不丢、partial 不装 completed；`state-*.db` 回填写迁移演练 |

### 12.2 验收标准

- [ ] 无 Python 源码/依赖；镜像无 Python。
- [ ] CLI 7 子命令；`scan --repo` 可用；head 三种检测可用。
- [ ] 72 条规则 golden 一致；候选差异 0（验证列除外）。
- [ ] full-history 单次 Kingfisher 可跑；缺 binary 报错清晰；超时 partial 可恢复。
- [ ] 面板 44 端点契约夹具通过；两种 SSE 字节序列一致（含 ready/整秒/微秒时间）；前端 `npm ci && npm run build` + `tsc --noEmit` + E2E 通过（含手动验证/自定义 endpoint）。
- [ ] 14 组路由、13 张表、迁移/导入演练通过；348MB 旧库导入 + Fernet 重加密 round-trip；旧 SQLite 导入幂等。
- [ ] 验证层 322/77/63/68/307+15 断言；51-route 无截断；手动验证/bulk `all` 可用；`unprobed_routes` 有值；false INVALID=0。
- [ ] 同 blob 跨 repo 去重后 repo 不串；head 三检测 + `large_repo_mode` + fast 预设参数可用；`validate.csv` 17 列与 0.3.0 一致。
- [ ] 性能指标达到 §8.1（M0 冻结后）。
- [ ] kill -9 恢复、断点续跑、`state-*.db` 回填、partial 语义通过。
- [ ] `cargo fmt/clippy/test` 全绿；Compose 起 api+web+postgres 可用。

---

## 13. 实施阶段

| 阶段 | 内容 | 出口标准 |
|---|---|---|
| M0 冻结事实 | 导出 `openapi.json`、72 规则+preset、322 路由目录、API 夹具、性能基线；冻结 PG schema；旧库基线（348MB/142k runevent/4.5k finding）由 0.3.0 生产副本生成并记录体积/行数 | 事实文件入库；基线可复现 |
| M1 骨架 | 新仓库、workspace、core/store/report/CLI、PG 迁移骨架 | `cargo test` 绿；空 run；`migrate` 建库 |
| M2 发现+head | gitee 客户端、keyword 引擎、git tier/cat-file、head 三种检测、pipeline、前端最小删改 | 控制仓端到端；规则 golden；差分达标 |
| M3 history | Kingfisher 单次适配、JSON 流、覆盖率、partial | 桩测试全绿；真 Kingfisher 冒烟 |
| M4 验证 | 目录、probes/quota/model discovery、三轴、证据、worker | 322 断言；不误判；API 契约 |
| M5 面板 | axum、auth/CSRF、14 组 44 端点、PG、ingest、SSE、调度、audit | 44 端点夹具；前端 E2E；迁移演练 |
| M6 联调发布 | 差分、性能、Compose、文档 | 验收清单全绿 |

---

## 14. 风险与对策

| 风险 | 对策 |
|---|---|
| 前端删入口被判“面板变了” | 预先列出最小 diff（§0.4）；只删 D4 下线入口；布局/样式不动；E2E 覆盖 |
| 72 规则/preset 漂移 | M0 冻结 + golden；变更显式升级 |
| Kingfisher 超时不可恢复 | 单次语义 + 取消/partial + 重试一次；不伪造 coverage |
| 322 目录与 Python 漂移 | `catalog.json` 冻结；322/77/63/68/307+15 断言 |
| PG 迁移/重加密失败 | 幂等导入；先演练；失败不阻塞扫描 |
| 证据写入串行 | UPSERT + 短锁 + 唯一约束；并发测试 |
| 性能优化改变语义 | golden/差分门禁；优化逐条 A/B |
| 范围蔓延 | 非目标清单；变更书面确认 |

---

## 15. 决议与开放项

### 15.1 已关闭

| # | 问题 | 决议 |
|---|---|---|
| 1 | 工程落点 | 新建干净仓库（D9） |
| 2 | 面板 DB | PostgreSQL 16 + 迁移/导入（D10） |
| 3 | 明文导出 | 兼容 0.3.0：默认明文 + `--masked`（D11） |
| 4 | `scan --repo` | 保留（D12） |
| 5 | owner/prefix | 删除（D13） |
| 6 | 旧会话 | 不兼容（D14） |
| 7 | 工具链 | GNU + 静态 CRT |
| 8 | Kingfisher 分发 | 镜像内置 v2.20.0 |
| 9 | 错误文案 | `detail` 保持 0.3.0 英文；`run.error`/summary 保持中文；前端 labels 映射 |
| 10 | 内部 schema | 允许重设计（PG 类型/索引） |

### 15.2 剩余开放项（有默认值）

| # | 问题 | 默认 | 确认点 |
|---|---|---|---|
| A | 旧 `panel.db` 是否导入真实数据 | 提供工具，默认不自动导入 | M5 前 |
| B | PG 由 Compose 托管还是外部实例 | Compose 托管 | M5 前 |
| C | 真实 Kingfisher 是否进 CI | 桩进 CI，真机 nightly | M3 前 |

---

## 附录 A：0.3.0 参数处理

**保留**：`--scan-mode head|full-history`、`--head-mode shallow|api`、`--large-repo-mode builtin|checkout`、`--query/--query-file`、星/fork/size/时间/language/topic、`--allow-fork`、`--max-repos`、`--max-repos-per-owner`、`--target-success`、`--max-files`、`--max-file-bytes`、`--include-path/--skip-path/--include-extension/--skip-extension`、`--include-vendor`、`--head-total-bytes`、`--clone-timeout`、`--large-repo-files`、`--kingfisher-*`、`--history-since-commit/since-hours/until/max-commits/pages`、`--validation-timeout/--validation-concurrency`、`--masked/--raw`、`--state-db`、`--out`、`--retry-failed`、`scan --repo/--repos-file`。

**删除**：`--discovery-mode` 非 `keyword` 取值、`--manual-only`、pipeline 内 `--repo`、`--live-widget`、`--live-pages`、`--live-repo-ids`、`--range-id-*`、`--prefix*`/`--per-prefix-pages`/`--prefix-batch`/`--prefix-offset`、`--expand-owners`/`--expand-users`。

## 附录 B：验证公开状态真值表（仅聚合层）

> 仅用于理解聚合结果；实现必须逐行移植 `classify_http_status/classify_all_probe_failures/aggregate_route_evidence/public_status_for`，不得用本表替代分类函数。

| 条件 | 公开状态 |
|---|---|
| 候选判定为确定性假 | `FAKE` |
| 任一 route 认证有效 + 额度可用 | `VALID` |
| 认证有效 + 额度耗尽/零 | `VALID_NO_QUOTA` |
| 有真实 HTTP 证据证明拒绝（401 等） | `INVALID` |
| 无可用证据 / 429/5xx/网络错误 | `PENDING` |
| 403：provider semantics `invalid`（内部 `AUTH_FORBIDDEN`） | `INVALID`（聚合后公开状态） |
| 403：provider semantics `restricted`（内部 `AUTH_VALID+CAPABILITY_RESTRICTED`） | `VALID`（聚合后公开状态） |
| 探测进行中 | `CHECKING` |

## 附录 C：事件名（0.3.0 实测，M0 冻结）

目标事件集（`range_*` 因 D13 删除；`file_*` 在 0.3.0 不存在，不再引入）：

`pipeline_start`、`pipeline_done`、`discovery_error`、`discovery_done`、`repo_discovered`、`repo_detail_error`、`seed_missing`、`repo_scan_start`、`repo_scan_done`、`repo_retry`、`rate_limit_wait`、`finding`。

payload 以 0.3.0 `panel/backend/app/jobs/ingest.py:_apply_progress_event` 读取的字段为准（如 `pipeline_start{max_repos,discovery_mode,scan_mode,history_workers,range_*}`、`repo_scan_done{repo,progressed,error,raw,fake,duration_s}`、`finding{repo,new_fingerprint,...}`、`pipeline_done{repos,raw,fake,...}`）。M0 用真实 `events.jsonl` 夹具冻结字段。

---

*v1.4 已通过架构复检、需求复检、独立终审三份 PASS；SPEC/PLAN 生效，进入并行开发。*
