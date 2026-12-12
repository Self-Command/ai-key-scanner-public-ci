# 关键词引擎对照修复设计

状态：设计审计通过，实施 diff 复核通过（APPROVE）；核心调度修复已实施，反馈差分链仍按阶段推进  
目标仓库：`ai-key-scanner-rust`  
基线：Python `ai-key-scanner`，Rust 当前生产代码  
范围：关键词状态持久化、查询排序、面板统计回写、发现层性能可观测性

## 0. 审计与实施记录

2026-12-09 子 agent 对设计和实施 diff 均返回 `APPROVE`。本轮已落地的代码范围：

- 共享 `keyword-head-engine.json` / `keyword-history-engine.json` 路径由面板生成，
  经受管参数 `--keyword-stats` 传入 CLI，并使用
  `KeywordEngine::load -> Discoverer::with_engine` 真正加载。
- 运行期同时写共享状态和 `out/keyword-engine.json` 任务快照；共享写入使用
  跨进程文件锁、唯一临时文件和原子 rename。
- 共享 JSON 损坏时隔离为 `.corrupt-<timestamp>`，再回退任务快照或空状态。
- `coverage_pending` 改为词级 pending；新增
  `coverage_pending_clusters()`，target-first 的 cluster bootstrap 不再冒充
  1073 词已覆盖。
- `coverage_first` 的补覆盖批次改为逐 query 覆盖，1073 个内置词可获得完整
  首轮机会。
- 任意新加入/补词 query 在插入时直接进入 `probe_due`，不依赖调用方第二次
  标记；cluster 的 fair lane 可以从全部 variant 中轮转，而不只在前三个
  `active_variants` 中打转。
- 旧 context 的 lifetime `low_quality` 不再直接封锁新 context 的覆盖资格；
  low-quality 只触发 cooldown，冷却后仍可参与公平轮转。面板在下一次启动扫描
  前会把较新的 run 快照提升到共享文件，修复“共享写失败后旧文件压过新快照”。
- 面板在 run 结束时将 `keyword-engine.json` 的逐词统计幂等 upsert 到
  `keywordstat`，重复 watcher 不会产生重复行。

尚未完成、不得声称已完成的项：scan/validation 的完整反馈差分与迟到重放、
`feedback_runs` 持久化、严格 prefilter 自适应。它们不影响本轮“首轮覆盖、
公平轮转、共享状态、统计可见性”的正确性，但会影响下一阶段按有效 Key 质量
排序的精度。

## 1. 结论

当前 Rust 关键词引擎不是“参数没调好”，而是和 Python 基线存在五个结构性差异：

1. Python 使用跨任务共享的关键词状态文件，Rust 使用每个任务自己的
   `out/keyword-engine.json`，导致每个任务都从零开始学习。
2. Python 启动时会用历史 `scans/survivors/valid` 对高产出词做
   `_measured_ranking()` 和 `_promote_dense_queries()`；Rust 没有对应启动排序。
3. Python 面板把 `keyword-engine.json` 的逐词统计写入 `keywordstat`；Rust
   只有任务汇总，`keywordstat` 没有实时写入路径，因此面板关键词统计为空。
4. Rust `Discoverer::new()` 会直接构造全新的 `KeywordEngine`；即使把
   `state_path` 指向共享文件，也不会调用 `KeywordEngine::load()/with_engine()`，
   所以跨任务状态仍然不会被读取。
5. Rust 的 scan/validation outcome 没有回写到 engine；`record_scan()`、
   `record_outcome()`、`record_validation()` 只有定义，measured ranking 缺少
   `scans/survivors/valid` 数据来源。

这三个问题会直接造成：

- 高产出词无法跨任务保留优先级；
- 低产出/高重复词反复被调度；
- 新任务重复请求相同候选，发现层变慢；
- 面板无法按 query 解释命中率和 fake/invalid 分布。
- 即使增加共享路径，不补加载链和反馈链仍然无法从历史学习。

目标优先停止本身不是 bug：`dcb0` 达到 500 仓时只覆盖 53 个 query，
`2f53` 达到 20 仓时只覆盖 56 个 query；这是 `target_first` 策略的结果。
若要“全部词都走一遍”，必须显式使用 coverage 模式，不能把目标停止当成覆盖完成。

## 2. 生产证据

