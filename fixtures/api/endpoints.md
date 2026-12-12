# Gitee Key Scanner 面板 API 契约（0.3.0 / `e2911a8`）

本文件冻结 0.3.0 面板 HTTP 契约。**方法/路径/参数/请求体以 `openapi.json` 为准**；
由于 FastAPI 处理器返回普通 `dict`，OpenAPI 的响应 schema 是
`{"additionalProperties": true}`，所以**响应形状与错误码以本文件的实测记录为准**。

来源与导出细节见 `README.md`。

## 0. 总览

| 项 | 值 |
|---|---|
| 基线提交 | `e2911a8`（`baseline: snapshot before GitLab multi-platform implementation`） |
| 包版本 | 0.3.0（`pyproject.toml`）；OpenAPI `info.version` 为历史常量 `"0.1.0"` |
| 端点组 | **14** |
| 路径数 | **38** |
| 方法级端点数 | **44** |
| OpenAPI 文档 | OpenAPI 3.1.0，`fixtures/api/openapi.json`（38,243 字节） |
| 组件 schema | 12 个（仅请求体/422，响应体未建模） |
| 认证 | 会话 Cookie `panel_session` + CSRF 双提交 |
| 内容类型 | 请求/响应 `application/json`；SSE `text/event-stream; charset=utf-8`；导出 `text/csv; charset=utf-8` |

### 0.1 端点组计数

| # | 组 | tag | 端点数 |
|---|---|---|---|
| 1 | health | `health` | 1 |
| 2 | auth | `auth` | 5 |
| 3 | dashboard | `dashboard` | 2 |
| 4 | events | `events` | 1 |
| 5 | runs | `runs` | 9 |
| 6 | schedule | `schedule` | 3 |
| 7 | findings | `findings` | 7 |
| 8 | repositories | `repositories` | 2 |
| 9 | keywords | `keywords` | 5 |
| 10 | meta | `meta` | 3 |
| 11 | validations | `validations` | 1 |
| 12 | revalidation | `revalidation` | 2 |
| 13 | settings | `settings` | 2 |
| 14 | audit | `audit` | 1 |
| | **合计** | | **44** |

### 0.2 认证与 CSRF

- 会话：Starlette `SessionMiddleware` 签名 Cookie，名称 `panel_session`，`SameSite=Lax`，
  `HttpOnly`，`Max-Age=604800`（7 天），`Secure` 由配置 `cookie_secure` 决定（默认 `false`）。
- CSRF：Cookie `panel_csrf`（非 `HttpOnly`）+ 请求头 `X-CSRF-Token` 双提交，
  `secrets.compare_digest` 比较，Cookie 与头都缺失/不相等即拒绝。
- 先调用 `GET /api/auth/csrf` 获取 token 与 Cookie；它同时建立匿名会话。
- **所有** `POST/PUT/PATCH/DELETE /api/*` 都受 CSRF 中间件保护；中间件的豁免列表是
  `/api/auth/csrf` 与 `/api/health`（这两个路径都没有写方法，所以豁免实际不会被用到）。
  因此 `POST /api/auth/login`、`POST /api/auth/logout` 也需要 CSRF 头。
- 登录成功会**轮换**会话与 CSRF token（响应里的 `csrf_token` 与新的 `panel_csrf` Cookie）；
  之后必须使用新 token，旧 token 立即失效。
- 登录失败限流：按客户端 IP（优先取 `X-Forwarded-For` 第一段，否则 TCP peer）
  60 秒内 5 次失败后，第 6 次（包括正确密码）返回 `429 {"detail":"too many login attempts"}`；
  成功登录会清零该 IP 的失败计数。
- 需要登录的端点返回 `401 {"detail":"authentication required"}`；
  会话中的用户已不存在 → `401 {"detail":"session user no longer exists"}`；
  密码变更导致签名失效 → `401 {"detail":"credentials changed; please sign in again"}`。
- `GET /api/auth/csrf`、`GET /api/health`、`POST /api/auth/login`、
  `POST /api/auth/logout` 是不需要已登录会话的端点（后两者仍需要 CSRF）。
- 默认 `TrustedHostMiddleware` 允许 `localhost,127.0.0.1,testserver`；
  其他 `Host` 头返回 `400 {"detail":"Invalid host header"}`。

### 0.3 错误封装

- 业务错误：HTTP 状态码 + `{"detail": "<english message>"}`。
- 参数校验：`422 {"detail":[{"type","loc","msg","input","ctx"?}]}`（Pydantic/FastAPI 默认）。
- CSRF：`403 {"detail":"CSRF token missing or invalid"}`。
- 错误 `detail` 保持 0.3.0 英文原文；中文只在前端 labels 映射。
  `run.error`、`summary` 等扫描产物中的中文原样保存。
- 未声明的状态码（401/403/404/409/429/500）**没有**出现在 OpenAPI `responses` 中，
  这是 0.3.0 的既有事实，不是本夹具漏记。

### 0.4 分页

分页响应统一为：

```json
{"items": [], "total": 0, "page": 1, "page_size": 20}
```

- `page` 从 1 开始；偏移 = `(page - 1) * page_size`。
- `total` 是过滤后的总行数；`findings`/`validations` 在 `dedupe=key` 时
  `total` 是去重后的数量（不是 SQL 行数）。
- 超出范围的 `page` 返回空 `items`，不报错。
- 非法 `page_size`/`page`/`limit` 返回 422。

| 端点 | 参数 | 默认 | 上限 | 备注 |
|---|---|---:|---:|---|
| `GET /api/runs` | `page_size` | **20** | 200 | `page` 默认 1 |
| `GET /api/findings` | `page_size` | **50** | 200 | 内存排序/去重后分页 |
| `GET /api/audit` | `page_size` | **100** | 500 | |
| `GET /api/repositories` | `page_size` | **50** | 200 | |
| `GET /api/runs/{run_id}/events` | `limit` | **500** | 2000 | 无 `total`/`page`，只有 `items` |
| `GET /api/validations` | `page_size` | 50 | 200 | 0.3.0 同类列表 |
| `GET /api/keywords` | `page_size` | 50 | 200 | 0.3.0 同类列表 |

### 0.5 JSON、时间与脱敏

- 模型字段（`created_at`、`first_seen_at`、`last_login_at`、`run.*_at` 等）由
  FastAPI 序列化为 ISO-8601 UTC 字符串，带微秒并以 `Z` 结尾，例如
  `"2026-12-06T02:22:46.039257Z"`。
- 代码里直接生成的字符串时间保留生产者格式：`/api/health.checked_at` 形如
  `"2026-12-06T02:22:46.039+00:00"`；`/api/schedule.next_run_at`/`last_run_at`
  为面板本地时区（如 `+08:00`）；`/api/keywords/live.updated_at` 为 `+00:00`。
- 可空时间字段显式返回 `null`，不是空字符串。
- 查找结果里的 `raw_key` 永远是脱敏值（等于 `masked_key`）；只有
  `POST /api/findings/{id}/reveal` 与 `GET /api/findings/export?masked=false`
  返回原始 Key，且两者都会写审计、需要 CSRF（导出即使是 GET 也需要）。
- 响应中的 `run_dir`/`out_dir`/`state_db`/`db_path` 等是面板主机绝对路径，
  0.3.0 原样返回。

### 0.6 SSE 通用帧

两种 SSE 都是 `text/event-stream; charset=utf-8`，响应头：

```
Cache-Control: no-cache
Connection: keep-alive
X-Accel-Buffering: no
```

都没有 `retry:` 字段；空闲 15 秒发送注释心跳 `: heartbeat\n\n`。
帧分隔符固定为 `\n\n`。原始字节样例：

- `fixtures/api/sse/events-stream.txt`（面板事件流）
- `fixtures/api/sse/run-events-stream.txt`（单 run 事件流）

---

## 1. health（1）

### 1.1 `GET /api/health`

