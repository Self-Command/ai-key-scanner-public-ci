# 扫描生命周期第一性修复设计

状态：已由独立 Codex 聊天第二轮复审为 `APPROVE`，允许进入实现。本报告只描述设计与实施约束；实现完成后需单独报告验证结果。  
目标代码：`ai-key-scanner-rust`，当前审查基线 `020ee37`。  
范围：解决“任务长时间没有结果、超时没有跳到下一个仓库、面板重启后任务像卡死”这一类问题；不把关键词公平调度算法伪装成扫描生命周期修复。

## 0. 结论先行

这不是“某一个仓库无限卡死”的单点问题，而是多条生命周期缺口叠加；其中
`831` 只能排除“已经进入 scan 的仓库没有收尾”，不能单独证明 11 小时的每一秒
都来自哪一类操作。报告把“已证实的主要结构性原因”和“尚未完全归因的时间”
分开写。

1. **大多数外部调用有超时，但不是所有阻塞路径都有超时，整个 run 也没有硬截止时间。**  
   clone、refs、Kingfisher 的主进程路径有 timeout；但 resident `git cat-file`
   的读路径、`Git::join_reader()`、cleanup 线程的 `join()` 仍然可以无限等待。
   `run_pipeline` 和 `ScanWorkers::finish()` 也没有运行级 deadline。500 个
   候选里出现几十个 180 秒超时时，耗时是所有阶段预算的总和，不会主动结束。

2. **超时只终结仓库，不终结任务。**  
   `RepoScanOutcome::Failed` 会被记录并继续下一个仓库，这是正确的；
   但目标未达成时任务会继续 discovery/等待/补足，没有
   “运行预算耗尽、明确 shortfall”的终态。用户看到的是“超时没有跳过”，
   实际是“仓库跳过了，但 run 没有跳过”。

3. **面板重启/正常退出后没有可靠的 scanrun 和进程树恢复。**  
   `CliLauncher` 的子进程表只在内存中；`bootstrap::reconcile()` 只恢复
   validation/pipeline 作业，不恢复 `scanrun` 的 `running/stopping`。
   面板重启后 `/stop` 可能返回 `run is not active`，数据库 fallback 只改
   `scanrun.status`，不保证杀掉 scanner 及其 git/Kingfisher/cat-file 子进程；
   panel 正常退出也没有统一的 shutdown kill 路径。

推荐的修法是 **有界扫描事务（Bounded Scan Transaction）**：

- 一个 run 有绝对截止时间；
- 所有会阻塞的本地调用有可控的 supervisor/超时；
- 超时/失败是结构化终态，释放 worker 并补位；
- 面板进程是最终 watchdog，重启/正常退出后能恢复或清理孤儿进程；
- `target_first` 与 `coverage_first` 的停止语义分开。

实现优先级不是“先写一个 repo deadline 就结束”：必须先把阻塞调用和进程树
变成真正可控，再把 repo/stage budget 作为上层策略。否则只会得到一个“日志上
有 deadline、实际上仍卡在 join/recv”的假修复。

这不是再加一个复杂调度器。关键词调度继续使用已经复检通过的
`docs/KEYWORD-SCHEDULER-V3-REVIEW.md`；本文只补齐扫描执行生命周期。

## 1. 现场证据

### 1.1 831 任务的时间账

从生产任务
`831dc3b5796a9d9f3412465a8ea842b8` 的 `events.jsonl` 只读解析得到：

| 指标 | 实测 |
|---|---:|
| `repo_scan_start` | 253 |
| `repo_scan_done` | 253 |
| 未收尾 start | 0 |
| `repo_skipped` | 941（主要是 covered） |
| `discovery_progress` | 4267 |
| 首个 scan start | 2026-12-11 17:23:06 UTC |
| 最后一个 scan done | 2026-12-12 04:31:25 UTC |
| 首尾跨度 | 约 11 小时 08 分 |
| 253 个仓库的 `duration_s` 总和 | 18538.4 秒（约 5.15 小时） |
| 结果分类 | 175 ok、55 git timeout、21 TLS disconnect、2 slow transfer |

**已证实的结论：253 个 start 都有对应的 done，没有“已经进入 scan 的某一个
仓库 11 小时不结束”的证据。** 这只能排除“scan worker 内单仓永久 hang”，
不能单独证明全部 11 小时的时间构成。253 个仓库的 duration 总和约 5.15 小时；
按 2 个 history worker 粗算的 worker busy 时间约 2.6 小时，与 11 小时 08 分
的首尾跨度之间有约 8 小时没有被 scan duration 覆盖。必须继续拆：

- discovery 进度之间的最大间隔、query 轮次和 Gitee API/rate-limit 等待；
- worker 从空闲到取到仓库的 queue starvation；
- 941 次 covered skip 和 `max_rounds=0` 的 discovery 扩展；
- cleanup `join()` 以及 resident cat-file 的本地阻塞；
- 面板 watcher/进程生命周期是否中断。

当前报告能确认的是：**11 小时不是单个扫描仓库的 duration 造成的，而是
discovery/queue/本地阻塞/run 无终止点这些生命周期路径共同作用的结果。**
已确认的主要结构性原因包括：

- 253 个仓库在 2 个 history worker 上串行分摊；
- 55 个 clone 超时每个最多约 180 秒；
- 21 个 TLS 断流；
- discovery 的 `max_rounds=0` 和 target-aware 补足路径可以持续搜索；
- run 没有总时限，目标未达时仍继续；
- 进程/本地调用的若干阻塞路径没有 supervisor。

因此“哪个仓库导致的”不能用一个仓库解释。慢点集中在 `dify` 相关仓库族
和少数大仓库；证据中的失败例子包括：