### 2.1 任务漏斗

| run | 状态 | 完成/目标 | raw | fake | valid | invalid/forbidden | discovery |
|---|---|---:|---:|---:|---:|---:|---:|
| `dcb0b643` | partial | 500/500 | 69 | 17 | 4 | 39 | 9151s |
| `2f53fe41` | partial | 20/20 | 3 | 2 | 0 | 1 | 5347s |
| `3ce195f3` | running | 15/500 | 1 | 0 | 0 | 1 | 2102s |
| `a7423d04` | stopped | 44/500 | 3 | 0 | 0 | 2 | 1596s |

`dcb0b643` 的漏斗为：

`69 raw -> 17 fake -> 44 candidate -> 4 valid`

- raw -> valid：`5.8%`
- candidate -> valid：`9.1%`
- 20 仓任务：`3 raw -> 2 fake -> 1 candidate -> 0 valid`

低 Key 命中率不全是关键词问题：Moonshot 在 `dcb0` 有 17 条 invalid，
DeepSeek 为 1 valid / 8 invalid，Z.ai 为 3 valid。需要同时查看 provider
响应、fake 分类和验证预算，不能通过增加关键词掩盖真实无效 Key。

### 2.2 发现速度

`2f53fe41`（20 仓，30 天）发现阶段：

- `hits=9912`
- `gated=7712`（77.8%）
- `duplicates=511`
- `detail_errors=215`
- `waits=18155`
- 累计等待 `15939s`
- 实际发现耗时 `5347s`
- 9460 次发现请求，56 个 query

8a441a 只扫 1 仓也用了 180 次发现请求和约 87 秒。主要成本是候选的详情请求、
年龄/relevance gate、owner cap 和 Gitee 限速等待，不只是 query 循环。

### 2.3 引擎统计

`keywordstat` 当前 0 行；`run_metrics` 当前也没有对应行。  
但 `scanrun.summary_json.keyword_engine` 已经有汇总，例如 `dcb0`：

- `queries=1073`
- `seen_queries=53`
- `context_unseen=1020`
- `clusters_total=195`
- `clusters_attempted=54`
- `clusters_cold_remaining=141`
- `total_runs=53`
- `total_hits=597`（这里是新仓库产出，不是搜索页命中）

所以面板“关键词引擎”页不能显示逐词统计，不是因为没有运行，而是没有写入
`keywordstat`。

## 3. Python 与 Rust 的差异

| 环节 | Python 基线 | Rust 现状 |
|---|---|---|
| 状态文件 | `state_dir/keyword-{head|history}-engine.json`，跨任务共享 | `out_dir/keyword-engine.json`，每任务一份 |
| 跨任务学习 | `_load()` 恢复全部 `QueryStat` | 新任务加载不到上一次的统计 |
| 高产出排序 | `_measured_ranking()` + `_promote_dense_queries()` | 只有 custom priority；未执行同等的 measured ranking |
| 静态高产出冷启动 | `GITEE_TOP_YIELD_QUERIES` 放到查询池头部 | 常量存在，但启动 `from_state()` 未使用 |
| 面板逐词统计 | `ingest_keyword_engine()` 写入 `keywordstat` | `keywordstat` 无实时写入路径 |
| 目标停止 | 目标优先，但也有覆盖模式 | `target_first` 为默认；目标达到即停止 |

代码位置：

- Python 共享路径：`panel/backend/app/config.py:126`
- Python 参数传递：`panel/backend/app/jobs/commands.py:397`
- Python 逐词入库：`panel/backend/app/jobs/ingest.py:1480`
- Python 密集排序：`src/gitee_key_scan/keyword_engine.py:584`、`:634`
- Rust 每任务状态：`crates/akc-cli/src/pipeline.rs:928`
- Rust 引擎初始化：`crates/akc-discover/src/engine.rs:786`
- Rust 静态高产出常量：`crates/akc-discover/src/query.rs:297`
- Rust 面板逐词 API：`crates/akc-panel/src/keywords.rs:454`

## 4. 修复设计

### 4.1 P0：共享状态必须同时修“路径”和“加载链”

新增一个面板级路径生成器：

```text
Gitee head:        <state_dir>/keyword-head-engine.json
Gitee full-history:<state_dir>/keyword-history-engine.json
```