- 认证：无；CSRF：不适用。
- 参数：无。
- 200：

```json
{
  "status": "ok",
  "version": "0.1.0",
  "database_ok": true,
  "disk_free_bytes": 97843408896,
  "checked_at": "2026-12-06T02:22:46.039+00:00"
}
```

- `status`: `"ok"`；数据库 `SELECT 1` 失败时为 `"degraded"`（仍是 200）。
- `version`: 历史常量 `"0.1.0"`。
- `disk_free_bytes`: `runs_dir` 所在卷剩余字节。
- 错误：无业务错误；即使 DB 不可用也返回 200。

---

## 2. auth（5）

### 2.1 `GET /api/auth/csrf`

- 认证：无；CSRF：不适用。
- 200：`{"csrf_token": "<token_urlsafe(32)>"}`。
- 副作用：设置 `panel_csrf` Cookie；因访问了 session，响应同时设置 `panel_session` 匿名会话 Cookie。
- 错误：无。

### 2.2 `GET /api/auth/me`

- 认证：需要会话。
- 200：

```json
{"id": 1, "username": "admin", "last_login_at": "2026-12-06T02:22:46.027133Z"}
```

- `last_login_at` 可为 `null`。
- 错误：`401`（三种 detail 见 §0.2）。

### 2.3 `POST /api/auth/login`

- 认证：无需已登录；CSRF：**需要**。
- 请求体：

```json
{"username": "admin", "password": "<admin password>"}
```

- 200：

```json
{"id": 1, "username": "admin", "csrf_token": "<rotated token>"}
```

- 副作用：清空并重建会话（`user_id`、`auth_sig`、`csrf_token`）；
  更新 `last_login_at`；设置新的 `panel_session` 与 `panel_csrf`；写审计 `login`。
- 错误：
  - `401 {"detail":"invalid username or password"}`，并写审计 `login.failed`、计入限流。
  - `429 {"detail":"too many login attempts"}`。
  - `403`（CSRF）；`422`（缺字段）。
- 注意：登录后必须使用响应中的新 `csrf_token`，否则后续写操作 403。

### 2.4 `POST /api/auth/logout`

- 认证：无需已登录（匿名也返回 200）；CSRF：**需要**。
- 请求体：无。
- 200：`{"ok": true}`。
- 副作用：清空会话；删除 `panel_csrf` Cookie；已登录时写审计 `logout`。
- 错误：`403`（CSRF）。

### 2.5 `POST /api/auth/password`

- 认证：需要会话；CSRF：**需要**。
- 请求体：

```json
{"current_password": "<current>", "new_password": "<new, minLength=12>"}
```

- 200：`{"ok": true, "reauth_required": true}`。
- 副作用：更新 Argon2 密码哈希；清空当前会话（必须重新登录）；写审计 `password.change`。
- 错误：
  - `400 {"detail":"current password is incorrect"}`。
  - `401`；`403`（CSRF）；`422`（`new_password` 少于 12 字符、缺字段）。

---

## 3. dashboard（2）

### 3.1 `GET /api/dashboard/summary`

- 认证：需要会话。
- 200：

```json
{
  "runs_total": 1,
  "active_runs": 1,
  "findings_total": 1,
  "survivors": 1,
  "valid": 0,
  "repositories_total": 1,
  "validations_total": 1,
  "coverage": {},
  "by_provider": [{"name": "openai", "count": 1}],
  "by_status": [{"name": "UNVERIFIED", "count": 1}]
}
```

- `runs_total`：`status != "deleted"` 的 run 数。
- `active_runs`：`queued/running/stopping`。
- `findings_total`：全部 finding 行数（含 fake）。
- `survivors`：`status == "UNVERIFIED"` 的 finding 数。
- `valid`：验证记录 `VALID`/`VALID_LIMITED` 数。
- `coverage`：最近（未删除）run 的 `summary.coverage`，没有则 `{}`。
- `by_provider`：按 finding.provider 分组，取前 12，`count` 降序。
- `by_status`：按 finding.status 分组，全量，`count` 降序；空值显示 `"unknown"`。
- 错误：`401`。

### 3.2 `GET /api/dashboard/timeseries`

- 认证：需要会话。
- 查询：`days`（int，默认 14；代码内 clamp 到 1..90，**越界不报 422**）。
- 200：`{"items":[{"date":"2026-12-04","count":0}, ...]}`，固定 `days` 项，
  从 `today-(days-1)` 到今天（UTC），按日期升序；只统计 `Finding.created_at >= start`。
- 错误：`401`；`422`（`days` 非整数）。

---

## 4. events（1）

### 4.1 `GET /api/events/stream`

- 认证：需要会话；CSRF：不适用（GET）。
- 参数：无。
- 200：`text/event-stream; charset=utf-8`。
- 首帧固定：

```
event: ready
data: {"status":"connected"}

```

- 之后只有 data-only 帧（无 `event:`/`id:` 行）：

```
data: {"topic": "run.status", "data": {"run_id": "...", "status": "running"}, "ts": 1796523767.1713805}

```

- 消息对象：`{"topic": string, "data": object, "ts": number}`；
  `ts` 是 `time.time()`（Unix 秒，浮点）。
- 订阅全部 topic（服务端 `RealtimeBroker` 无 topic 过滤）；无历史重放；
  队列容量 500，满了丢最旧一条。
- 心跳：15 秒无消息时 `: heartbeat\n\n`。
- 已发布的 topic（0.3.0）：`run.status`、`run.event`、`run.progress`、
  `finding.updated`、`validation.updated`、`coverage.updated`、`keyword.updated`、
  `schedule.updated`、`revalidation.updated`、`settings.updated`、
  `audit.updated`、`run.deleted`。
- 错误：`401`。
- 原始字节：`fixtures/api/sse/events-stream.txt`（含 ready、3 个 data-only 帧、心跳）。

---

## 5. runs（9）

Run 对象（列表项、`GET /{run_id}`、stop/retry/create 的返回值）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | string | uuid4 hex |
| `status` | string | `queued`/`running`/`stopping`/`completed`/`partial`/`failed`/`stopped`/`deleted` |
| `params` | object | `ScanRequest` 的完整 JSON（含 `advanced_args`） |
| `summary` | object | 扫描器 `report.json` summary；无则 `{}` |
| `progress` | object | 派生进度；无则 `{}`（见 §5.2） |
| `run_dir` | string | 面板主机运行目录 |
| `out_dir` | string | 产物目录（`run_dir/out`） |
| `state_db` | string | 扫描状态库路径 |
| `pid` | int \| null | 子进程 PID；结束后可能为 `null` |
| `exit_code` | int \| null | 进程退出码 |
| `error` | string | 启动/运行错误；0.3.0 可能含中文 |
| `created_at` | string | ISO-8601 UTC `Z` |
| `started_at` | string \| null | |
| `finished_at` | string \| null | |
| `deleted_at` | string \| null | 软删除时间 |
| `files` | string[] | 已存在的产物名子集：`report.json`、`report.md`、`candidates.csv`、`validation.json`、`events.jsonl`；顺序未定义 |

### 5.1 `GET /api/runs`

- 认证：需要会话。
- 查询：
  - `page=1`（≥1）、`page_size=20`（1..200）
  - `status`（精确匹配；为空时**排除** `deleted`；显式传 `status=deleted` 可列软删除）
  - `scan_mode`、`discovery_mode`：对 `params_json` 做子串匹配
    （查找 `"scan_mode":"<value>"`、`"discovery_mode":"<value>"`）
  - `q`：`id` 包含
- 200：`{items: Run[], total, page, page_size}`，按 `created_at desc`。
- 错误：`401`；`422`（分页越界）。

