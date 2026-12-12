# 面板 API 契约夹具（0.3.0 基线 `e2911a8`）

本目录是 Rust 重写的**契约测试输入**，冻结 0.3.0 面板的 HTTP/SSE 行为。
除字段只增不改外，分页默认值、错误语义、两种 SSE 的字节格式也应保持不变。

## 文件

| 文件 | 说明 |
|---|---|
| `openapi.json` | 从 0.3.0 应用 **实际 HTTP 导出**的 `/openapi.json` 原始字节（OpenAPI 3.1.0）。 |
| `endpoints.md` | 14 组 / 44 端点：方法、路径、参数、请求体、响应形状、错误码、分页默认值。 |
| `sse/events-stream.txt` | `/api/events/stream` 原始字节：首帧 `event: ready`，随后 data-only，末尾心跳。 |
| `sse/run-events-stream.txt` | `/api/runs/{id}/events/stream` 原始字节：`id`/`event`/`data` 帧 + 心跳。 |

SHA-256（用于确认夹具未被改动）：

```
9f9ceedbe7031ce5db647ad10d8b48dba96f2cadf1524fef8e6c7f7f67fdfee3  openapi.json
33e5ad20a2dc9e95434c83824251295038a28227c4cf454229d311c9772bf387  sse/events-stream.txt
493673cff964fceff7fd2f235e18ffd03eadec1a6ee216997895469cf1fb7133  sse/run-events-stream.txt
```

## 结论

| 指标 | 值 |
|---|---|
| 端点组 | **14** |
| 方法级端点 | **44** |
| 路径 | **38** |
| OpenAPI 组件 schema | 12 |
| `openapi.json` 大小 | 38,243 字节 |
| `events-stream.txt` | 456 字节 |
| `run-events-stream.txt` | 1,115 字节 |

按组计数：health 1、auth 5、dashboard 2、events 1、runs 9、schedule 3、
findings 7、repositories 2、keywords 5、meta 3、validations 1、revalidation 2、
settings 2、audit 1。

`openapi.json` 已被 `serde_json` 成功解析：

```
serde_json OK: 38243 bytes, 38 paths, 44 operations
```

## 导出来源

- 基线仓库：`C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner`
- 基线提交：`e2911a8`（`baseline: snapshot before GitLab multi-platform implementation`），
  通过独立 `git worktree` 检出；**没有**使用当前 HEAD `bab5024`（后者路由更多，契约已漂移）。
- 包版本：0.3.0（`pyproject.toml`）；FastAPI 应用内的 `version="0.1.0"` 是历史常量，
  因此 `openapi.info.version` 是 `"0.1.0"`。
- 运行时（本机）：
  - Python 3.12.10
  - FastAPI 0.165.0，Starlette 1.10.0，Pydantic 2.14.4，pydantic-settings 2.16.3
  - SQLModel 0.0.50，Uvicorn 0.54.0，httpx 0.28.1
  - argon2-cffi 25.1.0，cryptography 50.0.2，itsdangerous 2.2.0，PyYAML 6.0.3
- `openapi.json`：在临时 worktree 中启动 `app.main:app`（Uvicorn，127.0.0.1），
  用 HTTP `GET /openapi.json` 取响应体并**按原字节**保存；不是 `json.dumps` 重排。
- `endpoints.md`：以 OpenAPI 的方法/路径/参数/请求体为基础，
  结合 `panel/backend/app/routers/*.py`、`schemas.py`、`models.py`、
  `realtime.py`、`jobs/ingest.py` 与运行时探针补全响应形状和错误码。
- SSE：用同一进程内的真实 ASGI 应用 + `httpx.Client.stream(...).iter_raw()`
  捕获原始字节。**未启动任何真实扫描**；`ScanRun`/`RunEvent` 是临时 SQLite 中的
  合成夹具行（status=`running`），面板事件由 `app.state.realtime.publish(...)`
  在捕获过程中发布。
- 未使用生产数据库、生产配置或真实 Key；所有环境变量都是临时 dummy 值。

## 如何重新生成