关键修正：不能只把 `state_path` 指向共享文件。当前
`run_keyword_discovery()` 通过 `Discoverer::new()` 构造一个全新的
`KeywordEngine`，即使配置了路径也不会读取历史状态。必须显式改成：

```text
shared = config.keyword_stats_path
if shared exists and parses:
    engine = KeywordEngine::load(config.engine, shared)
else if shared exists and is corrupt:
    quarantine shared; try snapshot; else engine = KeywordEngine::new(config.engine)
else:
    try snapshot; else engine = KeywordEngine::new(config.engine)
discoverer = Discoverer::with_engine(search, discovery_config, engine)
```

对应代码路径：`crates/akc-cli/src/pipeline.rs` 的 discovery 构造、
`crates/akc-discover/src/lib.rs` 的 `Discoverer::new/with_engine`、
`crates/akc-discover/src/engine.rs` 的 `KeywordEngine::load`。

路径和参数链：

1. `PanelConfig` 按 scan mode 生成共享路径，路径不来自前端。
2. `build_scan_command()` 作为受管参数传 `--keyword-stats <path>`。
3. Rust CLI 新增 `--keyword-stats`，写入 `RunParams.keyword_stats_path`。
4. `PipelineConfig` 保存共享路径；`run_keyword_discovery()` 用
   `KeywordEngine::load` 加载，再通过 `Discoverer::with_engine()` 注入。
5. 共享路径保存 canonical 状态；任务结束另写
   `out/keyword-engine.json` 快照，供 `/api/keywords/live` 和审计读取。
6. 首次迁移时，若共享路径不存在，可从最近一个成功任务的快照复制；
   迁移必须幂等。

head 和 history 必须分开，不能互相污染。RunWatcher 不能只拿 `out_dir`；
它还需要拿到共享路径（或从 `PanelConfig.state_dir + scan_mode` 推导）。

### 4.2 P0：上下文绑定的 measured ranking

Python 的 `_measured_ranking()` 和 `_promote_dense_queries()` 确实存在，
Rust 的 `from_state()` 没有等价逻辑。不能只把 measured 词塞进一个永久
`priority` 列表，否则公平性会被绕过，也会把旧筛选条件下的命中率带到新上下文。

增加当前上下文的统计字段，或在 `QueryContextStat` 中增加等价字段：

```text
scans, survivors, validated, valid, high_value
```

`set_context_signature()` 切换上下文时同时清空这些当前上下文统计。
`measured_ranking()` 只在当前 context 有足够样本时使用它；首次运行或刚切换
筛选条件时只使用 `GITEE_TOP_YIELD_QUERIES` 冷启动，绝不使用旧上下文命中率。

公式沿用 Python：

```text
if context.scans < 4 or context.survivors <= 0: skip
density = context.survivors / context.scans
corroborated = density                         if density <= 1
             = 1 + sqrt(density - 1)           otherwise
if context.valid > 0:
    corroborated = 10 + corroborated + min(1.0 * context.valid, 10.0)
sort by (corroborated, context.survivors, query) descending
```

然后：

```text
ranked = dedupe(measured + GITEE_TOP_YIELD_QUERIES)
pool = custom + existing(ranked) + missing(ranked) + rest
priority = custom + ranked
```

`next_cluster_batch()` 的 `cluster_is_priority()` 和
`select_variant_for_cluster()` 必须读取 promoted priority，否则排序没有效果。

当前 pipeline 在 `from_state()`/引擎加载之后才调用
`set_context_signature()`。必须明确顺序：

1. 先设定当前 context signature；
2. `set_context_signature()` 清空旧 context 统计；
3. 在同一次调用内执行 `rebuild_priority_for_current_context()`；
4. 只有之后才允许 `next_batch()`。

不能只在 `from_state()` 计算 priority，否则 context 切换后旧 priority 会泄漏。
如果 signature 未变化，保留已加载的 priority；如果变化，必须重建。

### 4.3 P0：给 promoted priority 定 bounded 配额

priority 只影响“先试谁”，不能长期占满批次。建议：

1. 普通轮次中，cold lane 最多 `ceil(size * cold_ratio)` 个槽；
   其中最多 `ceil(cold_slots * 0.67)` 个槽给 custom/promoted 词。
