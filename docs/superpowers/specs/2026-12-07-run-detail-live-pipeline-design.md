# 任务详情页实时扫描流水设计

日期：2026-12-07  
状态：待确认  
范围：扫描任务详情页、run 事件读模型、实时刷新契约  
不改变：扫描语义、22 列 CSV、既有 44 个 API 字段、原始 Key 安全规则

## 1. 目标

把“扫描任务详情”从全局统计页升级为运营视图：

- 主视图是逐仓库实时流水，用户能立即看到当前扫描哪个仓库、处于什么阶段、耗时、命中数、清理结果和下一个仓库。
- 顶部保留全局阶段和总量，用于判断任务是否前进、是否停滞、是否完成。
- 事件日志降为诊断视图，不再承担“看懂任务”的主要职责。
- 刷新历史任务时，页面仍能展示最终逐仓库结果，而不是只有一段不易读的 JSON。

成功标准：

1. 发起扫描后 2 秒内，页面出现首个仓库行或明确的“等待发现”状态。
2. `repo_discovered` 到达后出现仓库行；`repo_scan_start` 到达后变为扫描中；`repo_scan_done` 到达后更新耗时、命中、失败和清理状态。
3. 秒表每秒变化，不依赖 SSE 恰好推送新事件。
4. SSE 断开、页面休眠或事件落后时，页面显示“数据延迟/重连中”，不会把旧数据伪装成实时。
5. 500 仓库任务仍可搜索、筛选、查看当前仓库和最终结果。

## 2. 现状证据

当前页面：

- `panel/frontend/app/(panel)/runs/[id]/page.tsx` 已有全局进度卡、耗时、参数、摘要 JSON、下载和事件时间线。
- `panel/frontend/components/runs/live-console.tsx` 已消费 `repo_discovered`、`repo_scan_start`、`repo_scan_done` 等事件，但只显示事件流水，没有形成逐仓库状态表。
- `RunProgress` 已包含 `current_repo`、`discovered`、`started`、`completed`、`failed`、`survivors`、`validation_*` 等聚合字段，但没有逐仓库结果。
- 真实 run `e3c0dbb08ecb7d50959dac9086e1eb67` 已完成 500/500，`events` 中单个仓库已有 `repo_discovered`（仓库、来源、stars、forks、创建时间）、`repo_scan_start`（branch）、`repo_scan_done`（raw、fake、survivors、error、duration_s、progressed）。
- 目前缺少稳定的仓库级读模型，也缺少清理成功/失败、文件数、跳过原因和心跳/停滞字段。
- `WATCH_INTERVAL` 为 50ms，watcher 每 tick 读取 `events.jsonl`；但 `run.progress` 只在有事件变化时发布。前端 `LiveDuration` 有本地 1 秒计时，仍需要页面级心跳和滞后判断来覆盖断流、休眠和状态不一致。

## 3. 方案比较

### A. 纯前端从事件流折叠仓库行

优点：不改后端，见效快。  
缺点：历史任务要加载大量事件；分页、过滤、断点恢复和测试逻辑会散落在页面；清理和跳过语义仍缺失。适合临时诊断，不适合作为生产主视图。

### B. 后端 run-repository 读模型 + SSE 增量（推荐）

后端把 `runevent` 中的仓库事件折叠成按 run 的仓库快照，提供分页/过滤/断点查询；SSE 继续推送原始事件，前端用事件序列号增量更新行。  
优点：历史任务和实时任务共用一套语义；搜索/筛选/导出可测试；不改扫描主流程；可逐步补齐事件字段。  
代价：需要新增一个只读 API 和事件折叠逻辑，但不新增扫描事务表。

### C. 新增每仓库持久化表

优点：查询最强，适合未来上千仓库和复杂审计。  
缺点：迁移、写入事务和清理成本更高，当前 500 仓库规模不值得先引入。

推荐 B。保留原始事件时间线作为审计真源，仓库快照只是可重建读模型。

## 4. 页面结构

### 4.1 顶部任务头

固定显示：

- 任务 ID、状态、HEAD/完整历史、发现来源、创建/开始/结束时间。
- 总耗时、最近事件时间、当前阶段、PID/退出码。
- 停止、重试、删除、下载、刷新。

### 4.2 阶段轨道

五段状态：

1. 发现：查询数、已跑查询、请求、命中、门槛过滤、错误。
2. 排队：已发现、待扫描、扫描中、并发数。
3. 扫描：已完成、失败、当前仓库、当前分支、当前耗时。
4. 清理：已删除、删除中、失败、残留告警。
5. 验证与收尾：待验证、验证中、完成、有效/无效、报告生成。

每段显示计数和最近更新时间；超过设定时间无新事件时显示“可能停滞”，而不是继续显示绿色实时徽标。

### 4.3 主视图：逐仓库实时流水

默认 Tab，表格/卡片混合：

