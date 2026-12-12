# 关键词调度第一性修复设计 v3

状态：已通过独立 Codex 聊天复审（APPROVE）；实现按本文分阶段落地，生产验收待跑。

目标不是追求极端高命中率，而是保证四个可验证性质：

1. 当前上下文中，未尝试过的词不会被重复词永久压住；`coverage_first` 保证每个 active 词首轮至少一次。
2. 高命中词可以温和多用，但最多占近期选择窗口的 20%，不能垄断。
3. 低命中词即使连续零产出，也只在短 cooldown 内休息，之后必有恢复探针。
4. 补词、补扫、DB 校验回写都是一等公民，不能因通道满、只记录 valid 或整文件覆盖而丢失。

时间范围、star/fork、created 范围、扫描模式、相关性过滤或分页参数变化时，必须进入新上下文；旧上下文的原始命中率不能直接用于新上下文排序。

## 1. 现有问题与证据

### 1.1 只跑 46 个查询、seen_queries=17 的直接原因

- `crates/akc-discover/src/engine.rs:1216` 的 `next_batch_of` 在 cluster 状态非空时直接进入 `next_cluster_batch`。
- `next_cluster_batch` 的 cold 单位是 cluster，不是 word；`select_variant_for_cluster` 只从 `active_variants`（默认每簇最多 3 个）里选择一个。1073 个词被压成少量 `(provider, intent)` cluster 后，冷启动只覆盖簇代表词和少量变体，大量词从未被搜索。
- `crates/akc-discover/src/lib.rs` 的 `stop_reason` 在 `accepted >= max_repos` 或 `completed >= target_success` 时立即停止。目标优先停止本身合理，但当前没有把 `target_first` 与“词覆盖优先”的语义分开。
- 生产任务 `831dc3b5796a9d9f3412465a8ea842b8`：discovered=253、completed=253、failed=78、qrun=296；`dify api key` 的 accepted=48、rejected=72、runs=12、scans=5、survivors=0、validated=0。`dify` 候选 39 个，34 个失败，约 109.4 分钟；总事件聚合为 55 个 clone_timeout、23 个 tls_disconnect。失败候选和慢 clone 正在占用 history worker。

### 1.2 query cooldown 被 cluster 路径绕过

- 普通 `next_batch_of` 调用 `is_eligible`，检查 `QueryStat.cooldown` 和 scheduler_v2 的 `retry_after_round`。
- `crates/akc-discover/src/engine.rs:1320` 的 `next_cluster_batch` 只检查 cluster cooldown 与 disabled；`select_variant_for_cluster` 只检查 variant cooldown，没有统一检查 `is_eligible`。因此 query 已被标记 cooling/error-rest，仍可能从 cluster 路径被选中。
- 必须统一 query、variant、cluster、family 四层 eligibility；任何调度入口都不能自行实现一套。

### 1.3 扫描失败没有结构化反馈，且通道会静默丢反馈

- `crates/akc-cli/src/pipeline.rs:1802` 的 `scan_worker` 只在 `RepoScanOutcome::Scanned` 构造 `QueryFeedback`；`Failed` 直接跳过。
- `RepoScanOutcome::Failed` 只有 `error: String`，clone timeout、TLS、ref、Kingfisher 等都被压成字符串；`ensure_history_cache` 把 clone 错误压成 `CLONE_FAILED: ...`。
- `Scanned` 但 `result.error` 非空或 partial 的历史扫描会被记为 failed，却没有 query 失败反馈。
- feedback 使用 `SyncSender::try_send`，队列满时静默丢失。
- `QueryFeedback` 只有 `survivors/valid/high_value`，没有 `invalid/unverifiable/validation_done`；当前 `record_validation` 只在 valid/high_value 时调用，invalid 样本永远进不了分母，导致 `valid/validated` 失真。

### 1.4 熔断前已排队候选继续消耗 worker

- `DISCOVERY_QUEUE_CAPACITY=64`，没有 per-query 或 per-family admitted/in-flight 上限。
- 第 3 个 timeout 到达后，同一 `dify` family 的很多候选已在队列里；单改未来 discovery 不能阻止它们继续 clone。必须在 worker 开始 clone 前再次检查 family gate，并跳过未启动队列项。
- 现场 39 个 dify 候选、34 个失败，是这一问题的直接证据。

### 1.5 timeout 没有接入运行配置