2. exploit lane 中，promoted 词最多占 `ceil(remaining * 0.25)` 个槽。
3. 达到 `fair_window_rounds` 的低产出/未尝试词优先获得 fair slot，
   即使它不是 promoted。
4. `repeat_gap_rounds`、`max_cluster_share`、`max_provider_share` 仍然生效；
   promoted 不能突破这些约束。
5. 每个批次每个 query 最多出现一次。

这样高命中词有温和加权，低命中词仍有最低尝试机会。

### 4.4 P0：词级覆盖，不再把 cluster 覆盖当 query 覆盖

当前 `coverage_pending()` 在 cluster 模式下统计的是 cluster 数，而 cold
选择只覆盖 cluster representative。1073 个 query 不能因此被声称“首轮覆盖”。

新增两个不同指标：

```text
coverage_pending_clusters()
coverage_pending_queries()
```

`coverage_pending_clusters()` 用于 `target_first`：`bootstrap_coverage`
只做 cluster 级 cold coverage，不做 1073 个 query 的完整首轮。

`coverage_pending_queries()` 统计当前 enabled、未因错误失败的 query；
每个 query/variant 至少获得一次 cold/coverage 尝试。它只在
`coverage_first` 的 discovery-only 阶段成为完成条件，不能拿来给
`target_first` 冒充“已覆盖全部词”。

保留两种既有模式：

- `target_first`：到达 `target_success` 或 `max_repos` 后停止；`bootstrap_coverage`
  仍只受 cluster/cold quota 约束，不能先做大规模词级 pass。
- `coverage_first`：目标发现阶段结束后只做有界 discovery-only，使用
  `coverage_budget_queries` 和 `coverage_pages_per_query`，不再拉仓库详情；
  其完成条件是 `coverage_pending_queries()==0`，终止原因必须和
  `target_reached`/`max_repos_reached` 分开。

不新增第三个未实现的 `post_target_coverage` 枚举；如以后需要独立模式，必须
同时补 enum、parser、面板配置和测试。

### 4.5 P0：补词 probe 成为正式路径

新增 `probe_queue` 或等价状态：

1. `add_queries_with_generation()` 新加入的词同时进入 query 池和 probe 队列，
   不能只追加到池尾。
2. 每个新词在目标尚未达到时至少获得一次有界 probe（受
   `coverage_pages_per_query` 和批次上限约束）。
3. `coverage_first` 下，probe 未完成的词计入 `coverage_pending_queries()`。
4. `target_first` 下，目标已达到则不再 probe，避免目标后继续消耗详情请求。
5. probe 失败、过滤、重复不计为成功覆盖；错误词按现有 `error_limit` 隔离。

### 4.6 P0：scan 与 validation 反馈链

Rust 的 `record_scan()`、`record_outcome()`、`record_validation()` 当前只有定义，
生产 pipeline 只调用 `record_run()`。如果只补 valid 回写，measured ranking
使用的 `scans/survivors` 仍会一直是 0，所有 query 都会在
`scans < 4 or survivors <= 0` 被跳过，valid 权重也失效。

使用两个“完整快照”sidecar，而不是并发 append 多个事件：

```text
keyword-scan-feedback.json
keyword-validation-feedback.json
```

scan 快照由 pipeline 内的单 writer coordinator 生成，字段按唯一
`(repo_key, query)` 存储：

```text
run_id,
scans: {
  "<repo_key>|\\0<query>": {
    context_signature, context_epoch,
    survivors, raw, fake, scan_status
  }
}
```

validation 快照由 validation worker 的单 writer coordinator 生成，字段按唯一
`finding_id` 存储：

```text
run_id,
validations: {
  "<finding_id>": {
    context_signature, context_epoch,
    query, status, valid, high_value, checked_at
  }
}
```

完整快照允许覆盖和迟到更新，不需要在每个 finding 上保存 event seq。scan
worker 并发时，由 pipeline `FeedbackSink`（单 channel writer）聚合 map 后原子
写文件；validation worker 同理。单个 writer 保证同一 sidecar 不丢更新。

`EngineState` 增加持久化的 per-run applied 聚合：

```text
feedback_runs: {
  run_id: {
    by_context: {
      "<signature>|<epoch>": {
        scan_by_query: { query: {scans, survivors, raw, fake} },
        validation_by_query: { query: {validated, valid, high_value} }
      }
    }
  }
}
```