- `github-30883884/ruflo`：180.914 秒，clone timeout；
- `lucky110110/endless-ai-interview-coach`：180.277 秒，clone timeout；
- `nmd568/ai-agent-book`：180.244 秒，clone timeout；
- `tsrmy/spring-ai-alibaba-examples`：180.126 秒，clone timeout；
- `wu1123/wanwu`：180.123 秒，clone timeout；
- `baiyueming/dify`：180.073 秒，clone timeout；
- `njjnjfhjah/my_dify`：213.086 秒，成功但很慢；
- `tangxiaofeng97/dify`：195.738 秒，成功；
- `guangyanforlxl/dify`：187.137 秒，成功。

这些是“候选族/慢仓库族”，不是单个永久 hang 的仓库。

### 1.2 关键代码路径

| 路径 | 现状 | 结果 |
|---|---|---|
| `crates/akc-git/src/process.rs:133` | 一次性 git 命令有 wall-clock timeout，超时杀进程树 | clone/refs 主路径有界 |
| `crates/akc-git/src/catfile.rs:289` | `responses.recv()` 没有 timeout；HEAD 的 resident cat-file 可永久等待 | 有界结论不成立 |
| `crates/akc-git/src/catfile.rs:504` | header/`read_exact` 在 reader 线程内，可被对端阻塞 | 有界结论不成立 |
| `crates/akc-git/src/process.rs:185` | 子进程退出后无上限 `join_reader()`；逃逸后代持有管道时可永久等待 | 有界结论不成立 |
| `crates/akc-history/src/process.rs:264` | Kingfisher 有 timeout，超时杀进程树 | 主进程路径有界 |
| `crates/akc-cli/src/pipeline.rs:817` | `Git::with_timeout(clone_timeout)` 已接入 | 单个 git 调用受控 |
| `crates/akc-cli/src/pipeline.rs:2040` | `ScanWorkers::finish()` 对 worker 做无 deadline 的 `join` | run 没有绝对结束时间 |
| `crates/akc-cli/src/pipeline.rs:2972` | cleanup job 的 `join()` 没有 deadline | 清理可以拖住最终 artifact/终态 |
| `crates/akc-cli/src/pipeline.rs:1169` | discovery `max_rounds=0` | 搜索可长期运行，必须由 run deadline/供给条件截断 |
| `crates/akc-panel/src/app.rs:136` | `run_timeout` 默认 `Duration::ZERO` | 生产未配置时等于关闭 |
| `crates/akc-panel/src/runs.rs:953` | 只有 `timeout=Some` 才检查 run timeout | 默认不会触发 |
| `deploy/docker-compose.yml` | 没有 `PANEL_RUN_TIMEOUT_SECS` | 当前部署没有运行级上限 |
| `crates/akc-panel/src/runs.rs:582` | Unix 只对直接 child `start_kill()` | 直接杀 CLI，git/Kingfisher/cat-file 子进程可能存活 |
| `crates/akc-git/src/process.rs:128` | git 调用自己建立独立 process group | 杀 scanner 组不能覆盖这些子组 |
| `crates/akc-history/src/process.rs:463` | Kingfisher 自己建立独立 process group | 同上 |
| `crates/akc-panel/src/pipeline/bootstrap.rs:163` | reconcile 只处理 pipeline/validation | 没有 scanrun 恢复 |
| `crates/akc-panel/src/runs.rs:2311` | `/stop` 依赖内存 child registry | 面板重启后可能 `run is not active` |
| `crates/akc-panel/src/app.rs:1150` | `axum::serve` 没有统一 shutdown/kill 子进程路径 | 正常重启/停止可能留下孤儿 |
| `crates/akc-cli/src/pipeline.rs:2271` | 每个仓库终态后继续 commit 队列 | 单个失败不会中断整批，这是正确行为 |
| `crates/akc-cli/src/pipeline.rs:2495` | 非 failed 的 partial 也递增 `done/run_done` | 会把 partial 误算进 target |

### 1.3 为什么“超时没有跳过”

对单个仓库，当前代码确实会：

```text
clone timeout -> RepoScanOutcome::Failed(CloneTimeout)
             -> scan_worker 记录 feedback
             -> family_gate 记录失败
             -> 下一个仓库
```

但 run 级没有：

```text
if run_deadline reached:
    stop discovery
    stop new scans
    drain/kill in-flight within grace
    write partial + completion_reason + shortfall
```

所以“仓库跳过”与“任务结束”是两个不同层级。缺少后者时，失败只会延长 run，
不会给用户一个确定的结束点。

### 1.4 面板重启的孤儿路径

当前 Rust 的启动流程只有：

```text
bootstrap(pool, config)
reconcile(pool)
```

`reconcile` 处理 validation group、lease、CHECKING 状态，但没有遍历
`scanrun` 的 `queued/running/stopping`。而 `CliLauncher` 的 `children`
是进程内 `HashMap`，重启后为空。

因此会出现：

1. panel 重启，子进程仍可能活着；
2. DB 的 `scanrun.status='running'` 没有对应 watcher；
3. `/stop` 从空 registry 返回 `NotActive`；
4. 如果外部维护 workflow 用 SQL fallback 把 DB 改成 `stopped`，它不会 kill PID；
5. 如果 scanner 仍在工作，它会继续消耗 git/Kingfisher/网络；如果 scanner
   已死，DB 又可能永久停在旧状态。

该 SQL fallback 不在本 Rust 仓库的基线代码里，而是外部维护脚本/部署
workflow 的行为；它是现场证据的一部分，但不能当作 `akc-panel` 自身已实现。

这是“卡死”与“超时不生效”的第二个根因，不能靠关键词调度修复。

### 1.5 第二轮复审补充的本地阻塞与语义缺口