以下命令在 Windows PowerShell 下验证过；临时目录可任选，勿放进 Rust 仓库。
脚本本身按约束不入库，只提交 JSON/md/txt。

### 1. 检出 0.3.0 worktree

```powershell
$base = "C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner"
$tmp  = Join-Path $env:TEMP "akc-030-baseline"
git -C $base worktree add $tmp e2911a8
```

### 2. 依赖

面板后端不在 `pyproject.toml` 的运行时依赖里声明（0.3.0 只声明 PyYAML），
需要本机已安装：

```powershell
python -m pip install fastapi uvicorn sqlmodel pydantic-settings `
  argon2-cffi cryptography itsdangerous PyYAML httpx
```

### 3. 临时环境变量

```powershell
$data = Join-Path $env:TEMP "akc-030-baseline-data"
New-Item -ItemType Directory -Force $data, "$data\runs", "$data\reports", "$data\workspace" | Out-Null
$env:PANEL_SECRET_KEY = "<至少 32 字符的临时随机串>"
$env:PANEL_ADMIN_PASSWORD = "<临时管理员 password>"
$env:PANEL_DB_PATH = "$data\panel.db"
$env:PANEL_RUNS_DIR = "$data\runs"
$env:PANEL_REPORTS_DIR = "$data\reports"
$env:PANEL_WORKSPACE = "$data\workspace"
$env:PANEL_COOKIE_SECURE = "false"
$env:PANEL_VALIDATION_WORKER_ENABLED = "false"
```

注意：`Settings.validate_runtime()` 会拒绝空值、短于 32 的 `secret_key`
以及 `deploy/.env` 里的占位串；`PANEL_ADMIN_PASSWORD` 必填。
应用启动时会在 `$data` 下建库、建 admin、执行 `JobManager.recover()` 与
`backfill_shared_scan_state()`；不会启动扫描。

### 4. 导出 `/openapi.json`

在 `panel\backend` 下启动：

```powershell
cd $tmp\panel\backend
python -m uvicorn app.main:app --host 127.0.0.1 --port 8765
```

另开一个 shell，按原始字节保存：

```powershell
$out = "C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner-rust\fixtures\api\openapi.json"
Invoke-WebRequest "http://127.0.0.1:8765/openapi.json" -OutFile $out
```

不要格式化/重排；本夹具就是服务端返回的原始 JSON 字节。

### 5. 登录与 CSRF

```python
import httpx

client = httpx.Client(base_url="http://127.0.0.1:8765")
csrf = client.get("/api/auth/csrf").json()["csrf_token"]
login = client.post(
    "/api/auth/login",
    json={"username": "admin", "password": "<admin password>"},
    headers={"x-csrf-token": csrf},
)
csrf = login.json()["csrf_token"]   # 登录会轮换 CSRF；旧 token 立即失效
```

`httpx.Client` 会自动保存 `panel_session`/`panel_csrf` Cookie。
`POST /api/auth/login` 本身也要 CSRF 头；不先取 token 会得到
`403 {"detail":"CSRF token missing or invalid"}`。

### 6. 捕获两种 SSE

要在数据流中出现业务帧，应用必须和触发方在同一进程（这样能拿到
`app.state.realtime`），或用真实扫描产生事件（本任务禁止）。
本夹具采用同一进程内的 Uvicorn：

- 面板流：建立 `/api/events/stream` 后先收到
  `event: ready\ndata: {"status":"connected"}\n\n`，随后在捕获线程调用
  `app.state.realtime.publish("run.status", {...})` 等发布 3 条消息；
  继续读到 `: heartbeat\n\n` 后关闭。
- run 流：直接向临时 SQLite 插入一条 `ScanRun(status="running")` 和 3 条
  `RunEvent`（`pipeline_start`、`repo_discovered`、`finding`），
  以 `after_id=0` 打开 `/api/runs/<id>/events/stream`，读到 3 个
  `id/event/data` 帧后再等 15 秒心跳，关闭。

用 `httpx` 的原始字节接口写文件，避免文本换行/编码转换：

```python
buf = bytearray()
with client.stream("GET", "/api/runs/<id>/events/stream?after_id=0") as resp:
    with open("run-events-stream.txt", "wb") as fh:
        for chunk in resp.iter_raw():
            fh.write(chunk)
            buf.extend(chunk)
            if b": heartbeat" in buf:
                break