该字段 `#[serde(default)]`，旧状态文件缺失时为空。replay 在同一把共享状态锁下
执行：

1. 读取 scan/validation 两个完整快照；
2. 按每条记录自己的 `context_signature/context_epoch` 聚合成
   `new_by_context`；同一个 run 可以产生多个 context 桶；
3. 用 `feedback_runs[run_id].by_context` 的旧桶计算每个 context 的 delta；
4. 对 lifetime `QueryStat` 始终应用 delta；只有与当前 shared context 完全
   匹配的桶才更新当前 `QueryContextStat`，旧 context 的 delta 只进 lifetime；
5. 最后用同一个事务/原子写同时替换 `feedback_runs[run_id]` 和写入引擎状态。

因此同一 finding 重新验证时，新快照的 `valid/high_value` 会通过差分替换旧值；
同一 `(repo_key, query)` 重试也只会生成同一 map key，不会重复 `scans`。
同一个 run 内发生 window widening 时，旧/新 context 的 scan 记录仍能分别归属。

`feedback_runs` 只保留最近 100 个已提交 run（或 30 天）的 applied 聚合；
prune 必须在 keywordstat upsert 成功之后进行，旧 run 的展示数据仍在
`keywordstat` 中。

late validation 的落点必须明确为 panel 内的
`KeywordFeedbackCoordinator`：

1. coordinator 持有 shared path、跨进程锁和 run-id 快照目录；
2. validation worker 每次完成 finding 验证后写 validation 快照，然后调用
   `coordinator.apply_run(run_id)`；
3. `RunWatcher::finish()` 只负责调用一次 `apply_run(run_id)` 来提交 scan 快照；
4. coordinator 不依赖 RunWatcher 继续存在，进程生命周期内可处理迟到反馈；
5. apply 完成后再执行 keywordstat upsert；失败只回退本次快照，保留旧聚合。

状态统计规则：

- `scans += 1`：一个唯一 repo/query 扫描完成。
- `survivors += n`：该扫描产生的 survivor 数。
- `validated += 1`：同一 finding 只计一次。
- `valid += 1`：`VALID` 或允许的 `VALID_LIMITED`。
- `high_value += 1`：有效且有可用额度证据。
- 重新验证同一 finding：按 finding id 覆盖旧结果。
- `keywordstat` schema 不新增 repo_key/finding_id；幂等 applied 聚合存在
  `EngineState.feedback_runs`，因为 keywordstat 只是展示投影。

没有这条链，measured ranking 不能使用 `scans/survivors/valid`，不能声称已对齐
Python。

### 4.7 P0：状态损坏、写入失败、并发

`EngineState::load()` 不能把损坏 JSON 直接导致整任务失败。状态机：

优先级固定为：共享文件有效 > 共享文件损坏时隔离 > 最新任务快照 > 空状态。

1. 共享文件不存在：优先使用最近一次任务快照，否则使用新状态。
2. 共享文件 JSON 损坏：先原子重命名为
   `keyword-{mode}-engine.json.corrupt-{timestamp}`，再尝试任务快照；没有快照
   才使用空状态。记录 `state_quarantined`，并设置 `shared_write_allowed=true`
   以便本次结束后写回 healed 状态。
3. 共享文件存在但不可读（权限/I/O）：不得尝试覆盖；使用任务快照或空状态，
   记录 `state_read_only`，本次 `shared_write_allowed=false`，只写任务快照。
4. 任务快照也损坏：保留两个原文件，使用空状态并记录
   `snapshot_quarantined`。
5. 任务结束保存失败：记录 warning，任务继续；如果共享路径不可写，本次只写
   任务快照，不让 finding/validation 失败。
6. `.tmp` 文件名加入 pid + 纳秒，且写共享状态时使用跨进程锁；只依赖面板
   launcher 限制不够，CLI 直连也必须安全。

### 4.8 P1：发现性能

正确性通过后再做：

1. query 级去重后才拉详情；同一 `full_name` 不重复请求。
2. 有 `last_push_at` 且明显超窗时使用 strict prefilter 跳过详情；缺失时保留
   shadow，避免误杀。
3. 把 `waits/rate_limit_wait_seconds/detail_errors/duplicates/gated` 写入
   canonical run metrics。
4. 不先盲目提高并发；当前 18155 次等待说明限速器吸收了并发，先减少无效详情。