第一版报告把“每个外部调用有界”写得太宽。代码里至少还有这些必须处理的点：

1. **resident cat-file 没有调用级 deadline。**  
   `CatFile::open_with_options()` 使用 `Git::new()`，不是带 timeout 的
   `Git::execute()`；`next_response()` 的 `responses.recv()` 和 reader 线程
   的 header/`read_exact()` 都不能被当前 Git timeout 覆盖。HEAD 扫描可能
   在 resident cat-file 上永久等待。

2. **成功退出后的 reader join 没有上限。**  
   `Git::execute()` 在 child 已经 `wait()` 成功后仍调用
   `join_reader()`；如果子进程的后代逃逸并持有 stdout/stderr 管道，主调用
   线程仍可能永久 join。必须改为 channel + timeout，或明确 detach 并返回
   可解释错误。

3. **cleanup 没有 deadline。**  
   `CacheCleanup::join_and_sweep_with()` 逐个 `join()` cleanup thread；
   文件系统删除或挂载异常时，run 可以在所有 scan 完成后卡在清理。

4. **partial 被计入 target done。**  
   `commit_repository_scan()` 对 `Scanned(partial)` 走
   `phase.done += 1` 且 `run_done.fetch_add(1)`；当前 `target_success`
   可能会把“部分历史/Kingfisher timeout”当成成功仓库。target 计数必须
   改成真正的 `done`，partial 单独计数。

5. **panel 退出没有统一收口。**  
   `axum::serve` 没有把 SIGTERM/正常退出映射到 launcher 的 kill-all；
   `tokio::process::Child` 被 Drop 不等于进程被杀死。重启恢复不能替代
   正常 shutdown 的清理。

6. **默认值需要从实测推导。**  
   831 的 timeout 是 180 秒；第一版把默认 clone timeout 改成 120 秒会
   增加失败数。6 小时也没有经过当前 500 仓数据 P95 验证，可能造成正常
   长任务频繁 shortfall。默认值必须标注为“初值”，并由生产采样校准。

## 2. 目标不变量

### I1 运行有界

每个 run 存在 `run_deadline`。到达时必须停止新 discovery/新扫描，给 in-flight
一个固定 grace，然后写入确定终态；不能无限 `join()`。

### I2 仓库有界

每个仓库存在 `repo_deadline`。单个仓库不能因为多个串行阶段叠加而无限占用
history worker。该不变量只有在 P0 的 cat-file/reader/cleanup/子进程终止
完成后才是硬保证；在此之前，panel 的 run deadline 是最终保险。

### I3 失败可释放

clone timeout、TLS、refs、Kingfisher timeout、panic 都是该仓库的终态；
worker 必须释放并继续，不能因为一个失败中断整批。

### I4 目标和覆盖分开

`target_first` 到达 `done >= target_success` 即停止新扫描；
`coverage_first` 是校准/覆盖模式，允许目标后继续 discovery-only，
但不能偷偷 clone/scan 新仓库，也不能把 accepted 数量冒充 done。

### I5 重启可收敛

panel 重启后，每个 `running/stopping` scanrun 必须被：
- 重新附着到一个存活 scanner；或
- 杀掉进程树并写成 `partial/failed`；
- 若 `pipeline_done` 已写入，则 ingest 后按真实结果完成。

不能留着 `running` 行让 active-run 配额永久阻塞。

### I6 可观测

每个活跃仓库至少有一个周期 heartbeat，包含 `repo/stage/elapsed/deadline`。
面板可以区分“正在慢克隆”和“没有进程”。

## 3. 推荐算法：Bounded Scan Transaction

### 3.1 先修可终止性，再修预算

必须分成两个优先级，不能把只在阶段之间检查的 deadline 当成硬 deadline：

**P0：让调用可终止**

- run 级 panel deadline；
- `CatFile` 请求/读 header/`read_exact` 的 deadline；
- `Git::join_reader()` 的有界等待；
- cleanup `join()` 的有界/可放弃路径；
- discovery `max_rounds=0` 的 run deadline 截断；
- 单一进程树模型：scanner 及其所有 git/Kingfisher/cat-file 后代可被
  panel 一次杀掉；
- startup recovery、正常 shutdown、heartbeat、终态语义。

**P1：在 P0 完成后增加仓库/阶段预算**

- `repo_timeout_s` 只作为阶段切点和日志字段；
- 单个低层调用已经能被取消后，才能把 repo deadline 说成“硬”；
- 在此之前，`repo_timeout_s` 只能降低等待，不能保证“最多 N 秒”。

### 3.2 三个时间量

```text
run_deadline  = run_start + max_run_s
repo_deadline = repo_start + repo_timeout_s
stage_deadline = min(now + stage_budget, repo_deadline, run_deadline)
```

初值（必须由 500 仓生产数据校准，不能当永久常数）：

```text
max_run_s          = 28800   # 8 小时；panel/run 可覆盖；不是 6h 猜测值
repo_timeout_s     = 900     # 15 分钟；P1 才作为软预算
clone_timeout_s    = 180     # 保留现有默认；120 只作为单次 run 的显式覆盖
ref_timeout_s      = 120     # 大仓库 merge-base 不要用 30s 卡死
kingfisher_timeout_s = 180   # 单次 Kingfisher 上限
heartbeat_s        = 15
progress_timeout_s = 600     # 10 分钟没有任何 heartbeat 视为失联
stop_grace_s       = 5       # SIGTERM 到 SIGKILL
kill_grace_s       = 30      # 整 run 清理的外部观察窗口
```