```

心跳是**空闲 15 秒**才发送；捕获完整样例需要等约 15 秒/条流。

### 7. 响应形状与错误码探针

用同一临时库插入合成 `Repository`、`Finding`、`ValidationRecord`、`KeywordStat`
后依次 GET 各列表/详情端点，记录 JSON 形状；错误探针：

- 无 Cookie GET → 401
- 无 CSRF 头 POST → 403
- 不存在的 run → 404
- active run 上 retry/delete → 409
- 预插入 4 条 active run 后 POST /api/runs → 429
- 连续 5 次错误登录后第 6 次 → 429
- 非法 `scan_mode` → 422

**不要**在空库上调用成功的 `POST /api/runs` 或 `POST /api/schedule/run-now`，
它们会真正启动扫描子进程。

### 8. 清理

```powershell
git -C $base worktree remove --force $tmp
```

### 9. 校验

端点计数：

```powershell
python -c "import json; d=json.load(open('fixtures/api/openapi.json',encoding='utf-8')); print(len(d['paths']), sum(1 for p in d['paths'].values() for m in p if m in ('get','post','put','patch','delete')))"
# 期望：38 44
```

`serde_json` 解析（一次性 crate，任意临时目录；不要入库）：

```toml
# Cargo.toml
[package]
name = "serde-validate"
version = "0.0.0"
edition = "2021"

[dependencies]
serde_json = "1"
```

```rust
// src/main.rs
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let paths = value.get("paths").unwrap().as_object().unwrap();
    let ops: usize = paths.values().map(|p| p.as_object().unwrap().keys()
        .filter(|m| matches!(m.as_str(), "get"|"post"|"put"|"patch"|"delete")).count()).sum();
    println!("serde_json OK: {} bytes, {} paths, {} operations", bytes.len(), paths.len(), ops);
}
```

本机使用 GNU Rust 工具链（默认 MSVC 工具链缺 `link.exe`）：

```powershell
cargo +stable-x86_64-pc-windows-gnu run --offline --target x86_64-pc-windows-gnu -- `
  C:\Users\BY9700\Desktop\ai-key-scanner\ai-key-scanner-rust\fixtures\api\openapi.json
# serde_json OK: 38243 bytes, 38 paths, 44 operations
```

Markdown 端点计数：`endpoints.md` 的 `### N.N` 端点头应为 **44** 条，
附录 A 的端点总表也应有 **44** 行。

## 哪些是实测、哪些是推断

### 实测（运行时）

- `openapi.json`：Uvicorn 实际服务的 `GET /openapi.json` 原始响应字节。
- 请求体 schema、查询参数默认值/上限：来自 OpenAPI（由 0.3.0 代码生成）。
- 200 响应形状：临时库合成数据后实际 GET 得到；`endpoints.md` 的字段列表来自这些响应。
- 错误：`401`（未登录）、`403`（缺 CSRF）、`404`（run 不存在）、
  `409`（active run retry/delete）、`429`（active run 上限、登录限流）、
  `422`（非法 scan_mode）均已实际触发。
- 两种 SSE 的原始字节：真实 ASGI 应用捕获，包含 ready/data-only/心跳与
  id/event/data/心跳；见字节数与哈希。
- 登录轮换 CSRF、CSRF 覆盖 login/logout：实际复现（旧 token 会 403）。

### 推断（代码 + 单一分支实测）

- `POST /api/runs` 的 **201 成功响应**没有实际触发（会启动真实扫描）；
  其形状按同一 `run_to_dict()` 序列化器 + 合成 run 的 GET 推断。
- `POST /api/schedule/run-now` 的 200 成功分支没有实测（同样会启动扫描）；
  409 的 `detail` 来自 `ScanLaunchError` 代码路径。
- `POST /api/runs` 的 `400`/`500`、`stop` 的 `409 run is not active`、
  `retry` 的 `400 run parameters are invalid` 来自代码，未逐一触发。