### 4.9 配置项与默认值

不新增“exploit/explore 双旋钮”，避免用户把 `explore_ratio`、`cold_ratio`、
`fair_ratio` 三个参数调成互相冲突。实际语义固定为：

```text
batch = cold lane + fair lane + exploit lane
cold lane  = ceil(batch_size * cold_ratio)       # bootstrap 时临时占满整批
fair lane  = floor(remaining * fair_ratio)
exploit    = remaining
```

默认值：

| 配置 | 默认值 | 说明 |
|---|---:|---|
| `batch_size` | 8 | 每批 query 数，保持现有搜索并发和限速 |
| `cold_ratio` | 0.50 | 正常轮次最多一半给当前上下文未见词/簇 |
| `fair_ratio` | 0.50 | 剩余槽中一半给公平债务，实际约 25% 总量 |
| `explore_ratio` | 0.30 | 仅保留旧文件兼容，新调度不使用 |
| `bootstrap_coverage` | true | 目标未达成时先做有界 cluster 首轮 |
| `coverage_mode` | `target_first` | 到达 500 仓立即停，不隐式转无限覆盖 |
| `fair_window_rounds` | 0 | 自动推导；约 `max(8, clusters/公平槽*1.25)` |
| `repeat_gap_rounds` | 2 | 单 query 两轮内不重复 |
| `barren_rounds` | 3 | 连续 3 次零新仓库才进入 soft cooldown |
| `cooldown_rounds` | 8 | 冷却后重新获得公平轮转机会 |
| `prior_alpha` | 1.0 | 成功率先验成功数 |
| `prior_beta` | 5.0 | 成功率先验失败数，先生验约 16.7% |
| `error_limit` | 3 | 搜索错误不记零命中；连续错误后隔离 |
| `error_rest_rounds` | 2 | 单次错误后的短暂避让 |
| `coverage_budget_queries` | 1500 | 覆盖 1073 个内置词并留补词余量 |
| `coverage_pages_per_query` | 1 | 覆盖轮只做 bounded search，不拉详情 |
| `prefilter_mode` | `shadow` | 先观测年龄误杀率，正确性稳定后再 strict |

`target_first` 和 `coverage_first` 必须分开：

- `target_first`：达到 success/max_repos 立即停止；bootstrap 只做 cluster
  级首轮，不承诺 1073 词全覆盖。
- `coverage_first`：目标阶段结束后只做搜索、不拉详情，完成条件是
  `coverage_pending_queries()==0`，终止原因单独记录。

### 4.10 为什么这套算法足够实用

1. **不做昂贵全排列**：首轮以 cluster 控制 provider 偏置，只有显式
   `coverage_first` 才做 1073 词逐词覆盖。
2. **高命中只温和加权**：exploit 使用 Beta 后验
   `p=(success+alpha)/(observed+alpha+beta)`，并以平均新仓库数做小幅 tie-break；
   不把命中率放大成永久优先级。
3. **低命中不会饿死**：公平债务按“距上次尝试的轮次”排序，达到公平窗口的
   簇/变体先于 exploit；cooldown 到期后清零最近窗口，重新参与。
4. **补词是一等公民**：新词插入即 `probe_due`，无需等下一轮补词或重启；
   公平 lane 从全部 variant 中选，而不是只在前三个活跃拼写中选。
5. **上下文变化可解释**：筛选签名变化会清空当前 context 的 attempts /
   successes / cooldown，保留 lifetime 计数；旧时间窗、star/fork、相关性策略
   的命中率不会直接给新条件排序。
6. **可验证**：每个词都有 `coverage`、`last_attempt_round`、`attempts`；
   断言“首轮 pending=0”“最大公平间隔不超过窗口”“每个变体至少一次”均可直接
   写成单测，不依赖线上抽样。

## 5. 失败与恢复

- 共享状态读失败：任务继续运行；先尝试任务快照，再使用空状态，并在 run event
  记录 `state_read_only`，本次禁止覆盖无法读取的共享文件。
- 状态文件损坏：共享文件先重命名为
  `keyword-{mode}-engine.json.corrupt-{timestamp}`，再尝试任务快照，最后才使用
  空状态；不覆盖原损坏文件，后续由面板显示隔离事件。