解释：`repo_timeout_s=900` 不是让每个仓库都跑 15 分钟，而是给 P1 阶段一个
可观测上限；P0 的最终硬保险是 panel `run_deadline` 加进程树终止。8 小时
默认值也要经过生产 P95 校准；如果产品明确接受短供，可以调低，但必须显示
`partial/shortfall`。

### 3.3 仓库阶段选择（P1，在 P0 可终止之后）

```text
fn scan_repo(repo, run_deadline):
    started = now()
    deadline = min(started + repo_timeout_s, run_deadline)
    check("mark_started")

    check("clone")
    cached = ensure_history_cache(timeout = clone_timeout_s)
    if deadline_exceeded: return TimedOut(stage="clone")

    check("ref")
    sha = rev_parse(timeout = ref_timeout_s)
    if deadline_exceeded: return TimedOut(stage="ref")

    check("range")
    since = resolve_range(timeout = ref_timeout_s)
    if deadline_exceeded: return TimedOut(stage="range")

    check("scan")
    result = kingfisher(timeout = kingfisher_timeout_s)
    if deadline_exceeded: return TimedOut(stage="kingfisher")

    return Scanned(result)
```

实现要点：

- 低层已有的 `Git::Timeout` / Kingfisher timeout 必须保留；
- `repo_deadline` 是阶段之间的统一切点，防止“clone 120s + ref 120s +
  Kingfisher 180s + ... = 多个预算相加”；
- 每次终止都写结构化 `stage`，不能只写一个字符串；
- `TimedOut` 不重试，不把 `accepted` 当成功；
- P1 只依赖 P0 已完成的低层 timeout/进程 supervisor 来实际打断阻塞；
- 阶段之间的检查只用于快速返回和记录，不单独宣称“硬有界”。

### 3.4 运行截止

```text
fn run_pipeline:
    started = now()
    run_deadline = started + max_run_s
    ctx = ScanContext { run_deadline, repo_timeout_s }
    workers = start_workers(ctx)
    discovery = start_discovery(run_deadline)

    produced = discovery.produce_until_any:
        accepted >= max_repos
        or target_done >= target_success
        or run_deadline reached
        or supply_exhausted

    admission.close()
    workers.request_stop_when(run_deadline reached)
    scan = workers.finish_with_deadline(run_deadline + kill_grace_s)

    status = classify(status, scan, produced, run_deadline)
    write_pipeline_done_always(status, completion_reason, shortfall)
```

`finish_with_deadline` 的语义不是无限等待线程，而是：

- 先让 worker 在两次仓库之间看到 stop；
- 对正在执行的仓库使用低层 timeout 和 P1 repo 切点；
- 超过 `run_deadline + kill_grace` 后由 panel `watch_child` 杀整棵进程树；
- CLI 若能正常返回，必须写 `pipeline_done`；若被 SIGKILL，由 panel
  watcher 写终态，不能留 `running`。

### 3.5 目标停止和短供

```text
target_done = count(repo.status == done && !partial && !error)
shortfall   = max(0, target_success - target_done)
```

当前实现需要先修正：`crates/akc-cli/src/pipeline.rs:2495` 对
`Scanned(partial)` 也递增 `done/run_done`。修订后必须把
`done/partial/failed/skipped/queued` 分开计数，并在 API 中分别暴露；
partial 不能计入 target done。

- `target_first`：
  - `target_done >= target_success` -> `completed/target_reached`；
  - `accepted >= max_repos && target_done < target_success`
    -> `partial/replacement_budget_exhausted`；
  - discovery 无新候选 -> `partial/supply_exhausted`；
  - 到达 run deadline -> `partial/run_deadline_exceeded`。
- `coverage_first`：
  - 目标达成后只做 discovery-only，不 clone/scan；
  - 覆盖预算耗尽 -> `partial/coverage_budget_exhausted`；
  - 不能把“所有词搜过”报告成“目标仓完成”。

### 3.6 family 失败快速止损

关键词调度的既有 family gate 继续保留，但扫描层增加一条简单规则：

```text
if family is blocked:
    queued candidate -> SkippedFamilyCircuit
    no repo_scan_start
    no clone timeout consumed
if family timeout-like failures >= family_timeout_limit:
    block future admissions for family_block_rounds
```

现有的 `FamilyGate` 实现已经把 timeout/TLS 分类和 worker 前检查接上了；
本设计补的是：

- 重启后从持久化 family 状态恢复 blocked 集合（如果没有持久化，至少保留
  当前 run 的 gate）；
- 被 gate 拦截的候选计入 `skipped`，不能计入 `failed` 或 `accepted`；
- `SkippedFamilyCircuit` 不启动 clone，不占 worker 的 180 秒。

## 4. 面板 watchdog 与进程树

### 4.1 运行 watchdog

`RunWatcher` 已有 run timeout 和 ingest failure 处理，但默认 timeout 为零，
且 deadline 被统一映射为 `failed`。改为：

- `PanelConfig::run_timeout` 默认 `Some(8h)`，环境变量可覆盖；
- `ScanRequest` 允许每次 run 指定 `max_run_s`（面板默认 8h，最大 24h）；
- `watch_child` 同时检查：
  - `run_deadline`；
  - `last_progress_at`；
  - 连续 ingest failure。

状态语义：

```text
operator stop        -> stopped
run deadline         -> partial / run_deadline_exceeded
progress timeout     -> partial / run_stalled
orphan recovery      -> partial / orphaned_run_recovered
no usable result     -> failed
```

不能继续使用 `forced_error -> ("failed", error)`；否则一个已经扫描了 253 个
仓库、只是没达到 500 的 run 会被显示成“failed”，丢失 partial 事实。

`progress_timeout_s` 只应由“没有任何 heartbeat”触发，不能把“没有发现命中”
误判成卡死；因此需要由 CLI 定期发出 `pipeline_heartbeat`/`scan_heartbeat`。
heartbeat 必须覆盖 discovery、clone、ref、cat-file、Kingfisher 和 cleanup
等待，不能只在阶段切换时发一次。