- `crates/akc-git/src/process.rs` 的 `Git::new()` 使用固定 180 秒默认值；`crates/akc-core/src/config.rs:281` 有 `clone_timeout_s`，但运行路径使用 `GitCache::new()`，没有接入 `Git::with_timeout`。
- `Git::run` 超时确实会 kill 进程树并返回 `GitError::Timeout`；`is_retryable_git` 对 `Timeout` 返回 false，因此单个超时会直接失败并继续下一个仓库。真正的问题是每个 timeout 要等满 180 秒、占住一个 history worker，而且没有 family 级快速熔断/队列跳过；多个慢仓库叠加后就是 11 小时量级。

### 1.6 静态 top-yield 和排序失真

- `GITEE_TOP_YIELD_QUERIES` 在 cold cluster 排序中被当作硬优先级；`dify api key` 在当前 Gitee 供给中已是 clone/fork 农场，不能无条件排最前。
- 当前 Rust `QueryStat::quality_score` 使用 accepted/runs 作为弱项，但 accepted 是入队数，会被重复仓库灌高。
- Python 原项目已有 `_measured_ranking()` 的最小样本 `_RANK_SAMPLE=4`、survivor 密度平方根压缩、valid 优先等保护；Rust 端口没有完整移植。静态词表只能作为冷启动 tie-breaker，不能作为实测后的硬优先级。

## 2. 推荐算法：Balanced Word Coverage

### 2.1 四个不变量

- I1 词级首轮覆盖：当前 context 中每个 active query 最多一次未观察记录；正常供给下，未尝试词优先于重复词。`coverage_first` 下所有 active 词首轮完成才允许覆盖终态。
- I2 温和利用：高命中词只在 exploit lane 按分数排序；任何 query 在最近 `selection_window=64` 次选择中最多占 20%，且两次选择间隔至少 `repeat_gap_rounds=2`（没有其他 eligible 时才放宽）。
- I3 公平债务：`debt=now-last_selected_round`；达到 `fair_window` 的词进入 overdue lane，优先于 exploit 候选。低命中词不会因分数低被永久压住。
- I4 上下文隔离：context signature 改变时重置当前 context 的 observed/success/hits/cooldowns/debt/cluster cold。历史 legacy `stats` 只用于报表和冷启动弱先验，不能直接拿旧上下文 survivor rate 排序。

### 2.2 score、prior、posterior

所有计数器为整数，f64 只在计算时临时产生，不写入 `QueryStat`：

```text
n   = context.scan_attempts
s   = context.scan_survivors
d   = context.validation_done
v   = context.valid
i   = context.invalid
u   = context.unverifiable
a   = context.search_attempts
succ= context.success_attempts

prior       = 0.5
post_scan   = (s + 1) / (n + 2)
post_valid  = (v + 1) / (d + 2)       # d=0 时为 0.5，不把“未验证”误判为无效
post_admit  = (succ + 1) / (a + 2)

quality = 0.50 * min(1, post_scan)
        + 0.30 * min(1, post_valid)
        + 0.20 * min(1, post_admit)
```

`quality` 在 [0,1]。不使用方差放大的 UCB，避免一两次异常样本劫持排序。

`d = v + i + u`。必须看 **report.status**，不能把 quota_status 当 report.status：

- valid：`VALID`、`VALID_ACTIVE`、`VALID_LIMITED`、`VALID_NO_QUOTA`、`VALID_ZERO`；legacy `QUOTA_EXHAUSTED` 仅在 auth_status 为 `AUTH_VALID` 时视为 valid 且 `high_value=false`；
- invalid：`INVALID`、`FORBIDDEN`；
- unverifiable：`RATE_LIMITED`、`NO_ENDPOINT`、`NO_QUOTA_ENDPOINT`、`NO_SECRET`、`NO_KEY`、`UNSUPPORTED_PROVIDER`、`UNKNOWN_PROVIDER`、`UNKNOWN`、`PENDING`、`AUTH_UNKNOWN`、`CAPABILITY_UNKNOWN`、`QUOTA_UNKNOWN`、`CHECKING`、空，以及所有未知 status 的保守兜底。

`QUOTA_EXHAUSTED` 是 quota_status，不是 report.status；只有它与 `VALID_NO_QUOTA` 同时出现时才按 valid 计入 `high_value=false`。`RATE_LIMITED` 永远不能冒充 invalid，必须进入 unverifiable 分母，否则会把限流误判成坏词。

`high_value` 只用于同分 tie-breaker，不能把未验证 survivors 抬到已验证有效之前。

### 2.3 公平债务与窗口