- 共享状态写失败：只记录 warning，任务继续；本次快照仍写入
  `out/keyword-engine.json`，不把 finding/validation 判失败。
- head/history 同时运行：两条共享路径独立；同模式并发由 launcher 拒绝，
  同时共享状态使用跨进程锁和唯一临时文件，CLI 直连也要安全。
- RunWatcher 必须由构造上下文拿到共享路径，不能只依赖 `out_dir`。
- 面板 ingest 失败：任务结果正常保存，`keywordstat` 可重试回填；不能影响 finding
  和 validation 持久化。
- 重复 ingest：先用完整快照聚合与 `feedback_runs` 差分，再按
  `(run_id, query)` 做 keywordstat 幂等 upsert；同一 finding 的验证通过
  finding id 覆盖，后一次结果通过 delta 替换前一次。

## 6. 测试与验收

### 单元测试

- 状态路径：head 与 history 不同；两次 Engine 重建必须能读到同一共享路径。
- 加载链：`Discoverer::new` 不应是共享状态路径的唯一构造方式；
  `KeywordEngine::load -> Discoverer::with_engine` 必须被测试。
- `measured_ranking()`：空统计、scans<4、valid 优先、极端 survivors、
  当前 context 与 lifetime 统计隔离。
- scan feedback：单仓扫描后 `context.scans/survivors` 增量正确；同一 repo/query
  重放不会重复计数。
- feedback writer：多个 scan worker 并发写同一 run 时由单 writer 聚合且不丢
  记录；完整快照原子写没有 torn JSON。
- promoted priority：只占 bounded slot；低产出词在 fair window 内仍有机会；
  不突破 cluster/provider share。
- word-level coverage：1073 个 enabled query 每个至少一次；
  cluster-only 覆盖不能把 query 覆盖标记为完成。
- 补词 probe：新补词在 target pending 时至少一次 probe；target_first 已停止后
  不再发请求。
- `keywordstat` upsert：重复 watcher、终态 ingest、验证反馈重试后
  `(run_id, query)` 仍只有一行；只映射 schema 支持的字段。
- validation sidecar：同一 finding 重试/晚到/覆盖结果只计一次；不同 finding
  计入不同验证次数。
- 目标语义：`target_success`、`max_repos`、`coverage_first` 的终止原因分开。

### 集成测试

- 连续两次同模式 discovery：第二次必须读到第一次的 query stats。
- 两次任务使用不同 run_id，但共享状态一致；head/history 不串数据。
- 任务结束后 `/api/keywords?run_id=...` 返回非空逐词统计；Python `top`
  可选兼容，`stats` 为权威。
- 当前 context 筛选条件变化后，旧 context 的 survivors/valid 不参与新 context
  的 measured ranking；同一 query 在新 context 重新获得公平尝试。
- 同一 run 内发生 window widening/context 变化时，旧 context 的 scan/validation
  只更新 lifetime，不进入新 context；新 context 自己的记录正确进入新桶。
- 高命中 + 大量低命中：高命中词有温和加权，低命中词不被饿死。
- 补词插入、目标提前达成、coverage 是否执行分别断言；目标后不再拉详情。
- 同模式并发：launcher 拒绝第二个任务；直接 CLI 并发写共享文件不产生 torn JSON。
- 跨进程恢复：写入共享文件后重新构造 Engine，状态和 `context_epoch` 正确恢复。
- target_first + bootstrap_coverage：只执行受限 cluster cold pass，不触发
  word-level 全量覆盖；coverage_first 才把 query pending 归零。
- 任务 watcher 已经结束后，validation worker 的迟到反馈仍会被 replay 并生效。
- `set_context_signature()` 之后 priority 重新计算；旧 context 的 priority 不参与
  新 context 的首轮。
- 详情失败、搜索错误、过滤命中、状态损坏、ingest 重试均不导致整任务 failed；
  搜索错误不能被记成零命中并触发 cooldown。

### 生产小样本验收

使用 20 仓、全历史、关键词发现、30 天、target 20：

1. 第一次运行记录 `keywordstat` 行数和 `seen_queries`。
2. 第二次运行必须复用第一次的共享状态；高产出 query 应出现在首轮 priority。
3. 第二次跳过/减少重复详情请求，`duplicates` 和 `detail_errors` 不应高于第一次。
4. 目标完成仍是 `partial/completed` 的可解释终态；若继续 discovery-only，必须
   显式使用 `coverage_first`，且 coverage 词级 pending 归零。