### 4.2 进程树模型

当前 `terminate()` 在 Unix 只 `start_kill()` 直接 scanner；git 和 Kingfisher
各自建立 process group。修复：

```text
规则 1：scanner 是 run 唯一的进程组组长。
  Unix: CliLauncher 启动 scanner 时 process_group(0)。
  低层 git/Kingfisher/cat-file 不再各自 process_group(0)，
  默认继承 scanner 的组；否则 kill(-scanner_pid) 不覆盖它们。

规则 2：per-repo timeout 只杀当前子进程树，不能杀整个 scanner 组。
  Unix: 通过 /proc 枚举 child 的后代并逐个 kill；或让每个 worker/repo
  有独立的 supervisor 进程组。不能简单 kill(-scanner_pid)。

规则 3：run deadline / operator stop 由 panel 杀 scanner 整组：
  Unix: kill(-scanner_pid, SIGTERM)，wait stop_grace_s，再 SIGKILL。
  Windows: taskkill /PID <pid> /T /F 后等待并验证。
```

如果继续保留低层的独立 process group，则必须建立
`ProcessRegistry { pid, pgid, start_ticks, run_token, stage }`，在 per-repo
timeout 时逐个 group 杀掉；不能只写一条 `kill(-scanner_pid)`。

无论采用哪一种，必须有：

- 两个并发 run 的隔离测试；
- `terminate_target`、`identity_check`、`kill_stage` 审计事件；
- 对 PID 复用同时校验启动时间/run token，不能只看 `cmdline`；
- 禁止 `pkill -f`。

### 4.3 启动恢复

不能在 `bootstrap::reconcile()` 的数据库事务里做 `recover_scanruns`：
那里在 `AppState::postgres()` 之前，没有 launcher，也不能把已有 PID 变回
`tokio::process::Child`。应放在 AppState/launcher 构造之后、HTTP listen
之前，或使用独立的 PID watcher。

```text
for run in scanrun(status in queued/running/stopping):
    if run.pid is alive and identity_check(pid, run_token, start_ticks):
        if status == running:
            reattach a PID watcher; do not start a second process
        if status == stopping:
            kill run process group and finalize stopped
    else:
        if events.jsonl contains pipeline_done:
            ingest events/report and finalize from pipeline_done
        else if status == queued:
            status = failed / stale_queued
        else if run is stopping:
            status = stopped
        else:
            status = partial
            error = "orphaned scanrun recovered at panel startup"
```

安全条件：

- 必须确认 PID 确实属于本 run 的 scanner；PID 可能被复用；
- 不能用模糊关键词杀掉所有 `gitee-key-scan`；
- 恢复/清理都要写 audit 和 event，便于解释状态变化。
- 多个 panel 实例/并发恢复必须有 advisory lock 或 lease，避免两个 watcher
  同时处理一个 run；恢复器本身不能持有数据库事务等进程退出。
- `pipeline_done` 优先于“PID 已死”的失败判断；否则会覆盖已完成结果。
- panel 正常 shutdown 也要调用 `launcher.shutdown_all()`；不能只依赖
  startup recovery 补历史。

## 5. 可执行伪代码（选择批次和停止）

这里的“批次”指扫描调度，不是关键词 batch：

```text
fn admission_enqueue(repo, now):
    if now >= run_deadline:
        mark stop_reason = "run_deadline_exceeded"
        return Stop
    if target_done >= target_success:
        mark stop_reason = "target_reached"
        return Stop
    if accepted >= max_repos:
        mark stop_reason = "admission_budget_exhausted"
        return Stop
    if duplicate(repo) or covered(repo):
        skipped += 1
        return Skipped
    if family_blocked(repo.family):
        skipped += 1
        return SkippedFamilyCircuit
    return Enqueue

fn worker_loop(worker, now):
    while now < run_deadline:
        repo = recv_or_idle(100ms)
        if none: continue
        if run_deadline reached:
            commit_queue_discard(repo, "run_deadline_exceeded")
            break
        if family_blocked(repo.family):
            commit_skipped(repo, "family_circuit_open")
            continue
        outcome = scan_repo(repo, min(run_deadline, repo_started + repo_timeout))
        commit(outcome)
        if outcome is failure:
            family.record_failure(outcome.kind)
        if outcome is partial:
            partial += 1
        if target_done >= target_success:
            request_stop("target_reached")
    return
```

`commit_skipped`/`commit_queue_discard` 必须发出 `repo_skipped` 事件；
family circuit 的已接纳但未启动仓库不能伪装成普通的 `repo_scan_done`，
更不能产生一个没有 `repo_scan_start` 的成功记录。

## 6. 配置和默认值

### 6.1 新增配置

| 配置 | 默认 | 边界 | 说明 |
|---|---:|---:|---|
| `max_run_s` | 28800（8h，初值） | 60..86400 | run 绝对预算；0 仅允许显式关闭 |
| `repo_timeout_s` | 900 | 30..1800 | P1 单仓预算；P0 由进程树硬终止兜底 |
| `clone_timeout_s` | 180 | 30..1800 | 保留现有默认；120 只作为显式 run 覆盖 |
| `ref_timeout_s` | 120 | 10..300 | ref/merge-base 预算；不要对 big repo 用 30s |
| `kingfisher_timeout_s` | 180 | 30..1800 | 单次 Kingfisher |
| `heartbeat_s` | 15 | 5..60 | 扫描心跳 |
| `progress_timeout_s` | 600 | 60..3600 | 无 heartbeat 的失联阈值 |
| `stop_grace_s` | 5 | 1..30 | SIGTERM 到 SIGKILL 的进程 grace |
| `kill_grace_s` | 30 | 5..300 | run watchdog 的外部观察窗口 |
| `family_timeout_window` | 8 | 4..32 | family 失败窗口 |
| `family_timeout_limit` | 2 | 1..8 | 打开 circuit |
| `family_block_rounds` | 16 | 1..128 | 阻断时长 |