```text
selection_window = 最近 64 个已选 query（不是 cluster）
fair_slots       = max(1, floor(batch_size * fair_ratio))
fair_window      = max(8, ceil(active_query_count / fair_slots * 1.25))
debt(q)          = last_selected_round == 0 ? fair_window + 1
                   : now - last_selected_round
overdue(q)       = debt(q) >= fair_window
```

默认 `fair_ratio=0.35`，batch_size=8 时约 2 个公平槽。1073 个词时 `fair_window` 约 384 轮，低命中词至少每 384 轮被探针一次，具体值按 active query 数量自动计算。

`max_query_share=0.20`、`selection_window=64`：一个查询最多 12 次/64 轮。`repeat_gap_rounds=2`：严格 lane 下不连续；没有其他候选时走 relax fallback，绝不以空批结束。

### 2.4 批次选择

`next_batch_of(size)` 固定顺序：

1. 计算统一 `eligible(q)`：未 disabled、coverage 未 Failed、`retry_after_round<=now`、`cooldown_until_round<=now`。family block 只拦截 repo admission/scan，不删除 query 的首轮搜索机会；这样即使某 family 的 clone 被熔断，词本身仍可完成一次 discovery 搜索，但其候选不会入队 clone。
2. probe_due lane：补词或恢复探针优先；新词至少一次，且初始词也进入同一 probe/cold 规则。
3. cold lane：当前 context `observed==0` 的词按持久化 cursor + stable hash 轮转；`bootstrap_coverage=true` 时优先于 exploit；`coverage_first` 中填满。
4. overdue lane：按 debt 降序取 `fair_slots` 个；没有 overdue 也保留至少 1 个公平槽。
5. exploit lane：按 quality 降序取剩余；应用 20% 窗口上限与 repeat gap。某词被上限拦住时继续选下一个。
6. relax fallback：仍不满时按 debt 降序、再按 stable hash 补齐。
7. 选中后只更新 `last_selected_round` 和 selection_window；真正 observed/success 由搜索完成时 `record_run` 更新。失败搜索走 `record_error`，不能当作 observed 或 barren 命中。

`next_coverage_batch` 必须复用同一个 cold/eligibility 定义，不能另写过滤器。

cold 排序的静态 top-yield 规则必须明确：

```text
has_current_evidence(q) = observed>0 || scans>0 || validation_done>0
cold_key(q) = if has_current_evidence(q)
                 { (None, cursor_position, stable_hash(q)) }
              else
                 { (top_yield_rank(q), cursor_position, stable_hash(q)) }
```

`top_yield_rank` 只在完全无当前证据时作为 cold tie-breaker；一旦该词已有 observed/scans/validation 证据，静态名次立即失效，不能让冻结节把实测坏词永久压在新词前面。若词进入 family block，恢复探针不依赖静态名次，由 `probe_due` 驱动。

### 2.5 补词一等公民

- `replenish()` 新增每个 query：`source=replenish`、`probe_due=true`、`observed=0`、`last_selected_round=0`。
- 下一个 batch 至少包含一个 probe_due 词；一个 batch 可容纳多个时优先填满 probe。
- 即使 replenish 发生在 cluster 模式下，也不能被 active_variants 上限裁掉。
- 补词完成一次真实搜索后清除 `probe_due`；搜索失败也算一次尝试，但执行 error-rest，不能直接判 barren。
- 初始词和补词走同一规则，不存在“只有补词才能碰到的词”。

### 2.6 上下文变化重估

`context_signature` 用固定字段顺序的 canonical JSON + FNV1a64 覆盖：

```text
platform, scan_mode, discovery_mode, since_days, created_after, created_before,
min/max stars, min/max forks, allow_fork, only_fork, max_repos,
repo_relevance(enabled,min_score,strong,weak,exclude,manual_exempt),
code_prefilter(mode,queries,...), search(pages,page_size,sort_by_f,query_id)
```

signature 改变时：

- `context_epoch += 1`；
- 清空 context 的 observed/success/hits/scan counters/validation counters/cooldowns/debt/selection_window；
- 每个 query 标为 unseen；
- cluster/variant 的 cold/失败窗口清零；
- 保留 legacy `stats` 用于报表，不参与当前上下文排序；
- 保留 family block 的短期冷却，但最多保留一个 block 周期，之后强制一次恢复探针。

### 2.7 目标停止语义