### 5.2 `POST /api/runs`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`ScanRequest`（35 个字段，全部可选，见下表）。
- 201：Run 对象（新 run 状态 `queued`）。
- 副作用：写 run 行；启动扫描子进程；写审计 `run.start`；发布 `run.status`。
- 错误：
  - `429 {"detail":"too many active scans (max 4)"}`（`max_active_runs` 默认 4，`0` 表示不限）
  - `409 {"detail":"another <scan_mode> scan is already active; wait for it to finish to keep repository state deduplicated"}`
    （`max_active_runs_per_mode` 默认 1）
  - `400`：JobManager 启动前的 `ValueError`（如 `run is already active`）
  - `500 {"detail":"failed to start scanner: <exc>"}`
  - `403`（CSRF）；`422`（字段校验）。

`ScanRequest` 字段（默认值/约束）：

| 字段 | 默认 | 约束/取值 |
|---|---|---|
| `scan_mode` | `"head"` | `head` \| `full-history` |
| `discovery_mode` | `"auto"` | `auto` \| `keyword` \| `range-id` \| `manual` |
| `max_repos` | `100` | ≥1 |
| `since_days` | `7` | ≥0 |
| `created_after` | `""` | 字符串 |
| `created_before` | `""` | 字符串 |
| `max_stars` | `5` | ≥0 |
| `max_forks` | `5` | ≥0 |
| `min_stars` | `0` | ≥0 |
| `min_forks` | `0` | ≥0 |
| `keyword_only` | `false` | bool |
| `manual_only` | `false` | bool |
| `range_top_id` | `0` | ≥0 |
| `range_cursor` | `0` | ≥0 |
| `range_bottom_id` | `0` | ≥0 |
| `range_id_batch` | `300` | 1..2000 |
| `range_id_workers` | `8` | 1..64 |
| `range_boundary_guard` | `300` | 0..100000 |
| `range_direction` | `"desc"` | `asc` \| `desc` |
| `range_catalog_db` | `""` | 字符串 |
| `repos` | `[]` | string[] |
| `validate_findings` | `false` | bool |
| `head_mode` | `"shallow"` | `shallow` \| `api` |
| `head_workers` | `4` | ≥1 |
| `history_workers` | `2` | ≥1 |
| `fetch_workers` | `6` | ≥1 |
| `kingfisher_bin` | `""` | 字符串 |
| `coverage_db` | `""` | 字符串 |
| `skip_covered_head` | `true` | bool |
| `rescan_updated` | `true` | bool |
| `head_refresh` | `"on-push"` | `off` \| `on-push` \| `always` |
| `history_refresh` | `"full"` | `off` \| `full` \| `incremental` |
| `legacy_coverage` | `"verify"` | `trust` \| `verify` |
| `coverage_strict_sha` | `false` | bool |
| `advanced_args` | `[]` | string[] |

进度对象（`progress`）是派生 JSON，0.3.0 可能出现的键包括：
`discovered`、`started`、`completed`、`failed`、`current_repo`、`raw_candidates`、
`fake_candidates`、`survivors`、`finding_events`、`last_finding_repo`、`duration_s`、
`target_repos`、`shortfall`、`owner_capped`、`completion_reason`、`updated_at`、
`repo_retries`、`rate_limit_waits`、`rate_limit_wait_seconds`、`validation_pending`、
`validation_checking`、`validation_done`、`valid`、`invalid`、`unverifiable`、
以及 range 系列。后续版本只能追加，不得改名/改类型。

### 5.3 `GET /api/runs/{run_id}`

- 认证：需要会话。
- 200：Run 对象。
- 错误：`404 {"detail":"run not found"}`；`401`。

### 5.4 `POST /api/runs/{run_id}/stop`

- 认证：需要会话；CSRF：**需要**。
- 请求体：无。
- 200：Run 对象（成功时状态变为 `stopping`）。
- 错误：
  - `404 {"detail":"run not found"}`
  - `409 {"detail":"run is not active"}`（JobManager 无进程/外部 PID）
  - `403`；`401`。

### 5.5 `POST /api/runs/{run_id}/retry`

- 认证：需要会话；CSRF：**需要**。
- 请求体：无。
- 201：新 Run 对象（新 `id`，params 复制旧 run，并追加 `--resume`、`--retry-failed`
  到 `advanced_args`，已存在则不重复）。
- 错误：
  - `404 {"detail":"run not found"}`
  - `409 {"detail":"run is still active"}`（`queued/running/stopping`）
  - `409 {"detail":"deleted run cannot be retried"}`
  - `400 {"detail":"run parameters are invalid"}`
  - 以及 `POST /api/runs` 的 `429/409/400/500`；`403`；`401`。

### 5.6 `DELETE /api/runs/{run_id}`

- 认证：需要会话；CSRF：**需要**。
- 200：`{"ok": true}`。
- 副作用：软删除（`status="deleted"`、`deleted_at`、`pid=null`）；
  递归删除 `run_dir`；写审计 `run.delete`；发布 `run.deleted`、
  `finding.updated`、`coverage.updated`。
- 错误：`404 {"detail":"run not found"}`；`409 {"detail":"run is still active"}`；
  `403`；`401`。

### 5.7 `GET /api/runs/{run_id}/events`

- 认证：需要会话。
- 查询：`after_id=0`（≥0，严格 `id > after_id`）、`limit=500`（1..2000）。
- 200：`{"items":[{"id":1,"seq":1,"event":"pipeline_start","payload":{...},"created_at":"..."}]}`，
  按 `id asc`；无 `total`/`page`。
- `payload` 是 `RunEvent.payload_json` 解析出的对象；解析失败时返回
  `{"invalid_json": true, "preview": "<前 1000 字符>"}`。
- 错误：`404 {"detail":"run not found"}`；`401`；`422`。

### 5.8 `GET /api/runs/{run_id}/events/stream`

- 认证：需要会话。
- 查询：`after_id=0`（≥0，重放 `id > after_id`）。
- 200：`text/event-stream; charset=utf-8`，每帧：

```
id: 3
event: finding
data: {"ts": "...", "event": "finding", ...}

```

- `id` 是 `RunEvent.id`（整数）；`event` 是事件名；`data` 是 payload 对象（`ensure_ascii=False`）。
- 每次查询最多 200 行；先重放 `after_id` 之后的事件，再等待 broker 的
  `run.event`/`run.status` 通知（按 `run_id` 过滤），空闲 15 秒发 `: heartbeat\n\n`。
- 终止：run 处于 `completed/partial/failed/stopped` 且没有新事件时关闭流。
- 错误：`404 {"detail":"run not found"}`（在建立流之前）；`401`；`422`。
- 原始字节：`fixtures/api/sse/run-events-stream.txt`（3 帧 + 心跳）。

### 5.9 `GET /api/runs/{run_id}/download/{name}`

- 认证：需要会话。
- `name` 白名单：`report.json`、`report.md`、`candidates.csv`、`validation.json`、`events.jsonl`。
- 200：文件字节；`Content-Disposition: attachment; filename="<name>"`；媒体类型由扩展名推断。
- 错误：
  - `404 {"detail":"file not found"}`：name 不在白名单，或文件不存在。
  - `404 {"detail":"run not found"}`：run 不存在。
  - `409 {"detail":"run files are available after the run finishes"}`：
    run 处于 `queued/running/stopping`。
  - `400 {"detail":"invalid path"}`：解析后越过 `out_dir`。
  - `401`。

---

## 6. schedule（3）

Schedule 对象（GET/PUT/run-now 的 `schedule`）：