### 6.2 兼容旧配置

- `run_timeout_s=0` 旧语义是“禁用”；新版本只允许在显式管理员配置下禁用，
  默认必须非零。
- 旧 run 的 `params_json` 没有新字段时，按默认值处理；不能因为迁移失败
  阻塞历史记录。
- `target_first` 仍是生产默认；`coverage_first` 仅在校准/显式覆盖时启用。

### 6.3 面板配置

`deploy/.env` 增加：

```dotenv
PANEL_RUN_TIMEOUT_SECS=28800
PANEL_SCAN_PROGRESS_TIMEOUT_SECS=600
```

这两个变量必须写入 `deploy/.env.example`、部署文档和 compose 环境映射；
否则代码有默认值但生产仍可能被旧 compose 覆盖成关闭。

## 7. 数据模型与持久化

### 7.1 `scanrun`

新增 nullable 字段（migration `0005_scan_liveness.sql`）：

```text
run_deadline_at    timestamptz
last_progress_at   timestamptz
last_heartbeat_at  timestamptz
stop_reason        text NOT NULL DEFAULT ''
active_repo        text NOT NULL DEFAULT ''
active_stage       text NOT NULL DEFAULT ''
pid_start_ticks    bigint                 -- Unix /proc 启动时间，防 PID 复用
run_token          text NOT NULL DEFAULT '' -- 子进程环境变量中的随机 run token
```

兼容策略：

- 全部带默认值/可空，旧行可直接读；
- 旧 `progress_json` 仍是权威的实时进度；
- `stop_reason` 是唯一权威的终止原因，至少区分 `target_reached`、
  `run_deadline_exceeded`、`run_stalled`、`replacement_supply_exhausted`、
  `operator_stopped`、`orphaned_run_recovered`；
- `completion_reason` 与 `stop_reason` 不能各自成为第二套真相；API 只暴露
  一个权威字段，另外一个只作为兼容别名；
- 不改 `keyword-engine.json` 的任何字段；关键词状态与扫描状态解耦。

参数链路必须完整：`ScanRequest -> RunParams -> build_scan_command ->
CLI args -> PipelineParams`。`max_run_s`/`repo_timeout_s` 若只在 panel
结构体里出现、没有进入命令和 `MANAGED_OPTIONS`，会被静默忽略，不能算实现。

### 7.2 事件

新增或补齐：

```text
pipeline_heartbeat   { run_id, elapsed_s, discovery_stage, active_workers,
                       accepted, done, failed, skipped, shortfall }
scan_heartbeat       { repo, stage, elapsed_s, deadline_s, attempt }
repo_timeout         { repo, stage, elapsed_s, deadline_s, kind }
pipeline_done        { status, completion_reason, shortfall, ... }  # 所有正常退出都写
```

`scan_heartbeat` 只含仓库名和阶段，不含 raw key、token、文件内容。

### 7.3 API

`GET /api/runs/{id}` 增加（或放入 `progress`）：

- `deadline_at`
- `last_progress_at`
- `active_repo`
- `active_stage`
- `completion_reason`

前端必须能解释“运行中”“超时短供”“操作员停止”，不能把这些都显示成
同一个“已停止”。

`schema_is_current()` 目前只是 warning；一旦代码读取新列，部署必须先执行
`akc-panel migrate`，否则新版本不能在旧 schema 上启动。迁移失败要 fail-fast，
不能带着缺列运行。

## 8. 极端测试矩阵