- `target_first`（生产默认）：目标是成功 `done/target_success`，失败/跳过不计成功；`max_repos` 是绝对准入上限。达到目标后停止新 discovery，允许已入队仓库完成；不能用 `accepted == max_repos` 冒充成功目标。
- `coverage_first`（校准/调试）：先完成当前 context 所有 active 词的一轮搜索，再进入正常 exploit。目标达成后可以继续 discovery-only，但不 clone/scan 新仓库，只做 widget 搜索和证据记录，受 `coverage_budget_queries`、`coverage_pages_per_query` 限制。
- `coverage_first` 的终态写入 `coverage_terminal_reason`，不能和 `target_reached` 混成一个字符串。
- 失败或超时只跳该仓库并继续，不得中断整个扫描；补充预算按 `target_success + replacement_buffer` 计算，`effective_admissions=accepted-terminal_skipped`。

### 2.8 family 熔断与重复 clone

- `family_key` 确定性生成：优先 cluster descriptor 的 provider 字段，经 `normalize_query_text` 规范化；为空或未知时使用 `unknown:<fnv1a64(normalized_query)>`，不得把所有未知词合并成一个 family。查询族只用于限流，不做语义删除。
- 每个 family 默认 `max_family_inflight=2`、`max_family_admitted_per_batch=2`。
- 扫描失败结构化分类：`CloneTimeout`、`CloneTls`、`CloneNetwork`、`CloneRef`、`CloneAuth`、`CloneOther`、`KingfisherTimeout`、`KingfisherError`、`RepoNotFound`、`Panic`、`SkippedFamilyCircuit`。
- family rolling window=8：同一 family 2 次 `CloneTimeout` 或 2 次 TLS 断流后，`blocked_until_round=now+family_block_rounds`。block 期间不接纳新候选；scan_worker 在 clone 前检查与 discovery 共享的 `Arc<RwLock<FamilyGate>>`，未启动队列项直接 `SkippedFamilyCircuit`；已有 in-flight 最多等自身 timeout；block 到期只放一个恢复探针，成功则清除，失败则延长。`FamilyGate` 的 blocked/failure/probe 状态来自 `SchedulerV4.families`，restart 后重新装载；outstanding 计数重建为 0。
- 一个瞬时 TLS 失败不能立刻把静态 top-yield 词永久降权；必须是滚动窗口 + block + probe 三态。

### 2.9 eligibility 统一（query / variant / cluster / family）

所有入口 `next_batch_of`、`next_cluster_batch`、`select_variant_for_cluster`、`next_coverage_batch` 共用：

```text
is_eligible_query(query, now) =
  !disabled
  && coverage != Failed
  && retry_after_round <= now
  && query_stat.cooldown_until_round <= now

is_eligible_variant(query, now) =
  is_eligible_query(query, now)
  && variant.cooldown_until_round <= now

is_eligible_cluster(cluster, now) =
  cluster.cooldown_until_round <= now
  && cluster.variants.any(is_eligible_variant)
  && family.outstanding < family_max_inflight
  && family_not_blocked_for_admission

is_eligible_family(family, now) =
  family.blocked_until_round <= now
  && family.outstanding < family_max_inflight
```

query 的首轮搜索机会不受 family clone block 影响；但 cluster 只有在至少一个 variant eligible 且 family admission 有容量时才可进入 exploit/fair。`select_variant_for_cluster` 必须调用 `is_eligible_variant`；`next_cluster_batch` 必须先调用 `is_eligible_cluster`，不能先选 cluster 再由下层静默返回 `None`。禁止任何路径先选后绕过 cooldown。

## 3. 伪代码

```text
fn select_batch(size):
  now += 1
  tick_context_cooldowns()
  C = all_queries.filter(is_eligible)
  if C.empty: return []
  batch = []
  probes = C.filter(probe_due).sort_by(stable_hash)
  batch.extend_round_robin(probes, min(size, max(1, size/4)))
  cold = C.filter(observed == 0 && not in batch).sort_by(cursor_hash)
  if bootstrap_coverage || coverage_mode == CoverageFirst:
      batch.extend_round_robin(cold, size - batch.len())
  if batch.len < size:
      fair = C.filter(not in batch).sort_by(debt desc, stable_hash)
      quota = max(1, floor(size * fair_ratio))
      batch.extend(fair.take(quota))
  if batch.len < size:
      exploit = C.filter(not in batch)
        .filter(repeat_gap_ok && share_ok)
        .sort_by(quality desc, debt desc, stable_hash)
      batch.extend(exploit, size - batch.len())
  if batch.len < size:
      batch.extend(C.filter(not in batch).sort_by(debt desc, stable_hash),
                   size - batch.len())
  for q in batch: mark_selected(q, now); recent_window.push(q)
  return batch
```