| 字段 | 类型 | 默认 | 说明 |
|---|---|---|---|
| `enabled` | bool | `false` | |
| `mode` | string | `"interval"` | `interval` \| `daily` |
| `interval_minutes` | int | `60` | 1..10080 |
| `daily_time` | string | `"03:00"` | `HH:MM`，返回时规范为两位 |
| `scan_mode` | string | `"head"` | `head` \| `full-history` |
| `max_repos` | int | `100` | ≥1 |
| `since_days` | int | `7` | ≥0 |
| `max_stars` | int | `5` | ≥0 |
| `max_forks` | int | `5` | ≥0 |
| `min_stars` | int | `0` | ≥0 |
| `min_forks` | int | `0` | ≥0 |
| `keyword_only` | bool | `true` | |
| `head_workers` | int | `8` | ≥1 |
| `history_workers` | int | `4` | ≥1 |
| `fetch_workers` | int | `6` | ≥1 |
| `next_run_at` | string \| null | `null` | 本地时区 ISO-8601（如 `+08:00`） |
| `last_run_at` | string \| null | `null` | 本地时区 ISO-8601 |
| `last_run_id` | string \| null | `null` | |
| `last_error` | string | `""` | |
| `last_run` | Run \| null | `null` | 仅读响应；`last_run_id` 查不到时为 `null` |

### 6.1 `GET /api/schedule`

- 认证：需要会话。
- 200：Schedule 对象，始终带 `last_run`。
- 错误：`401`。

### 6.2 `PUT /api/schedule`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`ScheduleUpdate`（15 个字段，全部可选）。**这是整替换**：
  `config = load_schedule() + payload.model_dump()`，Pydantic 默认值会覆盖未提供的字段。
- 200：Schedule 对象（重新计算 `next_run_at`）。
- 副作用：写审计 `schedule.update`（enabled/mode/next_run_at）；发布 `schedule.updated`。
- 错误：`401`；`403`；`422`（`mode`/`scan_mode`/`daily_time` 校验、数值越界）。

`ScheduleUpdate`：

| 字段 | 默认 | 约束 |
|---|---|---|
| `enabled` | `false` | bool |
| `mode` | `"interval"` | `interval` \| `daily` |
| `interval_minutes` | `60` | 1..10080 |
| `daily_time` | `"03:00"` | `HH:MM`（0≤时≤23，0≤分≤59） |
| `scan_mode` | `"head"` | `head` \| `full-history` |
| `max_repos` | `100` | ≥1 |
| `since_days` | `7` | ≥0 |
| `max_stars` | `5` | ≥0 |
| `max_forks` | `5` | ≥0 |
| `min_stars` | `0` | ≥0 |
| `min_forks` | `0` | ≥0 |
| `keyword_only` | `true` | bool |
| `head_workers` | `8` | ≥1 |
| `history_workers` | `4` | ≥1 |
| `fetch_workers` | `6` | ≥1 |

### 6.3 `POST /api/schedule/run-now`

- 认证：需要会话；CSRF：**需要**。
- 请求体：无。使用当前 schedule 配置启动一次扫描（`force=True`，忽略 `enabled`/到期时间）。
- 200：

```json
{"ok": true, "run": {"id": "...", "status": "queued", ...}, "schedule": {...}}
```

- `run` 理论上可能为 `null`（run 行不存在）；`schedule` 总是对象。
- 错误：
  - `409 {"detail":"<reason>"}`，例如 `too many active scans (max 4)`、
    `another head scan is already active; ...`；`reason` 来自扫描启动器。
  - `403`；`401`。
- 注意：这是会真正启动扫描的端点；M0 夹具只验证其失败路径，未实际启动。

---

## 7. findings（7）

Finding 对象（列表项 = 42 个基础字段 + `occurrence_count`；单条/更新返回 42 个字段）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | int | |
| `run_id` | string | |
| `run_status` | string | 所属 run 状态；run 不存在时 `""` |
| `outcome` | string | `fake`/`valid`/`limited`/`invalid`/`unverifiable`/`checking`/`pending` |
| `repo` | string | `owner/name` |
| `repo_source` | string | `keyword`/`manual`/… |
| `provider` | string | 厂商 id |
| `key_type` | string | |
| `status` | string | `UNVERIFIED` 或 fake 状态（`PLACEHOLDER`/`INVALID_FORMAT`/`LIKELY_FAKE`/`LOW_CONFIDENCE`/`CANARY`） |
| `reasons` | string[] | 来自 `reasons_json` |
| `raw_key` | string | **始终等于 `masked_key`** |
| `masked_key` | string | 脱敏 Key |
| `fingerprint` | string | |
| `path` | string | |
| `line` | int | |
| `blob_oid` | string | |
| `scope` | string | `head` \| `history` |
| `repo_url` | string | `https://gitee.com/<repo>` |
| `file_url` | string | `.../blob/<file_ref>/<path>#L<line>` |
| `file_ref` | string | history 且 blob_oid 匹配 7..64 hex 时为 blob_oid，否则 `master` |
| `confidence` | float | |
| `match_reason` | string | |
| `discovery_query` | string | |
| `validation_status` | string | 见 §10.1 的枚举 |
| `validation_method` | string | |
| `quota_status` | string | `QUOTA_OK`/`QUOTA_ERROR`/`NO_QUOTA_ENDPOINT`/`NO_ENDPOINT`/`""` |
| `quota_kind` | string | |
| `quota_summary` | string | 中文摘要；无验证记录时 `""` |
| `quota_raw` | string | 原始额度 JSON 字符串 |
| `quota_limit` | string | 验证记录值；无记录 `""` |
| `quota_used` | string | 同上 |
| `quota_remaining` | string | 同上 |
| `validation_http_status` | int | 无记录 `0` |
| `validation_endpoint` | string | 无记录 `""` |
| `validation_error` | string | 无记录 `""` |
| `validation_checked_at` | string | 无记录 `""` |
| `validation` | object \| null | 最新验证记录（字段见 §11.1，去掉 `fingerprint`/`occurrence_count`） |
| `raw_key_available` | bool | 是否有加密原文 |
| `line_text_available` | bool | 是否有加密行文本 |
| `state` | string | `new`/`handled`/`ignored`/`false_positive` |
| `created_at` | string | ISO-8601 UTC `Z` |
| `source_info` | object | 12 个字段：`repo`、`repo_url`、`repo_source`、`path`、`line`、`file_url`、`file_ref`、`scope`、`blob_oid`、`discovery_query`、`run_id`、`fingerprint` |
| `occurrence_count` | int | **仅列表项**：同一 `(provider, fingerprint)` 在过滤结果中的出现次数 |

`outcome` 派生规则（按优先级）：

1. `status` ∈ fake 状态集合 → `fake`。
2. 验证状态（验证记录优先于 finding）为 `CHECKING` → `checking`。
3. `VALID` → `valid`；`VALID_LIMITED` → `limited`。
4. `INVALID`/`FORBIDDEN`/`RATE_LIMITED` → `invalid`。
5. `NO_ENDPOINT`/`NO_SECRET`/`UNKNOWN_PROVIDER`/`NO_KEY`/`UNKNOWN` → `unverifiable`。
6. 所属 run 处于 `queued/running/stopping` → `checking`。
7. 其余 → `pending`。

### 7.1 `GET /api/findings`

- 认证：需要会话。
- 查询：

| 参数 | 默认 | 说明 |
|---|---|---|
| `page` | `1` | ≥1 |
| `page_size` | `50` | 1..200 |
| `run_id` | `""` | 精确 |
| `repo` | `""` | 精确 |
| `provider` | `""` | 精确 |
| `status` | `""` | 精确；给定后不再自动排除 fake |
| `outcome` | `""` | 见下 |
| `state` | `""` | 精确 |
| `include_fake` | `false` | 为 false 且未给 `status`、`outcome!=fake` 时排除 fake |
| `include_incomplete` | `true` | 为 false 时排除所属 run 状态为 `failed`/`stopped` 的 finding |
| `scope` | `""` | 精确 |
| `path` | `""` | 子串 |
| `quota_status` | `""` | 精确 |
| `sort` | `"priority"` | `priority` \| `newest` \| `quota` |
| `dedupe` | `"occurrence"` | `occurrence` \| `key` |
| `q` | `""` | `repo`/`masked_key`/`fingerprint`/`path` 任一子串 |