- `download` 成功响应（`FileResponse` 的媒体类型、`Content-Disposition`）未实测，
  按 Starlette `FileResponse` 行为推断；其 400/404/409 来自代码。
- `manual` 验证结果对象随厂商/模式变化；只实测到
  `NO_QUOTA_ENDPOINT` 的无操作分支，其余键按 `validation_service` 代码推断。
- `meta/providers` 的 provider 规格是数据驱动的（0.3.0 `provider_defaults()` +
  magpie preset）；`endpoints.md` 记录的是本机 0.3.0 数据上的键集合。
- `openapi.json` 的**精确字节**受 FastAPI/Starlette 版本影响（本机为
  FastAPI 0.165.0 生成的 OpenAPI 3.1.0）；路径/参数/请求体应与 0.3.0 代码一致，
  但换 FastAPI 版本重导出可能改变 JSON 排版/字节。语义以 `endpoints.md` 为准。
- 错误 `detail` 的英文串按 0.3.0 源码冻结；其中 401/403/404/409/429 已实测，
  其余按源码。
- run 流的 `RunEvent.id` 在合成库中从 1 开始；真实库中的绝对值无契约意义，
  下游只应断言 `id` 单调与格式。
- 面板流的 `ts` 是捕获时 `time.time()`，**每次生成都不同**；字节级测试应先归一化
  该数值。run 流样例的 payload 是固定合成数据，因此可稳定比对。

### 已知缺口 / 不实现

- OpenAPI **没有**声明安全方案、401/403/404/409/429 响应；响应 schema 全是
  `additionalProperties: true`。不要从 OpenAPI 生成响应类型。
- OpenAPI 把 SSE、CSV、文件下载都声明成 `application/json`（FastAPI 对
  `StreamingResponse`/`FileResponse` 的默认推断），与实际不符；以 `endpoints.md` 为准。
- `info.version` 是 `"0.1.0"`，不是 0.3.0。
- 没有真实扫描产物（`report.json`/`events.jsonl` 等）；`run.summary`/`progress`
  的形状只做了合成样例，真实报告结构属于扫描器契约，不在本夹具范围。
- 没有实测 `POST /api/runs` 的 201 响应中的 `files`（需要扫描产物）；`files`
  的集合/顺序按代码记录为“已存在文件的子集、顺序未定义”。
- 0.3.0 不实现 `/api/tokens`、`/api/schedules` CRUD、`/api/validations/bulk|{id}`
  （见 `docs/DESIGN.md`），本夹具中也不存在。
- 没有真实 Gitee token / 验证 Key；`gitee_token`/`api_key` 的写入路径仅按
  schema 与代码记录，没有对真实厂商发起验证请求。

## 敏感信息

- 夹具内没有生产 token/key/凭据。
- run 流样例中的 Key 是合成脱敏值 `sk-abc***xyz`；面板流中的 run id/消息也是合成值。
- `openapi.json` 只包含 schema 字段名（如 `gitee_token`、`api_key`），不包含值。
- 路径段与请求体字段名中的 `password` 是 0.3.0 的公开路由/字段标识，不是凭据。
- 重新生成时使用临时 dummy 环境变量，并在结束后删除临时 DB/worktree。

## 复现时容易踩的坑

1. 登录会轮换 CSRF token：必须使用 login 响应里的新 `csrf_token`。
2. `POST /api/auth/login` 和 `POST /api/auth/logout` 也受 CSRF 中间件保护。
3. 当前 HEAD `bab5024` 不是 0.3.0；必须 checkout `e2911a8`。
4. 不要用 `app.openapi()` 的 Python 对象重新序列化；要保存 HTTP 原始字节。
5. 空库上成功调用 `POST /api/runs`/`run-now` 会真正启动扫描；测 429 需先插入
   `max_active_runs` 条 active run。
6. 面板 SSE 的 `ts` 不稳定；run SSE 心跳要等 15 秒才出现。
7. `PANEL_SECRET_KEY` 必须 ≥32 字符，且不能是 `deploy/.env` 的占位串。