5. 验证结果回写后，下一次 measured ranking 的 valid 权重确实生效。

## 7. 分阶段落地

### Phase A：正确性（先做）

1. `KeywordEngine::load -> Discoverer::with_engine` 加载链、共享/快照双写和管理员参数链。
   **已实施。**
2. 上下文绑定的温和后验排序 + bounded promoted priority。**已实施当前上下文部分；
   lifetime `scans/survivors/valid` measured ranking 待反馈链。**
3. word-level coverage、补词 probe、target/coverage 状态机。**已实施。**
4. scan + validation feedback 快照、feedback_runs 差分/replay 和 keywordstat
   幂等 ingest。**keywordstat 幂等投影已实施；scan/validation 反馈差分待实施。**

### Phase B：性能

1. strict/shadow prefilter 自适应。
2. 详情去重和 canonical metrics。
3. 评估 page/detail concurrency，不先提高并发上限。

### Phase C：产品语义

1. coverage 模式 UI。
2. 区分 raw search hits、new-repo yield、valid-key yield。
3. 明确 `target_first` 与 `coverage_first` 的 UI 停止提示。

## 8. 非目标与风险

- 本设计不会通过增加关键词数量、放宽时间/star/fork 过滤或使用非关键词发现来
  提高表面命中率。
- 不会把 quota 失败或 provider 401 误判成 query 失败。
- 不会把“目标停止”自动改成“无限覆盖”，避免生产任务不可控变长。
- 当前 Rust keywordstat schema 只存 QueryStat 的子集；`accepted/rejected/
  page_cursor/sweep_count` 保留在引擎状态，不声明为 keywordstat 字段。
- `keywordstat.score` 采用 Python ingest 的兼容语义：状态有 `score` 就用它，
  否则使用 `hits / max(1, runs)`；不强制使用 Rust 内部 quality score。
- 共享状态写入必须带跨进程锁、唯一临时文件和原子 rename；不能让并发任务读到
  半个 JSON。
- 任何状态格式变更必须保持旧 `keyword-engine.json` 可读。

## 9. 审计门禁

子 agent 已于 2026-12-09 对设计和实施 diff 返回 `APPROVE`。审计确认的门禁：

- 共享 head/history 状态路径与 Python 语义一致；
- 加载链真正调用 `KeywordEngine::load` 并经 `Discoverer::with_engine` 注入；
- measured ranking 的阈值、排序和 valid 权重与 Python 对齐；
- context 变化后旧上下文排序不会泄漏；
- promoted priority、词级 coverage 和补词 probe 有明确公平配额；
- scan/validation feedback 的完整快照、per-run applied 聚合、迟到重放和
  context 绑定已定义；
- keywordstat ingest 幂等，不影响现有 finding/validation 写入；
- 目标停止和 coverage 语义没有被混为一谈；
- 测试矩阵覆盖状态损坏、重复 ingest、跨任务恢复和同模式并发。

## 10. 产品判断：500 仓目标达成后是否继续 discovery-only

**不建议默认继续扫完全部 1073 个词。**

理由：

- 500 仓是用户显式目标；目标已达成后继续搜索，会消耗 Gitee 配额、延长任务
  时长，却不会增加本次要交付的仓库数量。
- 极端“1 天内 + 冷门 + 500 仓”场景的核心瓶颈是仓库供给，不是词数。
  目标后继续跑词只能证明覆盖，不能保证多出 500 个合格仓库。
- 1073 词全量覆盖更适合作为独立的 `coverage_first` 审计任务，默认预算
  1500 query、每词 1 页、只搜索不拉详情；它与生产扫描分开计时、分开报告。

推荐产品行为：

1. `target_first` 任务达到 500 仓后立即停止，UI 明确显示
   `target_reached` / `max_repos_reached`，并显示当前
   `context_seen / context_unseen`，不能用“扫描完成”暗示词已覆盖完。
2. 用户若关心“所有词是否都有机会”，提供独立的“跑一轮词覆盖”按钮，
   使用 `coverage_first`，停止语义为 `coverage_complete` 或
   `coverage_budget_exhausted`。
3. 默认不自动切换模式；避免一个 500 仓任务悄悄变成数千 query 的长任务。