| # | 场景 | 预期断言 |
|---:|---|---|
| 1 | 1073 词、零供给、target 500 | 不无限循环；到达 supply/deadline 后 `partial`；queries、skipped、shortfall 可解释；不把 0 仓库报告成 completed |
| 2 | 高命中 + 大量低命中词 | 高命中词有温和加权，但低命中词仍有轮转；不影响扫描生命周期 |
| 3 | 时间范围/star/fork/created 变化 | context 重置；旧命中率不用于新上下文 |
| 4 | 补词插入 | 补词进入 probe 队首；不能只有补词才能被搜到 |
| 5 | target 提前达成 | 达到 500 done 后停止新 discovery/scan；in-flight 在 grace 内完成；不继续 clone 第 501 个新仓库 |
| 6 | 重复/covered/过滤 | 同一仓库只接纳一次；covered 只增 skipped；不增 accepted/done |
| 7 | 单仓 clone timeout | 该仓在低层 timeout + P1 repo 切点内结束；下一个仓库开始；family 计数更新；每个已 start 仓库都有终态 |
| 8 | family 前两次 timeout | 后续已排队候选在 clone 前变 `SkippedFamilyCircuit`；不产生 `repo_scan_start`；block 到期不能批量放行；若没有 probe 状态，至少受 `max_family_inflight` 约束并记录缺口 |
| 9 | 831 重放：253 start/55 timeout/21 TLS | 所有 start 有终态；在 8h deadline 前后明确结束；57+ 失败有结构化 kind；无 11h 无终态 |
| 10 | panel 在 run 中重启 | 启动后无幽灵 running；live PID 重新附着或被杀；`/stop` 能结束；active-run 配额释放 |
| 11 | row 的 pid 已死但 DB running | 启动恢复写 `partial/orphaned_run_recovered`；不覆盖已有 `pipeline_done` |
| 12 | Unix 子进程树 | scanner、git、Kingfisher 全部消失；无孤儿进程；状态为 stopped/partial，不是永久 running |
| 13 | 无 heartbeat 10 分钟 | panel watchdog 在 `progress_timeout + grace` 内杀进程树；报告 active repo/stage |
| 14 | 事件写入失败/半行 | 不伪造 stats；重试有上限；最终写 failed/partial 并保留错误 |
| 15 | worker panic / kill -9 | 单仓失败不影响其他仓；整 run 有确定终态 |
| 16 | 清理线程慢/失败 | cache cleanup 不阻塞 run 的核心终态；residual 单独报告 |
| 17 | 跨进程恢复 | feedback ledger 半行、重复 replay、先失败后成功都幂等；不丢 scan 结果 |
| 18 | 500 仓 1 天冷门、max_repos=600、target=500 | 能完成则 completed；不能完成则 `partial/shortfall`，不能无限等；用户能看到失败分类和剩余预算 |
| 19 | resident `git cat-file` 不响应 | 调用在 cat-file deadline 内失败并杀子进程；worker 可继续；不会卡在 `responses.recv()` |
| 20 | git 主进程已退出但逃逸后代持有 stdio | `join_reader` 有界返回错误/部分输出；run 可终态；无永久 join |
| 21 | cleanup 线程永久阻塞 | run 达到终态，最多在 cleanup grace 后写 residual；不能因为清理阻塞 pipeline_done |
| 22 | discovery 卡住、scan 正常 | discovery heartbeat/deadline 触发；不误杀健康 scan；终态为 discovery_timeout/partial |
| 23 | partial Kingfisher/历史范围 | `done` 不增加；`partial` 单独增加；target 不以 partial 达成 |
| 24 | target 达成时已有 queued accepted | 队列中的未启动仓库逐个发 `repo_skipped/queue_discarded`；不静默丢失，不产生无 start 的 done |
| 25 | panel 正常 SIGTERM shutdown | scanner 进程树被杀死；DB 写 stopped/partial；重启无幽灵 |
| 26 | PID 复用 / 两个并发 run | 不能误杀其他 run 或复用 PID；两个 run 的进程组/终端原因隔离 |
| 27 | 旧 scanrun null deadline / 旧事件无 heartbeat | 有兼容窗口；不会因升级误杀；旧 row 可 finalize |
| 28 | 长单仓本地扫描 | 每 15s 有 scan_heartbeat；progress watchdog 不会误判为无进程 |

测试实现建议：

- 用 `FakeGit`/脚本化 `Kingfisher` 模拟 180 秒超时，测试 timeout 用秒级；
- 用临时目录、假 PID、fake child 和 fake clock 测进程树/deadline，不依赖生产；
- `CatFile` 用不返回 header 的假进程；`join_reader` 用逃逸后代持有 pipe 的假 git；
- 生产验收只看真实面板 API + GitHub Action，不在本地跑 Docker；
- 每个测试都记录 `completion_reason` 和 `shortfall`，不能只看进程退出码。

## 9. 分阶段实施顺序

### Phase 0：观测和回归夹具

- 增加 `scan_heartbeat`、`pipeline_heartbeat`、`repo_timeout` 事件；
- 增加统计字段和 fake slow scanner、fake cat-file、fake escaped child；
- 先只读验证 831 式数据可被还原。

### Phase 1：可终止性 P0

- `CatFile` deadline、`Git::join_reader` 有界等待、cleanup 有界等待；
- discovery `max_rounds=0` 的 run deadline 截断；
- 统一进程树 supervisor 和 per-repo timeout 杀树；
- panel run deadline、heartbeat、正常 shutdown、startup recovery；
- 增加 `run_deadline_exceeded`、`run_stalled`、`orphaned_run_recovered`；
- 所有正常退出写 `pipeline_done`。

### Phase 2：target/partial/queue 语义 P0

- `done/partial/failed/skipped/queued` 分离；
- partial 不计入 target；
- target 达成时 drain queued accepted，逐个写 skip/abort 事件；
- `/stop`、deadline、orphan recovery、真正 failed 的状态区分；
- `completion_reason` 收敛为一个权威字段。

### Phase 3：面板数据/API 和 P1 预算

- `0005_scan_liveness.sql`；
- RunView/progress/前端显示 deadline、active repo、terminal reason；
- 历史行兼容；
- 配置文案说明 `run_timeout=0` 只供显式关闭。
- 在 P0 已能硬终止之后，接入 `repo_timeout_s` 和阶段统计；
- `ScanRequest -> RunParams -> build_scan_command -> CLI -> MANAGED_OPTIONS`
  全链路校验。

### Phase 4：生产验收

- 先在 20 仓做回归；
- 再跑 1 天冷门 500 仓，target 500；
- 断言没有 `running` 超过 `max_run_s + progress_timeout`；
- 断言每个 start 有终态，所有失败有结构化 kind；
- 检查是否出现 `shortfall`，不能把 shortfall 当 success。

## 10. 风险与边界

| 风险 | 影响 | 处理 |
|---|---|---|
| `max_run_s` 太低 | 正常大仓被截断，shortfall 增加 | 8h 只是初值；按 500 仓 P95 调整；面板显式显示 shortfall |
| `repo_timeout_s` 太短 | 个别大仓无法完整扫描 | 900s 只是 P1 上限；大仓 run 可提高；超时写 partial，不伪造覆盖 |
| 进程组 kill | 可能误杀同组其他进程 | scanner 作为唯一 run 组组长；per-repo 用后代 supervisor；只杀本 run，不用 `pkill -f` |
| PID 复用 | 重启恢复误杀无关进程 | 校验 `/proc/<pid>/cmdline` + start_ticks + run token；Windows 用同等身份校验 |
| heartbeat 过多 | 事件文件膨胀 | 15s 一次，仅活跃 run；旧事件保留策略不变 |
| 迁移失败 | 面板启动阻塞 | 新列 nullable/default；migration 失败必须 fail-fast 并保留旧 DB |
| context/family 状态重置 | 保护效果退化 | 只在 run 内 gate 时明确说明；若做持久化，需从已有 scheduler 状态加载 |