- `outcome` 支持：`fake`、`valid`、`limited`、`invalid`、`unverifiable`、
  `checking`、`pending`。未知值不会报错，只会额外加“排除 fake”条件。
- `dedupe=key`：按 `(provider, fingerprint)` 保序去重（先排序再取首条），
  `total` 变为去重后的数量；`occurrence_count` 仍按去重前的过滤结果计数。
- 0.3.0 的实现是**先取全部过滤行、内存排序/去重、再切片**；`total` 来自 SQL count。
- 200：`{items: Finding[], total, page, page_size}`。
- 错误：`401`；`422`（分页/`sort`/`dedupe` 非法）。

### 7.2 `GET /api/findings/{finding_id}`

- 认证：需要会话。
- 路径参数：`finding_id` 必须为整数（路由使用 `:int` 转换；非整数路径不匹配该路由）。
- 200：Finding 对象（42 字段，无 `occurrence_count`）。
- 验证记录取该 finding 的最新一条（`id desc limit 1`）；run 状态取所属 run。
- 错误：`404 {"detail":"finding not found"}`；`401`。

### 7.3 `POST /api/findings/bulk`

- 认证：需要会话；CSRF：**需要**。
- 请求体（`extra="forbid"`）：

```json
{
  "ids": [1, 2, 3],
  "action": "set_state",
  "state": "handled",
  "mode": "auto",
  "endpoint": "",
  "headers": {}
}
```

| 字段 | 必填 | 默认 | 约束 |
|---|---|---|---|
| `ids` | 是 | — | 1..100 个 int |
| `action` | 是 | — | `set_state` \| `revalidate` |
| `state` | 否 | `""` | 空或 `new`/`handled`/`ignored`/`false_positive` |
| `mode` | 否 | `"auto"` | `auto` \| `quota` \| `models` |
| `endpoint` | 否 | `""` | |
| `headers` | 否 | `{}` | string→string |

- 先查 `Finding.id IN ids`；一个都不存在 → `404 {"detail":"findings not found"}`。
- `action=set_state`：更新所有命中行（空 `state` 落为 `"new"`）；写审计
  `finding.bulk_state`；发布 `finding.updated`；200：

```json
{"updated": 2, "items": [Finding, Finding]}
```

- `action=revalidate`：跳过 fake 状态；按 `(provider, fingerprint)` 分组，
  用组内首条的加密原始 Key 调验证器（线程池最多 6），把结果应用到整组；
  写审计 `finding.bulk_validate`；发布 `finding.updated`/`validation.updated`；200：

```json
{"updated": 2, "items": [{"finding_id": 1, "status": "VALID", "method": "...", "quota_status": "QUOTA_OK"}], "skipped": 1}
```

  - 若全是 fake 或无可验证组：`200 {"updated":0,"items":[],"skipped":<命中行数>}`。
  - `skipped` = 命中的 finding 行数 − 实际更新数；不存在的 id 不计入。
- 错误：`401`；`403`；`404`（全不存在）；`422`（ids 空/超 100、action/state/mode 非法、额外字段）。

### 7.4 `POST /api/findings/{finding_id}/validate`

- 认证：需要会话；CSRF：**需要**。
- 请求体（`extra="forbid"`）：

```json
{"mode": "quota", "endpoint": "", "api_key": "", "headers": {}}
```

| 字段 | 默认 | 约束 |
|---|---|---|
| `mode` | `"quota"` | `quota` \| `models` |
| `endpoint` | `""` | 为空时用厂商默认/自动端点 |
| `api_key` | `""` | 为空时解密 finding 内保存的 Key |
| `headers` | `{}` | string→string |

- 200：`{"finding": Finding, "manual": {...}}`。
- `manual` 是验证结果对象；0.3.0 不同分支可能包含的键（随厂商/模式增减）：
  `status`、`method`、`error`、`http_status`、`endpoint`、`latency_ms`、
  `quota_status`、`quota_kind`、`quota_raw`、`models`、`selected_model`、
  `failed_models`、`attempts`、`raw_payload`、`checked_at`。
- `finding` 为应用验证结果后的 Finding（含最新 `validation`）。
- 错误：
  - `404 {"detail":"finding not found"}`。
  - `400 {"detail":"raw key is not available"}`：无 `api_key` 且存储 Key 解密为空。
  - `401`；`403`；`422`（mode/额外字段）。
- 注意：schema 只接受 `quota`/`models`；代码里虽有 `mode=="auto"` 分支，但 API 不可达。

### 7.5 `POST /api/findings/{finding_id}/reveal`

- 认证：需要会话；CSRF：**需要**。
- 请求体：无。
- 200：`{"raw_key": "<plaintext or empty>", "line_text": "<plaintext or empty>"}`。
  解密失败/未保存时为空字符串。
- 副作用：写审计 `finding.reveal`（含 repo/path）。
- 错误：`404 {"detail":"finding not found"}`；`401`；`403`。

### 7.6 `PUT /api/findings/{finding_id}/state`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`{"state": "handled"}`；取值 `new`/`handled`/`ignored`/`false_positive`
  （空字符串也会被 422 拒绝）。
- 200：更新后的 Finding 对象。
- 副作用：写审计 `finding.state`；发布 `finding.updated`。
- 错误：`404 {"detail":"finding not found"}`；`401`；`403`；`422`。

### 7.7 `GET /api/findings/export`

- 认证：需要会话；当 `masked=false` 时**还需要 CSRF**（虽为 GET）。
- 查询：`masked=true` 加 §7.1 的过滤参数（`run_id`、`repo`、`provider`、`status`、
  `outcome`、`state`、`include_fake`、`include_incomplete`、`scope`、`path`、
  `quota_status`、`q`）；**没有**分页/排序参数。
- 200：`text/csv; charset=utf-8`，`Content-Disposition: attachment; filename="findings-masked.csv"`
  （`masked=false` 时 `findings-raw.csv`）。
- CSV 列顺序固定 18 列：
  `repo,provider,key_type,status,reasons,raw_key,fingerprint,path,line,scope,repo_url,file_url,blob_oid,confidence,match_reason,validation_status,quota_status,quota_kind`
  - `reasons` 用 `;` 连接。
  - 行结束符 `\r\n`；UTF-8，无 BOM。
  - 以 `= + - @ \t \r` 开头的字符串加 `'` 前缀防公式注入。
- 行顺序：`created_at desc`；导出全部过滤结果，无分页。
- 副作用：写审计 `finding.export`（`{masked, count}`）。
- 错误：
  - `403 {"detail":"CSRF token missing or invalid"}`：`masked=false` 但 Cookie/头不匹配。
  - `401`；`422`（过滤参数类型非法）。

---

## 8. repositories（2）

### 8.1 `GET /api/repositories`

- 认证：需要会话。
- 查询：`page=1`、`page_size=50`（1..200）、`q`（`full_name` 子串）、`source`（精确）。
- 200：`{items: Repository[], total, page, page_size}`，按 `first_seen_at desc`。
- Repository：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | int | 本地行 id |
| `repo_id` | int \| null | Gitee 仓库 id |
| `full_name` | string | `owner/name` |
| `repo_url` | string | `https://gitee.com/<full_name>` |
| `created_at` | string | 仓库创建时间（Gitee 字符串） |
| `first_seen_at` | string | ISO-8601 UTC `Z` |
| `stars` | int | |
| `forks` | int | |
| `fork` | bool | |
| `source` | string | `keyword`/`manual`/… |
| `last_seen_run_id` | string | |
| `metadata` | object | 原始 repo_discovered payload 子集 |

- 错误：`401`；`422`。

### 8.2 `GET /api/coverage`

- 认证：需要会话。
- 查询：`run_id=""`（可选）。
- 选择 run：
  1. 给定 `run_id` → 精确获取；不存在 → `404 {"detail":"run not found"}`。
  2. 否则最新 active run（`queued/running/stopping`，按 `created_at desc`）。
  3. 否则最新 `completed/partial`（按 `finished_at desc`, `created_at desc`）。
  4. 否则最新未删除 run（含 failed/stopped）。