没有随机数；上下文变化不会让一次幸运样本永久占优。

## 4. 配置默认值

保留旧字段并新增（均可 `serde(default)`）：

```text
batch_size=8
coverage_mode=target_first
bootstrap_coverage=true
cold_ratio=1.0
fair_ratio=0.35
explore_ratio=0.30                 # 仅兼容旧配置，不参与主路径
repeat_gap_rounds=2
selection_window_rounds=64
max_query_share=0.20
fair_window_rounds=0               # 0=按 active pool 自动计算
barren_rounds=3
cooldown_rounds=4
min_quality_samples=4
prior_alpha=1.0
prior_beta=1.0
family_timeout_window=8
family_timeout_limit=2
family_block_rounds=16
family_max_inflight=2
family_admitted_per_batch=2
clone_timeout_s=120
repo_retries=0
repo_retry_delay_s=0
coverage_budget_queries=1500
coverage_pages_per_query=1
replenish_interval_rounds=8
replenish_low_yield_batches=2
replenish_batch=16
target_aware_replenish=true
max_stalled_rounds=3
```

高命中温和加权的上限是 20%/64 轮，不把 quality 权重设成会垄断的值。`clone_timeout_s=120` 是折中；大仓库可用 run 参数单独放宽，但 timeout 必须形成结构化 family 失败，不得重试多次。

## 5. 数据模型与持久化

### 5.1 `keyword-engine.json` 向后兼容

- 顶层新增 `scheduler_v4`，保留 `scheduler_v2/scheduler_v3` 可读。
- `scheduler_v4.schema=4`，包含 `context_epoch/context_signature/round/active_query_count/selection_window/feedback`。
- `QueryContextStat` 新增全整数字段：`search_attempts/success_attempts/new_repos/scans/survivors/valid/invalid/unverifiable/validation_done/high_value/last_selected_round/last_observed_round/retry_after_round/cooldown_until_round/probe_due/failure_window: Vec<String>`。
- `SchedulerV4` 增加持久化 `families: BTreeMap<String, FamilyState>`；`FamilyState` 含 `blocked_until_round`、`failure_window`（长度 8 的 ring）、`last_failure_round`、`last_probe_round`、`probe_due`，以及可恢复的 `admitted_count`。`outstanding` 是运行期计数，只在同一进程的 `FamilyGate` 中维护；进程重启后从 0 恢复，但 blocked 历史和 probe 语义保留。
- `FamilyGate` 生命周期必须可执行：`begin_round()` 清零每轮 `admitted_this_round`；`try_admit(family)` 原子检查 blocked、`outstanding < max_inflight`、`admitted_this_round < admitted_per_batch`，成功时 `outstanding+=1, admitted_this_round+=1, admitted_count+=1`；任何终态（done/failed/skipped/partial）调用 `finish(family)` 一次并 `outstanding=saturating_sub(1)`；`SkippedFamilyCircuit` 也调用 `finish`，否则容量会泄漏。block 到期不允许批量恢复，只允许 `outstanding==0` 且 `probe_due` 的一个探针。
- `VariantState/ClusterState` 增加聚合计数和 `failure_window`；不向 `QueryStat` 新增 f64，保持其 `Eq`。
- cluster quality 只取 `observed>0 || scans>0 || validation_done>0` 的 variant 统计；没有观测证据的 cluster 使用冷启动 prior=0.5，不能把“accepted 但未扫描”当成高质量。
- `failure_window` 是有界 ring buffer（长度 8），只保留最近失败码；持久化字段是字符串/整数，不持久化运行期 in-flight 计数。
- `EngineState.feedback`：`last_event_id`、有界 `applied_event_ids`（20k）、`last_complete_offset`、`revision`、`finding_states`（按 `(run_id, finding_id)` 保存最新 `generation/bucket`，用于重启后继续做 delta，不从零重建）。
- 所有新字段 `#[serde(default)]`；旧文件缺失字段加载为默认，不改变 `queries/stats/cursor/replenish_history` 语义。
- 保存仍先 `.tmp` 再 rename；共享文件写入使用 flock；绝不整文件覆盖另一进程的增量。

### 5.2 scan feedback 无损

把 `SyncSender<QueryFeedback>` 改为共享 `FeedbackLedger`：内存 `Mutex<Vec<QueryFeedback>>`，同时 append-only 写运行目录 `keyword-feedback.jsonl`，不存在满队列 drop。