| 列 | 内容 |
|---|---|
| 状态 | 已发现、排队、扫描中、完成、失败、跳过、已清理 |
| 仓库 | `owner/repo`、web 链接、repo_id |
| 来源 | 关键词/发现查询/时间窗口/星星门槛 |
| 元数据 | 创建时间、stars、forks、默认分支 |
| 当前阶段 | README、文件枚举、HEAD、历史、验证、清理 |
| 耗时 | 单仓耗时，扫描中每秒增长 |
| 结果 | 原始候选、假 Key、存活 Key、唯一 Key |
| 清理 | 已删除/删除中/失败/残留 |
| 错误 | 失败原因、重试次数、最近错误 |

交互：

- 当前扫描行置顶并高亮；“跟随当前”可暂停/恢复。
- 搜索仓库名、来源关键词、错误；按状态/来源/结果筛选。
- 行展开显示该仓库的阶段时间线、finding 摘要和错误详情。
- 完成后自动切换为“最终仓库结果”，保留相同筛选。
- 支持导出当前筛选的仓库扫描结果。

### 4.4 次要区域

- 右侧/下方摘要：总量、当前阶段、最近 10 个事件。
- `事件诊断` Tab：保留现有原始事件和 payload 展开。
- `结果摘要`：把 report.json 的常用字段结构化显示，原始 JSON 放高级折叠区。
- `参数`、`下载`：保留，但参数按“目标/发现/扫描/验证/清理”分组。

## 5. 数据契约

### 5.1 不改变既有契约

现有 run 字段和 44 个 API 字段保持不变。新增字段全部可选，旧前端可忽略。

### 5.2 事件可选补齐

`repo_discovered` 建议补充：

- `discovery_query`
- `language`
- `default_branch`
- `html_url`

`repo_scan_start` 建议补充：

- `scan_scope`（head/history）
- `worker`
- `queued_at`

`repo_scan_done` 建议补充：

- `files_scanned`
- `bytes_scanned`
- `skip_reason`
- `cleanup_state`（done/pending/failed）
- `cleanup_ms`
- `retry_count`

新增可选事件：

- `repo_cleanup_done`：`repo`、`cache_kind`、`duration_ms`、`residual`
- `repo_cleanup_failed`：`repo`、`error`、`residual`
- `run_heartbeat`：低频（建议 1 秒）携带 `last_event_at`、`current_repo`、`elapsed_s`、`queue_depth`，只用于在线状态和停滞判断，不替代真实业务事件。

### 5.3 新增只读 API

`GET /api/runs/{run_id}/repositories`

查询参数：

- `state`：all/discovered/queued/scanning/done/failed/skipped
- `query`：仓库名或来源关键词
- `page`、`page_size`
- `after_seq`：用于增量同步

返回项至少包括：

- `repo`、`repo_id`、`web_url`
- `status`、`stage`
- `source`、`discovery_query`
- `created_at`、`stars`、`forks`、`branch`
- `discovered_at`、`started_at`、`finished_at`、`duration_s`
- `raw`、`fake`、`survivors`、`unique`
- `error`、`skip_reason`、`cleanup_state`
- `last_event_seq`

数据由 `runevent` 可重建折叠，不将该表作为唯一真源。分页大小沿用现有 API 上限并增加 500 行的稳定排序。

### 5.4 实时同步

1. 页面先请求 run + 第一页仓库快照。
2. SSE 收到仓库事件后按 `repo` 更新单行，按 `last_event_seq` 去重。
3. 每秒本地递增当前仓库/总耗时；同时显示服务端最近事件时间。
4. 无事件超过 14 秒且任务仍 active，显示“事件流可能停滞”，继续尝试重连并定时拉取快照。
5. 页面重新可见或浏览器恢复在线时，以快照 + `after_seq` 补拉，不丢行动。

## 6. 验收标准

- 单元：事件折叠对乱序、重复、缺失 scan_start、失败、清理事件有确定结果。
- API：分页、状态筛选、after_seq、404、权限和空 run。
- 前端：秒表在无新 SSE 时仍每秒变化；断流显示滞后；重连不重复行。
- 真实 run：从面板启动关键词扫描，首个仓库 2 秒内出现，逐行状态变化与 `events.jsonl` 一致。
- 500 仓：最终仓库行数与 `pipeline_done.repos`、report.json、run.progress 一致；页面可筛选且不卡死。
- 清理：单仓完成后行内出现清理状态；任务末尾无残留时显示已清理；失败时显示残留告警。
- 安全：页面和导出均不出现原始 Key、Gitee token 或加密密钥；finding 只显示掩码。

## 7. 非目标

- 不在本设计里重写扫描器或改变并发模型。
- 不把事件日志做成人可读审计替代品；原始事件仍可展开。
- 不在前端持久化完整 500 仓事件历史。
- 不改变现有 22 列 CSV 和既有 API 字段。