算法边界：

- **算法核心**：deadline、repo budget、failure taxonomy、target/shortfall 语义；
- **生命周期补丁**：process group、startup recovery、watchdog、DB/API；
- **不属于本次**：关键词 UCB/汤普森重写、同义词扩展、放宽过滤条件、
  clone 全历史“优化”到克隆整个项目。

## 11. 产品判断：目标 500 后是否继续 discovery-only 用完全部词

建议：**日常生产不要把“目标 500 后继续 discovery-only 跑完全部词”作为默认行为。**

理由：

1. 500 仓目标是产物目标；全覆盖词是校准目标，两者成本和语义不同。
2. 目标已达成后继续搜索，只增加 API/时间成本，不增加本次扫描仓库数；
   用户会误以为“任务还在跑”是卡死。
3. 低命中词公平性应由调度器保证，不应通过“无限延长 run”实现。

推荐产品形态：

- 生产默认 `target_first`：达到 target 立即停止新 scan，允许 in-flight 完成；
- 单独的“关键词覆盖审计”任务使用 `coverage_first`：
  - `coverage_budget_queries=1500`；
  - `coverage_pages_per_query=1`；
  - 不 clone/scan 新仓库；
  - target 不作为成功条件；覆盖完成或预算耗尽后写
    `coverage_budget_exhausted`；
- 500 仓 + 1 天冷门的日常任务，如果供给不足，输出
  `partial` + `shortfall` + 失败族报告，不自动无限补词。

这能同时满足用户的三条原始要求：

- 高命中词可以温和多用；
- 未使用词有首轮机会；
- 低命中词不饿死；

而不破坏“目标停止”和“运行可终止”这两个生命周期约束。

## 12. 复审检查清单

独立复审请确认：

1. 是否接受“831 已证明扫描层没有单仓未收尾，但 11 小时没有完全归因；主要结构性原因是 run 无终止点、discovery/queue 和本地阻塞”的判断；
2. 是否接受 `CatFile`、`join_reader`、cleanup、discovery 的 P0 阻塞必须先修；
3. 是否接受“scanner 唯一 run 进程组 + per-repo supervisor/后代清理”的进程树模型；
4. 是否接受 startup recovery 必须在 AppState/launcher 之后，而不是 `bootstrap::reconcile` 事务内；
5. `max_run_s`/`repo_timeout_s`/clone/ref/heartbeat 默认值和边界是否安全；
6. `partial/run_deadline_exceeded` 与 `failed` 的语义是否清楚，partial 是否已从 target done 排除；
7. 是否会把 `target_first` 的短供误报成 completed，queued accepted 是否都有终态；
8. 测试矩阵是否覆盖 831 重放、cat-file、join_reader、cleanup、面板正常 shutdown/重启、孤儿进程、PID 复用、无 heartbeat、500 仓 1 天冷门；
9. 是否破坏了旧 `keyword-engine.json`、旧 scanrun 和旧 API；
10. 分阶段实施是否存在不可逆迁移或生产竞态。

复审通过后，按 Phase 0 → Phase 1 → Phase 2 → Phase 3 → Phase 4 实施；未通过则先修订本报告，不直接改代码。

## 13. 当前实现记录（2026-12-12，本地验证）

第二轮独立聊天已 `APPROVE`，允许进入实现。当前本地工作树已落地的 P0/P1
核心项：

- `RunParams`/CLI/panel `ScanRequest` 新增 `max_run_s`、`repo_timeout_s`、
  `heartbeat_s`、`progress_timeout_s`，并从 panel 命令链路传到 CLI。
- 默认整 run deadline 为 8 小时；面板与 CLI 都能感知，deadline 走
  `partial/run_deadline_exceeded`，不再统一写 failed。
- scan worker 有周期 `scan_heartbeat`；面板对事件文件无更新执行
  `run_stalled` watchdog（默认 600 秒，签名/配置可调）。
- Unix scanner 使用独立 run process group；面板终止时递归清理 scanner
  后代，Windows 保留 `taskkill /T`。
- `CatFile::next_response` 增加 response timeout；`Git::execute` 的 reader
  等待改为有界 channel wait；cleanup join 有 30 秒上限。
- panel 启动后清理旧 `queued/running/stopping` scanrun，校验 pid 命令行与
  run id 后杀进程树，并写 terminal 状态；防止幽灵 running。
- partial scan 不再递增 target `done/run_done`。
- `deploy/.env.example`、`compose` 和部署文档已同步 8h/600s 配置。

已运行且有意义的验证：

- `cargo check -p akc-core -p akc-cli -p akc-panel`
- `cargo test -p akc-cli --lib`：47 passed
- `cargo test -p akc-panel --lib`：221 passed
- `cargo test -p akc-git --tests`：全部 passed
- `cargo test -p akc-panel --test run_ingest`：19 passed

已知未完成/未声称：

- `repo_timeout_s` 仍是 P1 的阶段切点，不是对所有低层调用的独立硬取消；
- panel 重启后的 PID 重新附着没有实现，当前选择安全地终止孤儿并写
  partial；
- 全 workspace 的 `differential_head_candidates_match_python_030` 仍有既存
  reasons 差异，与本次生命周期改动无关；
- 尚未部署到生产，也未启动新的 500 仓面板任务。