持久化语义：

- 每次 append 把“完整 JSON + `\n`”作为一个 buffer，在同一文件锁下 `write_all` + `sync_data`；写失败时回退到 `last_complete_offset`，重试 3 次，仍失败则把 run 标为 `FEEDBACK_LEDGER_WRITE_FAILED` 并停止，不允许静默继续；
- 启动时扫描到最后一个完整换行，记录并持久化 `last_complete_offset`；若文件尾部有半行，先在同一把锁下 `set_len(last_complete_offset)` + `sync_data` 截掉半行，再从该 offset 追加新事件。不能保留半行后直接 append，否则会把“半行+新行”拼成坏行并丢掉后续事件；
- `event_id` 包含 `attempt` 和 `terminal`：`scan:{run_id}:{repo_key}:{attempt}:{terminal}`；同一事件只应用一次，同一 repo 的较旧 attempt 不会覆盖较新终态；
- `attempt` 不是 `retry_count`：admission 在入队时为 repo 写 `scan_attempt_id=run_id:repo_key:<admission_seq>` 到 `RepoInfo.metadata`；resume 已 done repo 不再入队，retry 重新入队生成新 admission_seq；同一 attempt 的 `partial` 和 `complete` 用 terminal rank（partial=1, complete=2, failed=3）决定覆盖顺序。
- `Scanned` 即使 `error`/partial 也发 ScanPartial/ScanFailed；`Failed` 发结构化 `ScanFailureKind`；`SkippedFamilyCircuit` 也发事件，但不计 scan 命中率；
- run 结束及状态 checkpoint 必须 flush/sync；跨进程恢复测试要覆盖“最后一行半写后再写新事件”“重复 replay”“先失败后成功”三种情况。

### 5.3 DB 校验回写（单一事实源）

新增 migration `0004_keyword_feedback.sql`：

```sql
CREATE TABLE keywordfeedback (
  id bigserial PRIMARY KEY,
  event_key text UNIQUE NOT NULL,
  run_id text NOT NULL,
  finding_id bigint NOT NULL,
  discovery_query text NOT NULL,
  family_key text NOT NULL,
  status text NOT NULL,
  generation bigint NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  exported_at timestamptz
);
```

- `validation_worker::promote_finding` 在同一事务内插入 feedback 事件；`event_key=validation:{run_id}:{finding_id}:{applied_generation}`，`ON CONFLICT (event_key) DO NOTHING`；DB 是唯一事实源。
- `generation` 使用现有 `validation_generation_seq`；旧 generation 不能覆盖新状态。
- panel 单一 exporter 按 id 读取未导出事件，原子追加到 `state_dir/keyword-feedback-{scan_mode}.jsonl`，更新 `exported_at`；不重写 engine 文件。
- CLI 通过 `--keyword-feedback` 读取该文件，每轮或每 N 秒读取新行；`event_key` + `last_event_id` 幂等，重启从文件头重读并靠 seen 集合去重。
- `keywordstat` migration 显式增加 `invalid integer NOT NULL DEFAULT 0`、`unverifiable integer NOT NULL DEFAULT 0`、`validation_done integer NOT NULL DEFAULT 0`、`failure_timeouts integer NOT NULL DEFAULT 0`、`family_key text NOT NULL DEFAULT ''`、`validation_revision bigint NOT NULL DEFAULT 0`、`legacy_validation boolean NOT NULL DEFAULT true`；并回填旧行：
  `validation_done=validated, valid=valid, invalid=0, unverifiable=0, legacy_validation=true`。
  之后 `read_keyword_stats` 缺失字段按 0，面板 `valid/validated` 显示 3/5 而不是 3/1。
- 任何共享状态写入必须有 revision/CAS 或 flock + 原子 rename；禁止 panel 整文件覆盖 CLI 的统计。

### 5.4 验证必须是“最新终态”，不是追加次数

同一个 finding 可能重验：`VALID -> INVALID` 不能变成 `valid=1, invalid=1, validated=2`。CLI 维护：

```text
finding_states: BTreeMap<String, { generation: u64, bucket: Valid|Invalid|Unverifiable }>
```

收到 validation 事件时：

1. 若 `event.generation <= state.generation`，忽略；
2. 旧 bucket 存在时先减旧 bucket，不存在时 `validation_done += 1`；
3. 写入新 bucket，再更新计数；`validation_done` 是唯一 finding 数，不是事件数。