- 200：

| 字段 | 类型 | 说明 |
|---|---|---|
| `latest_run_id` | string | 无 run 时 `""` |
| `run_status` | string | 无 run 时 `""` |
| `run_created_at` | string \| null | |
| `run_started_at` | string \| null | |
| `run_finished_at` | string \| null | |
| `run_error` | string | |
| `params` | object | run 参数 |
| `progress` | object | run 进度 |
| `coverage` | object | `summary.coverage` 非空时优先，否则实时派生 |
| `source_health` | object | 优先 `summary.summary.source_health`，否则实时聚合 |
| `repositories_total` | int | 全部 repository 行数 |
| `by_source` | array | `[{name, count}]` 全部仓库按 source |
| `run_by_source` | array | `[{name, count}]` 当前 run 的 `repo_discovered` 事件按 source；无 run 时 `[]` |

- `coverage` 实时形状（0.3.0）：
  - head：`{mode:"head_only", head_coverage, history_coverage:"disabled (HEAD-only mode)",
    history_bounds:[], exhaustive_full_history:false, exhaustive_note, detector}`
  - full-history：`{mode:"full_history_only", head_coverage:"disabled (full-history mode)",
    history_coverage, history_bounds:{...}, exhaustive_full_history:false|null,
    exhaustive_note, detector}`
  - `summary.coverage` 非空时原样返回，形状以扫描器报告为准。
- `source_health` 实时形状：`{live:true, since_days, sources:{...},
  candidates_seen, eligible, coverage_note, health:{...}}`。
- 错误：`401`；`404`（指定 run 不存在）。

---

## 9. keywords（5）

### 9.1 `GET /api/keywords`

- 认证：需要会话。
- 查询：`page=1`、`page_size=50`（1..200）、`run_id`、`q`（`query` 子串）。
- 200：`{items: KeywordStat[], total, page, page_size}`，按 `score desc, id desc`。
- KeywordStat：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | int | |
| `run_id` | string | |
| `query` | string | |
| `score` | float | |
| `runs` | int | |
| `hits` | int | |
| `scans` | int | |
| `survivors` | int | |
| `validated` | int | |
| `valid` | int | |
| `high_value` | int | |
| `cooldown` | int | |
| `last_hit` | string | |
| `recent` | array | `recent_json` 解析结果 |

- 错误：`401`；`422`。

### 9.2 `GET /api/keywords/catalog`

- 认证：需要会话。
- 200：

```json
{"catalog": {...}, "config": {...}}
```

- `catalog` 键：`hard_providers`、`generic_terms`、`query_suffixes`、
  `filename_clusters`、`compatibility_queries`、`seed_queries`、`seed_count`、
  `default_config`。
- `config` 为 §9.3 的 18 字段配置。
- 错误：`401`。

### 9.3 `GET /api/keywords/config`

- 认证：需要会话。
- 200：18 字段配置：

| 字段 | 默认 |
|---|---|
| `custom_queries` | `[]` |
| `custom_suffixes` | `[]` |
| `disabled_queries` | `[]` |
| `batch_size` | `8` |
| `explore_ratio` | `0.3` |
| `barren_rounds` | `2` |
| `low_quality_rate` | `0.03` |
| `cooldown_rounds` | `8` |
| `auto_replenish` | `true` |
| `replenish_rounds` | `20` |
| `replenish_batch` | `16` |
| `max_queries` | `5000` |
| `max_stalled_rounds` | `3` |
| `context_mining` | `true` |
| `window_widening` | `false` |
| `widen_step_days` | `30` |
| `max_since_days` | `365` |
| `quality` | `{"base":0.2,"survivor":0.8,"valid":2.0,"high_value":20.0,"no_valid_capability":0.35}` |

- 错误：`401`。

### 9.4 `PUT /api/keywords/config`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`KeywordConfigUpdate`（18 字段 + `apply_to_run_id`）。**整替换**：
  未提供的字段会落回 Pydantic 默认值；`quality` 只接受
  `base`/`survivor`/`valid`/`high_value`/`no_valid_capability` 中的键，其他忽略。
- 200：保存后的 18 字段配置（**不**回显 `apply_to_run_id`）。
- `apply_to_run_id`：非空时把引擎配置写入该 run 的
  `run_dir/keyword-config.json`；run 不存在 → `404 {"detail":"run not found"}`。
- 副作用：写 audit `keyword.config`；发布 `keyword.updated`。
- 错误：`401`；`403`；`404`；`422`（数值/长度越界）。

`KeywordConfigUpdate` 约束：

| 字段 | 默认 | 约束 |
|---|---|---|
| `custom_queries` | `[]` | string[] |
| `custom_suffixes` | `[]` | string[] |
| `disabled_queries` | `[]` | string[] |
| `batch_size` | `8` | 1..200 |
| `explore_ratio` | `0.3` | 0..1 |
| `barren_rounds` | `2` | 1..200 |
| `low_quality_rate` | `0.03` | 0..1 |
| `cooldown_rounds` | `8` | 1..1000 |
| `auto_replenish` | `true` | bool |
| `replenish_rounds` | `20` | 0..1000 |
| `replenish_batch` | `16` | 1..1000 |
| `max_queries` | `5000` | 1..100000 |
| `max_stalled_rounds` | `3` | 1..1000 |
| `context_mining` | `true` | bool |
| `window_widening` | `false` | bool |
| `widen_step_days` | `30` | 1..3650 |
| `max_since_days` | `365` | 1..36500 |
| `quality` | `{}` | number→number |
| `apply_to_run_id` | `null` | string \| null |

### 9.5 `GET /api/keywords/live`

- 认证：需要会话。
- 查询：`run_id=""`。
- run 选择：给定 `run_id` → 精确（不存在 404）；否则最新 active；否则最新未删除。
- 200：

```json
{
  "run": {"id": "...", "status": "running", "scan_mode": "head", "keyword_only": false,
          "created_at": "...", "progress": {...}},
  "snapshot": null,
  "catalog": {...},
  "config": {...},
  "updated_at": null
}
```

- 无 run 时 `run`/`snapshot`/`updated_at` 均为 `null`，`catalog`/`config` 仍在。
- `snapshot` 为关键词引擎状态快照（`run_dir/keyword-engine.json` 或共享 state 目录的
  `keyword-*-engine.json`），没有状态文件时为 `null`。
- `updated_at` 为状态文件 mtime 的 `+00:00` ISO 时间或 `null`。
- 错误：`401`；`404`（指定 run 不存在）。

---

## 10. meta（3）

### 10.1 `GET /api/meta/catalog`

- 认证：需要会话。
- 200 顶层 9 键：`providers`、`finding_statuses`、`scopes`、`states`、
  `run_statuses`、`validation_statuses`、`quota_statuses`、`audit_actions`、
  `advanced_options`。
- 前 8 个都是 `[{value, label}]`。`advanced_options` 为
  `[{value, label, kind:"flag"|"value", managed:bool}]`，按 value 排序。
- 枚举值（0.3.0）：
  - finding status：`UNVERIFIED`、`PLACEHOLDER`、`INVALID_FORMAT`、`LIKELY_FAKE`、`LOW_CONFIDENCE`（后端另含 `CANARY`）。
  - run status：`queued`、`running`、`stopping`、`completed`、`partial`、`failed`、`stopped`（不含 `deleted`）。
  - validation status：`VALID`、`VALID_LIMITED`、`INVALID`、`FORBIDDEN`、`RATE_LIMITED`、`UNKNOWN`、`NO_ENDPOINT`、`NO_SECRET`、`NO_KEY`、`UNKNOWN_PROVIDER`。
  - quota status：`QUOTA_OK`、`QUOTA_ERROR`、`NO_QUOTA_ENDPOINT`、`NO_ENDPOINT`。
  - scope：`head`、`history`；state：`new`、`handled`、`ignored`、`false_positive`。
  - audit actions：`login`、`login.failed`、`logout`、`password.change`、`settings.update`、`run.start`、`run.stop`、`run.delete`、`finding.reveal`、`finding.state`、`finding.export`、`finding.manual_validate`、`finding.bulk_validate`、`finding.bulk_state`、`keyword.config`、`schedule.update`、`schedule.run`、`revalidation.update`。