`QueryContextStat` 的 `valid/invalid/unverifiable/validation_done` 通过这个 delta 更新。scan feedback 只写 `scans/survivors`，绝不写 valid/invalid/validation_done；面板 DB 校验是唯一验证计数来源。若 CLI 在进程内执行 `--validate-findings`，也必须走同一个 `apply_validation_event`，不能直接读 `result.findings` 的 VALID 再额外计数。

`keywordstat` 的投影规则：

- `ingest_keyword_stats` 只更新 runs/hits/scans/survivors/cooldown/score 等扫描列；旧 `validated` 迁移时回填 `validation_done=validated`（有效旧行），并在 migration 中标记 `legacy_validation=true`。
- validation worker 在同一事务中按 `run_id + discovery_query` 聚合 **finding 最新状态**，写入 `valid/invalid/unverifiable/validation_done/validation_revision`；`ON CONFLICT ... WHERE validation_revision < EXCLUDED.validation_revision` 防止旧快照覆盖新验证。
- `keywordstat` 增加 `validation_revision bigint`。若当前行 `validation_revision=0`，允许一次旧快照投影；一旦 validation 事件写入，只有更高的 generation 能改验证列。

## 6. 极端测试矩阵

1. 1073 词零供给全首轮：mock 所有 widget 返回空；`coverage_first` 断言 `queries_run==1073`，每词 `observed==1` 且首轮只选一次，`coverage_terminal_reason=coverage_complete`；`target_first` 且 target 未达到时同样 1073 次，不因无命中提前终止。
2. 1 高命中 + 1072 低命中：跑 600 轮；首轮全 1073 次；高命中最近 64 次选择 ≤12 次；低命中 query 轮询 debt，`starvation_violations=0`，没有永久 cooldown。
3. 筛选变化：7 天/热门 → 1 天/低星/fork 开启；`context_epoch` +1，所有 observed/cold/cooldown 归零，旧高命中词不再排第一；legacy stats 保留但 quality 从新 context 计算。
4. 补词插入：初始 20 词运行 2 批后 replenish 10 词；下一批包含 probe_due，10 个补词在 1 个 fair_window 内都至少一次；初始词仍有 selection。
5. 目标提前达成：target=5，done=5；target_first 写 `target_reached`，不再发起新 repo 搜索；coverage_first 进入 coverage-only，`repo_scan_start` 不增加，`coverage_queries` 增加。
6. 重复/过滤/错误：同一 repo 被两个 query 返回只接纳一次；rejected 不增加 hits；widget error 只增加 error/error_rest，不增加 barren；clone timeout 记录 `CloneTimeout` 后继续下一 repo，整批不中断。
7. 队列熔断：family 前两个 timeout；后续 18 个已入队候选在 clone 前变 `SkippedFamilyCircuit`，`repo_scan_start` 不增加；block 到期只允许一个 probe。
8. 跨进程恢复：保存后 kill/重载；round、context_epoch、observed、probe_due、selection_window、seen_feedback_ids、`finding_states`、`last_complete_offset`、family blocked/probe 保留；同一 feedback 重放两次不重复增加 valid/validated；下一个未试词仍被选中，不重复 scan 已 done repo。
9. 数据库 3/5：同一 query 5 个 finding，valid=3、invalid=2；DB feedback 必须产生 `validated=5, valid=3, invalid=2, unverifiable=0`，面板不是 3/1。
10. 500 仓极端：mock 500 个可用仓库、1073 个词、2 个 dify family；目标 500 完成；timeout family 不再入队；失败仓库都有结构化原因；扫描继续到目标或明确 shortfall，不出现 180 秒串行堆叠。
11. 重验终态：同一 finding `VALID(gen=10) -> INVALID(gen=11)`；最终 must be `validated=1, valid=0, invalid=1`，第二次事件不能把总数变成 2。
12. 旧库迁移：旧 `keywordstat(valid=3, validated=5)` 迁移后 `validation_done=5`，`valid=3`；后续 snapshot 重放不把 `validation_done` 改成 0。
13. Ledger 故障：模拟半行/写失败；半行不应用，写失败不静默继续；重放同一 `event_id` 不重复计数。
14. Ledger 半行恢复：写入 `{"event":...` 无换行后 kill；重启必须先截断到最后完整 offset，再 append 新完整事件；新事件必须成功应用，文件不能出现半行+新行粘连。
15. finding 跨进程重验：VALID(gen=10) → 重启 → INVALID(gen=11)；最终 `validation_done=1, valid=0, invalid=1`，不能因内存 `finding_states` 丢失而变成 2。
16. attempt 终态：同一 attempt 先 partial 再 complete；只允许 complete 成为该 attempt 的最终 scan 结果；失败重试的新 attempt 不会覆盖旧 attempt 的已聚合统计。
17. family 容量：20 个同 family 候选，capacity=2；同时 in-flight 不超过 2；第 3 个开始 `SkippedFamilyCircuit` 且 `finish` 后 outstanding 回到 0；block 到期只有一个 probe 能获得 admission。

## 7. 分阶段实现和风险

### Phase 0：现有补丁，不是算法

- `clone_timeout_s` 接到 `GitCache::with_git(Git::new().with_timeout(...))`。
- `RepoScanOutcome::Failed { kind, stage, message }`，`scan_history_repo` 保留错误类型。
- 所有 scan 结果（含 partial/error/skipped）写无损 FeedbackLedger。
- 删除 `try_send` 静默丢反馈。
- 统一 `is_eligible`；cluster 路径不得绕过。
- family gate 在 worker clone 前生效；未启动队列项可跳过。
- `record_validation` 支持 valid/invalid/unverifiable/validation_done。
- family `FamilyGate` 在 discovery 与 scan worker 之间共享；blocked/failure/probe 持久化，outstanding 运行期恢复为 0。
- validation 事件按 finding 最新 generation 更新 delta；`keywordstat` 验证列由 DB 聚合回写，不让旧快照覆盖。
- 替换 `pipeline.rs:624` 的 `GitCache::new()`；删除 `engine.rs:1285/1354` 无条件 top-yield 排序，改为 §2.4 的 `cold_key`。

### Phase 1：算法

- word-level bootstrap coverage。
- probe/cold/fair/overdue/exploit/relax 批次。
- debt/fair window/share/repeat gap。
- context signature 重置。
- 补词 probe_due 一等公民。
- `target_first` / `coverage_first` 分离。

### Phase 2：数据

- `scheduler_v4` state、JSON 兼容。
- `keywordfeedback` migration 和 exporter。
- CLI feedback reader、DB → engine 幂等回放。
- panel keywordstat 新字段投影和状态展示。

### Phase 3：验收

- 单测/集成/500 极端回放。
- 生产灰度：先 20 仓 target_first，再 coverage_first 校准。
- 风险：更多 discovery 请求（用 coverage budget 限制）；family 规则误合并（unknown unique fallback，只限流不删词）；共享文件并发（单写者+flock+原子 rename）；旧 JSON 兼容（serde default）。

## 8. 产品判断：500 仓后是否继续 discovery-only 用完全部词

建议分两种场景：

- 首次校准/关键词质量审计：建议 `coverage_first` 跑完当前 context 的 1073 词，但 `coverage_pages_per_query=1`、总预算 1500，只做 widget 搜索、不 clone/scan。这样才能知道在 1 天/冷门/低星条件下哪些词真的可用，避免只靠少数词和补词判断供给。
- 日常生产扫描：默认仍用 `target_first`，达到 500 个成功仓库后停止；对未覆盖词只做有预算的后台 discovery-only 采样（例如每轮最多 50 词，累计 1500），不要每次目标后无条件跑全部词，否则 API 时间和成本不可控。

结论：支持“500 仓后做一次完整 discovery-only 校准”，不支持“每次生产 500 仓后都无条件跑完全部词”。如果产品硬要求每个词每次都有机会，必须显式切到 `coverage_first`，并在面板展示成本和请求预算。

## 9. 独立复审必须确认的 P0/P1

P0：

1. invalid/unverifiable/validation_done 是否闭环，valid/validated 是否为 3/5。
2. Failed/partial/error 是否全部结构化反馈，且没有 try_send 丢事件。
3. cluster/query/variant/family 是否统一 eligibility，能否在默认 cluster 调度下验证 timeout 熔断。
4. 熔断后已入队但未启动候选是否在 clone 前跳过。

P1：

1. family key 是否确定性、unknown unique fallback、持久化。
2. top-yield 是否只作冷启动 tie-breaker，且有样本/窗口/恢复探针。
3. cluster quality 是否只用有 observed/variant evidence 的统计。
4. DB 校验回写是否单一事实源、幂等键、generation/CAS、无整文件覆盖。
5. clone_timeout_s 是否真正接线，QueryStat 是否保持 Eq/整数兼容，旧 JSON/migration 是否兼容。
6. 是否接受“简单四不变量 + 确定性批次顺序”，而不是复杂 UCB。