- 错误：`401`。

### 10.2 `GET /api/meta/providers`

- 认证：需要会话。
- 200：`{"providers": {"<provider_id>": {...}}}`。
- provider 规格观测到的键（随厂商可变，后续只增）：
  `auth`、`name`、`models_url`、`models_list_url`、`quota_url`、`chat_url`、
  `responses_url`、`anthropic_url`、`gemini_url`、`decide_url`、`quota_fields`、
  `quota_kind`、`region`、`region_name`、`plan`、`no_list`、`supported`、`note`。
- 数据源：0.3.0 `validation.py` 的 `provider_defaults()`（含 magpie preset 合并），
  不是面板静态常量。
- 错误：`401`。

### 10.3 `GET /api/meta/system`

- 认证：需要会话。
- 200：

```json
{
  "version": "0.1.0",
  "workspace": "<abs path>",
  "db_path": "<abs path>",
  "runs_dir": "<abs path>",
  "reports_dir": "<abs path>",
  "disk_free_bytes": 97846611968,
  "max_active_runs": 4,
  "active_runs": 1
}
```

- `active_runs` 统计 `queued/running/stopping`。
- 错误：`401`。

---

## 11. validations（1）

### 11.1 `GET /api/validations`

- 认证：需要会话。
- 查询：

| 参数 | 默认 | 说明 |
|---|---|---|
| `page` | `1` | ≥1 |
| `page_size` | `50` | 1..200 |
| `run_id` | `""` | 精确 |
| `finding_id` | `null` | 可选 int ≥1 |
| `provider` | `""` | 精确 |
| `status` | `""` | 精确 |
| `method` | `""` | 精确 |
| `quota_status` | `""` | 精确 |
| `sort` | `"priority"` | `priority` \| `newest` \| `quota` |
| `dedupe` | `"occurrence"` | `occurrence` \| `key` |
| `q` | `""` | `endpoint`/`error`/`provider` 子串 |

- 200：`{items: Validation[], total, page, page_size}`。
- Validation 项（21 字段）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | int | |
| `run_id` | string | |
| `finding_id` | int \| null | |
| `provider` | string | |
| `fingerprint` | string | JOIN Finding；finding 不存在时 `""` |
| `occurrence_count` | int | 同 `(provider, fingerprint)` 出现次数 |
| `status` | string | 见 §10.1 |
| `method` | string | |
| `http_status` | int | |
| `endpoint` | string | |
| `latency_ms` | int | |
| `quota_limit` | string | |
| `quota_used` | string | |
| `quota_remaining` | string | |
| `quota_status` | string | |
| `quota_kind` | string | |
| `quota_summary` | string | |
| `quota_raw` | string | |
| `attempts` | array | `attempts_json` 解析 |
| `error` | string | |
| `checked_at` | string | |

- `dedupe=key` 按 `(provider, fingerprint 或 finding:<id>)` 去重，`total` 为去重后数量。
- 内存排序/去重后再分页（同 findings）。
- 错误：`401`；`422`。

---

## 12. revalidation（2）

### 12.1 `GET /api/revalidation`

- 认证：需要会话。
- 200：

```json
{
  "enabled": false,
  "interval_hours": 24,
  "scope": "valid",
  "budget_per_day": 200,
  "concurrency": 4,
  "timeout": 8.0,
  "zero_interval_hours": 168,
  "last_run_at": null,
  "last_error": ""
}
```

- 错误：`401`。

### 12.2 `PUT /api/revalidation`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`RevalidationUpdate`（7 字段，全部可选且都有默认值；因此实际是整替换，
  未提供的字段落回默认值）：

| 字段 | 默认 | 约束 |
|---|---|---|
| `enabled` | `false` | bool |
| `interval_hours` | `24` | 1..8760 |
| `scope` | `"valid"` | `valid` \| `quota_negative` \| `all` |
| `budget_per_day` | `200` | 1..10000 |
| `concurrency` | `4` | 1..32 |
| `timeout` | `8.0` | 1..120 |
| `zero_interval_hours` | `168` | 1..8760 |

- 200：写入后的完整配置（含 `last_run_at`、`last_error`）。
- 副作用：写审计 `revalidation.update`；发布 `revalidation.updated`。
- 错误：`401`；`403`；`422`。

---

## 13. settings（2）

### 13.1 `GET /api/settings`

- 认证：需要会话。
- 200（15 键）：

```json
{
  "gitee_token_set": false,
  "gitee_token_masked": "",
  "default_max_repos": 100,
  "default_scan_mode": "head",
  "kingfisher_bin": "",
  "head_workers": 4,
  "history_workers": 2,
  "validate_findings": false,
  "validation_timeout": 6.0,
  "manual_validation_timeout": 30.0,
  "validation_concurrency": 8,
  "validation_minimal": true,
  "effective_kingfisher_bin": "",
  "kingfisher_bin_source": "unset",
  "gitee_token_updated_at": null
}
```

- `gitee_token` 永不回读；仅 `gitee_token_set`、`gitee_token_masked`。
- `effective_kingfisher_bin` = 设置值或环境值；`kingfisher_bin_source` 为
  `settings`/`environment`/`unset`。
- `gitee_token_updated_at` 为 ISO 时间或 `null`。
- 错误：`401`。

### 13.2 `PUT /api/settings`

- 认证：需要会话；CSRF：**需要**。
- 请求体：`SettingsUpdate`（11 个可选字段；`exclude_none`，未给字段不改；
  模型未声明 `extra=forbid`，额外字段被忽略）：

| 字段 | 约束 |
|---|---|
| `gitee_token` | string \| null；加密存储，永不回显 |
| `default_max_repos` | int ≥1 |
| `default_scan_mode` | `head` \| `full-history` |
| `kingfisher_bin` | string |
| `head_workers` | int ≥1 |
| `history_workers` | int ≥1 |
| `validate_findings` | bool |
| `validation_timeout` | 1..120 |
| `manual_validation_timeout` | 1..300 |
| `validation_concurrency` | 1..64 |
| `validation_minimal` | bool |

- 200：与 GET 相同的 15 键对象。
- 副作用：写审计 `settings.update`（keys 排序）；发布 `settings.updated`。
- 错误：`401`；`403`；`422`。

---

## 14. audit（1）

### 14.1 `GET /api/audit`

- 认证：需要会话。
- 查询：
  - `page=1`（≥1）、`page_size=100`（1..500）
  - `action`：精确匹配
  - `target`：子串
  - `q`：`target`/`ip`/`user_agent` 任一子串
- 200：`{items: AuditLog[], total, page, page_size}`，按 `created_at desc`。
- AuditLog：

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | int | |
| `action` | string | 见 §10.1 |
| `target` | string | |
| `ip` | string | 优先 `X-Forwarded-For` 第一段 |
| `user_agent` | string | 截断到 500 字符 |
| `payload` | object | `payload_json` 解析 |
| `created_at` | string | ISO-8601 UTC `Z` |

- 错误：`401`；`422`。

## 附录 A. 44 端点总表

认证列：`是` = 需要会话（否则 401）；CSRF 列：`是` = 写方法需要 `X-CSRF-Token`（否则 403）。
所有带查询/路径/请求体的端点在参数非法时都可能返回 422，表里只列业务错误码。

| # | 组 | 方法 | 路径 | 认证 | CSRF | 成功 | 端点特定错误 |
|---:|---|---|---|---|---|---|---|
| 1 | health | GET | `/api/health` | 否 | 否 | 200 | — |
| 2 | auth | GET | `/api/auth/csrf` | 否 | 否 | 200 | — |
| 3 | auth | GET | `/api/auth/me` | 是 | 否 | 200 | 401 |
| 4 | auth | POST | `/api/auth/login` | 否 | 是 | 200 | 401, 422, 429 |
| 5 | auth | POST | `/api/auth/logout` | 否 | 是 | 200 | — |
| 6 | auth | POST | `/api/auth/password` | 是 | 是 | 200 | 400, 401, 422 |
| 7 | dashboard | GET | `/api/dashboard/summary` | 是 | 否 | 200 | 401 |
| 8 | dashboard | GET | `/api/dashboard/timeseries` | 是 | 否 | 200 | 401, 422 |
| 9 | events | GET | `/api/events/stream` | 是 | 否 | 200 | 401 |
| 10 | runs | GET | `/api/runs` | 是 | 否 | 200 | 401, 422 |
| 11 | runs | POST | `/api/runs` | 是 | 是 | 201 | 400, 401, 409, 422, 429, 500 |
| 12 | runs | GET | `/api/runs/{run_id}` | 是 | 否 | 200 | 401, 404 |
| 13 | runs | DELETE | `/api/runs/{run_id}` | 是 | 是 | 200 | 401, 403, 404, 409 |
| 14 | runs | POST | `/api/runs/{run_id}/stop` | 是 | 是 | 200 | 401, 403, 404, 409 |
| 15 | runs | POST | `/api/runs/{run_id}/retry` | 是 | 是 | 201 | 400, 401, 403, 404, 409, 429, 500 |
| 16 | runs | GET | `/api/runs/{run_id}/events` | 是 | 否 | 200 | 401, 404, 422 |
| 17 | runs | GET | `/api/runs/{run_id}/events/stream` | 是 | 否 | 200 | 401, 404, 422 |
| 18 | runs | GET | `/api/runs/{run_id}/download/{name}` | 是 | 否 | 200 | 400, 401, 404, 409 |
| 19 | schedule | GET | `/api/schedule` | 是 | 否 | 200 | 401 |
| 20 | schedule | PUT | `/api/schedule` | 是 | 是 | 200 | 401, 403, 422 |
| 21 | schedule | POST | `/api/schedule/run-now` | 是 | 是 | 200 | 401, 403, 409 |
| 22 | findings | GET | `/api/findings` | 是 | 否 | 200 | 401, 422 |
| 23 | findings | GET | `/api/findings/{finding_id}` | 是 | 否 | 200 | 401, 404 |
| 24 | findings | POST | `/api/findings/bulk` | 是 | 是 | 200 | 401, 403, 404, 422 |
| 25 | findings | POST | `/api/findings/{finding_id}/validate` | 是 | 是 | 200 | 400, 401, 403, 404, 422 |
| 26 | findings | POST | `/api/findings/{finding_id}/reveal` | 是 | 是 | 200 | 401, 403, 404 |
| 27 | findings | PUT | `/api/findings/{finding_id}/state` | 是 | 是 | 200 | 401, 403, 404, 422 |
| 28 | findings | GET | `/api/findings/export` | 是 | `masked=false` 时 | 200 | 401, 403, 422 |
| 29 | repositories | GET | `/api/repositories` | 是 | 否 | 200 | 401, 422 |
| 30 | repositories | GET | `/api/coverage` | 是 | 否 | 200 | 401, 404 |
| 31 | keywords | GET | `/api/keywords` | 是 | 否 | 200 | 401, 422 |
| 32 | keywords | GET | `/api/keywords/catalog` | 是 | 否 | 200 | 401 |
| 33 | keywords | GET | `/api/keywords/config` | 是 | 否 | 200 | 401 |
| 34 | keywords | PUT | `/api/keywords/config` | 是 | 是 | 200 | 401, 403, 404, 422 |
| 35 | keywords | GET | `/api/keywords/live` | 是 | 否 | 200 | 401, 404 |
| 36 | meta | GET | `/api/meta/catalog` | 是 | 否 | 200 | 401 |
| 37 | meta | GET | `/api/meta/providers` | 是 | 否 | 200 | 401 |
| 38 | meta | GET | `/api/meta/system` | 是 | 否 | 200 | 401 |
| 39 | validations | GET | `/api/validations` | 是 | 否 | 200 | 401, 422 |
| 40 | revalidation | GET | `/api/revalidation` | 是 | 否 | 200 | 401 |
| 41 | revalidation | PUT | `/api/revalidation` | 是 | 是 | 200 | 401, 403, 422 |
| 42 | settings | GET | `/api/settings` | 是 | 否 | 200 | 401 |
| 43 | settings | PUT | `/api/settings` | 是 | 是 | 200 | 401, 403, 422 |
| 44 | audit | GET | `/api/audit` | 是 | 否 | 200 | 401, 422 |

**计数 = 44**。按组：1+5+2+1+9+3+7+2+5+3+1+2+2+1。

## 附录 B. OpenAPI 事实与实现提示

- 38 条路径中有 6 条带两个方法：`/api/runs`（GET/POST）、
  `/api/runs/{run_id}`（GET/DELETE）、`/api/schedule`（GET/PUT）、
  `/api/revalidation`（GET/PUT）、`/api/keywords/config`（GET/PUT）、
  `/api/settings`（GET/PUT）；其余 32 条单方法。
- 12 个组件 schema：
  `LoginRequest`、`PasswordChangeRequest`、`FindingStateRequest`、
  `ManualValidationRequest`、`BulkFindingsRequest`、`KeywordConfigUpdate`、
  `ScheduleUpdate`、`RevalidationUpdate`、`SettingsUpdate`、`ScanRequest`、
  `HTTPValidationError`、`ValidationError`。
- OpenAPI **没有** `securitySchemes`/`security`（会话认证未建模）；
  所有 operation 也都没有声明 401/403/404/409/429。
- OpenAPI 的响应内容一律被推断为 `application/json`（`additionalProperties: true`）；
  真实响应还可能是 `text/event-stream`、`text/csv`、文件下载，且字段未建模。
  因此 **不要** 用 OpenAPI 生成响应类型；以本文件为准。
- `GET /api/findings/export` 在 OpenAPI 里声明为 JSON，实际是 CSV；
  `GET /api/events/stream`、`GET /api/runs/{run_id}/events/stream` 声明为 JSON，
  实际是 SSE；`GET /api/runs/{run_id}/download/{name}` 声明为 JSON，实际是文件。
- 路径参数：
  - `{run_id}`：字符串；
  - `{name}`：字符串（白名单见 §5.9）；
  - `{finding_id}`：整数（FastAPI 路由 `/{finding_id:int}`；非整数路径落到 404）。
- `POST /api/auth/password` 的路径段就是字面量 `password`（不是变量占位符）；
  该字符串同时是登录/改密请求体的字段名的一部分。
- 0.3.0 的兼容不变量（新实现必须保留）：
  1. 字段只增不改：不改字段名、类型、时间格式、分页默认值。
  2. 错误 `detail` 英文原文冻结；401/403/409/429 语义不变。
  3. 面板事件流首帧 `event: ready`，之后只有 data-only；run 事件流是
     `id`/`event`/`data` 三行 + 心跳；两者都无 `retry:`。
  4. `raw_key` 默认脱敏；`reveal` 与 `export?masked=false` 是显式例外且必须 CSRF + 审计。
  5. `run.status` 的 `partial` 不得投影为 `completed`。
  6. `POST /api/runs` 的并发限制语义：总数 429、同 scan_mode 409。
  7. `/api/keywords/config` 的 PUT 是整替换（省略字段回默认）。
  8. `/api/findings`/`/api/validations` 的 `total` 在 `dedupe=key` 时是去重后数量。

