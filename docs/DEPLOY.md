# 部署与运维（M6 / Task 6.4）

本文是 Rust 版 AI Key Scanner 的部署手册，对应 `docs/DESIGN.md` §11、`docs/SPEC.md` §7/§9.2
与 `docs/PLAN.md` Task 6.4。部署文件在仓库根目录的 `Dockerfile`、`.dockerignore` 和 `deploy/`。
所有命令默认在仓库根目录执行；标注 `cd deploy` 的除外。

**范围**：Rust 面板 API + 扫描 CLI + Kingfisher v2.20.0 的 api 镜像、Next.js standalone web 镜像、
PostgreSQL 16、Compose 编排、迁移、健康检查、备份/回滚。镜像内**没有 Python/pip**。

---

## 1. 拓扑与安全边界

```
浏览器 ──127.0.0.1:${WEB_PORT:-3000}──▶ web 容器 (0.0.0.0:3000)
                                          │ Next.js rewrite /api/*
                                          ▼
                                   api 容器 (0.0.0.0:8000)
                                   ├─ akc-panel（axum 面板）
                                   ├─ akc-cli / gitee-key-scan（子进程扫描）
                                   ├─ /opt/kingfisher/kingfisher (v2.20.0)
                                   └─ DATABASE_URL ──▶ postgres:16 (5432，无宿主端口)
```

| 服务 | 容器内监听 | 宿主发布 | 说明 |
|---|---|---|---|
| `api` | `0.0.0.0:8000`（`PANEL_BIND`） | `127.0.0.1:${PORT:-8000}` | 只允许本机/`web` 访问 |
| `web` | `0.0.0.0:3000` | `127.0.0.1:${WEB_PORT:-3000}` | `/api/*` 反向代理到 `http://api:8000` |
| `postgres` | `5432` | 不发布 | 仅 Compose 默认网络内可达 |
| `migrate` | 无端口 | 无 | 一次性 `akc-panel migrate` + 首次管理员引导，退出 0 后 api 才启动 |

**为什么是“容器内 0.0.0.0、宿主 127.0.0.1”**：

- 容器内必须监听 `0.0.0.0`，否则同一 Docker 网络里的 `web` 无法通过 `api:8000` 访问它
  （`DESIGN.md` D21 / B5）。
- 宿主机只发布到 `127.0.0.1`，因此 API 和 Web 不会暴露到局域网或公网；`postgres` 完全不发布。
- 需要远程访问时，用 SSH 隧道（`ssh -L 3000:127.0.0.1:3000 user@host`）或在前方加 HTTPS
  反向代理（Caddy/Nginx）。**不要把 compose 的端口改成 `0.0.0.0`**，也不要给 postgres 加
  `ports`。
- 反向代理场景在 `deploy/.env` 设置 `PANEL_ALLOWED_HOSTS=你的域名,api,web,localhost,127.0.0.1`
  与 `PANEL_COOKIE_SECURE=true`。

数据卷：

| 卷 | 挂载点 | 内容 |
|---|---|---|
| `gitee-key-scan_pgdata` | `/var/lib/postgresql/data` | PostgreSQL 数据 |
| `gitee-key-scan_panel-data` | `/data` | `runs/`（每次 run 的 `events.jsonl`、报告）、`state/`（`state-*.db`）、`reports/`、`workspace/`（扫描工作目录 + Kingfisher 软链） |

> 卷名前缀由 compose 项目名 `gitee-key-scan` 决定；以 `docker volume ls` 为准。

---

## 2. 前置条件

- Docker Engine 24+ / Docker Desktop（Linux containers）。
- Docker Compose v2（`docker compose version`）；需要 `depends_on.condition:
  service_completed_successfully`。
- 构建 api 需要 BuildKit（Docker 23+ 默认启用；多架构构建另需 buildx + QEMU）。
- 约 4 GB 可用磁盘（Rust 编译缓存 + 两个镜像 + Postgres 数据）。
- 宿主端口 `8000`/`3000` 未被占用，或改 `deploy/.env` 的 `PORT`/`WEB_PORT`。
- `git`、`curl` 只安装在 api **镜像内**，宿主不需要 Python/Node/Rust 也能运行成品镜像。

---

## 3. 镜像与构建

### 3.1 镜像内容

| 镜像 | 基础 | 内容 |
|---|---|---|
| `gitee-key-scan-api:${IMAGE_TAG}` | `debian:bookworm-slim` | `akc-panel`、`akc-cli`（并建立 `gitee-key-scan` 软链）、`git`、`curl`、`ca-certificates`、`libssl3`、Kingfisher v2.20.0；无 Python |
| `gitee-key-scan-web:${IMAGE_TAG}` | `node:24-alpine` | Next.js standalone（`panel/frontend/Dockerfile` 原样复用） |
| `postgres:16` | 官方镜像 | 数据卷 + `pg_isready` 健康检查 |

### 3.2 构建产物名（与 `Cargo.toml` 一致）

- `crates/akc-cli/Cargo.toml`：`[[bin]] name = "akc-cli"`，clap 显示名 `gitee-key-scan`。
  构建：`cargo build --release -p akc-cli --bin akc-cli`。
- `crates/akc-panel/Cargo.toml`：包 `akc-panel` 的二进制 `akc-panel`（面板 API / 迁移入口）。
  构建：`cargo build --release -p akc-panel --bin akc-panel`。
- 镜像内复制为 `/usr/local/bin/akc-cli`、`/usr/local/bin/akc-panel`，并建立
  `/usr/local/bin/gitee-key-scan -> akc-cli`，因此面板启动的扫描子进程默认命令名可用。

> 构建上下文根目录的 `rust-toolchain.toml` 固定的是 Windows GNU 通道；`Dockerfile` 只复制
> `Cargo.toml`/`Cargo.lock`/`crates`，Linux builder 使用官方 `rust:1-bookworm` 镜像的 stable，
> 不受该文件影响。

### 3.3 构建命令

```bash
# 推荐：让 Compose 同时构建 api 和 web
docker compose -f deploy/docker-compose.yml build

# 或分开构建
docker build -t gitee-key-scan-api:0.1.0 .
docker build -t gitee-key-scan-web:0.1.0 panel/frontend \
  --build-arg API_PROXY_URL=http://api:8000
```

首次构建会下载 Rust 依赖并编译整个 workspace，通常需要数分钟。`Dockerfile` 使用 BuildKit
cache mount 缓存 Cargo registry 和 `target/`，重复构建会快很多。

### 3.4 多架构（amd64 / arm64）

Kingfisher 官方 release 提供 Linux x64/arm64 包；`Dockerfile` 按 BuildKit 的 `TARGETARCH`
选择资产、校验 SHA-256，并在构建阶段执行 `--version`：

| `TARGETARCH` | Kingfisher 资产 | 固定 SHA-256 |
|---|---|---|
| `amd64` | `kingfisher-linux-x64.tgz` | `825a5e89cdf6c0d52e85bf029061f76ad6ba7cc6e55406c6eb9f68572ee6b774` |
| `arm64` | `kingfisher-linux-arm64.tgz` | `245c34ee00caf24bffe9fed54a23bcb617fe95a0755ff881ef7d2c869f9d4ad7` |

```bash
# 本机架构
docker compose -f deploy/docker-compose.yml build

# 多架构（需要 buildx；amd64 上构建 arm64 需 QEMU，编译会很慢）
docker buildx build --platform linux/amd64,linux/arm64 \
  -t registry.example.com/gitee-key-scan-api:0.1.0 --push .
```

`TARGETARCH` 不是 `amd64`/`arm64` 时构建会明确失败；不要用宿主二进制替换镜像内的
Kingfisher（`DESIGN.md` §10 供应链要求固定版本 + 校验和）。

### 3.5 Kingfisher v2.20.0（固定路径）

- 版本：`v2.20.0`，路径：`/opt/kingfisher/kingfisher`。
- 构建阶段执行 `sha256sum -c` 校验下载包，并执行 `/opt/kingfisher/kingfisher --version`
  断言输出包含 `2.20.0`；校验失败则镜像构建失败。
- 运行期默认解析顺序（`SPEC.md` §7）：`--kingfisher-bin` > `PANEL_KINGFISHER_BIN` >
  `tools/kingfisher/kingfisher` > `PATH`。面板以 `/data/workspace` 为工作目录启动扫描子进程，
  镜像已建立 `/data/workspace/tools/kingfisher/kingfisher -> /opt/kingfisher/kingfisher`，
  因此默认路径可用；同时设置了 `PANEL_KINGFISHER_BIN=/opt/kingfisher/kingfisher`。
- **注意**：如果你把 `/data` 换成宿主 bind mount 或已有旧卷，镜像初始化时写入的软链可能不存在。
  在容器内重建：`docker compose exec -u root api ln -sf /opt/kingfisher/kingfisher
  /data/workspace/tools/kingfisher/kingfisher`，或手工给 CLI 传
  `--kingfisher-bin /opt/kingfisher/kingfisher`。
- 修改 `KINGFISHER_VERSION` 必须同时更新 `Dockerfile` 中两个架构的 SHA-256；否则构建会失败。

---

## 4. 配置（`deploy/.env`）

```bash
cd deploy
cp .env.example .env
```

`.env` 已被 gitignore（根 `.gitignore` 的 `.env`/`.env.*`，以及 `.dockerignore`），
**不要提交**。至少修改以下值：

```bash
openssl rand -hex 32     # PANEL_SECRET_KEY
openssl rand -hex 32     # POSTGRES_PASSWORD（同步到 DATABASE_URL）
openssl rand -hex 16     # PANEL_ADMIN_PASSWORD（首次登录）
```

把同一个 PostgreSQL 密码同时写入 `POSTGRES_PASSWORD` 和 `DATABASE_URL`：

```dotenv
POSTGRES_PASSWORD=<上一步生成的值>
DATABASE_URL=postgres://panel:<上一步生成的值>@postgres:5432/panel
```

推荐用十六进制密码（只含 `0-9a-f`），这样不需要 URL 编码。若使用含 `@ : / # ? %` 的密码，
必须按 URL 规则编码（例如 `@` → `%40`），且两处保持一致。

| 变量 | 默认/示例 | 说明 |
|---|---|---|
| `POSTGRES_DB` / `POSTGRES_USER` | `panel` / `panel` | 改了要同步改 `DATABASE_URL` |
| `POSTGRES_PASSWORD` | 占位符 | Postgres 容器密码；必须替换 |
| `DATABASE_URL` | `postgres://panel:…@postgres:5432/panel` | 面板 sqlx 连接串；密码必须与上一项一致 |
| `PANEL_SECRET_KEY` | 占位符 | 会话签名/Fernet 派生密钥，≥ 32 字符；必须替换 |
| `PANEL_COOKIE_SECURE` | `false` | 反向代理 HTTPS 时设 `true` |
| `PANEL_ALLOWED_HOSTS` | `localhost,127.0.0.1,api,web` | Host 头白名单；加公网域名 |
| `PANEL_ADMIN_USERNAME` | `admin` | 首次启动的管理员用户名；`create-admin` 参数 |
| `PANEL_ADMIN_PASSWORD` | 空（必须填） | 管理员密码，由 `akc-panel create-admin` 从环境读取（绝不进 argv）；为空时首次引导失败 |
| `PANEL_BIND` | `0.0.0.0:8000` | 容器内监听地址；由镜像/编排固定，勿改成 `127.0.0.1` |
| `PANEL_MAX_ACTIVE_RUNS` | `4` | 全局并发 run 上限 |
| `PANEL_MAX_ACTIVE_RUNS_PER_MODE` | `1` | 同 scan_mode 并发上限 |
| `PANEL_RUN_TIMEOUT_SECS` | `28800` | 整次扫描硬截止（8 小时）；超时写 `partial/run_deadline_exceeded` |
| `PANEL_SCAN_PROGRESS_TIMEOUT_SECS` | `600` | 扫描事件文件无 heartbeat 的失联阈值 |
| `GITEE_TOKEN` | 空 | 可选；面板派生的扫描子进程继承该环境变量。为空时扫描只依赖 `config.toml` |
| `PORT` / `WEB_PORT` | `8000` / `3000` | **仅宿主**发布端口，均绑定 `127.0.0.1` |
| `API_PROXY_URL` | `http://api:8000` | Next.js 构建参数 + 运行环境；改了要重建 web |
| `IMAGE_TAG` | `0.1.0` | api/web 镜像 tag；回滚时改回旧 tag |
| `KINGFISHER_VERSION` | `v2.20.0` | 仅构建参数；固定版本，不要随意改 |

配置优先级（`SPEC.md` §7）：CLI 参数 > 环境变量 > `config.toml` > 默认值。
面板二进制同时接受 `PANEL_*` 与 `AKC_PANEL_*` 名称（`AKC_PANEL_*` 优先）；本编排统一使用
`PANEL_*` 以保持 0.3.0 名称。数据目录在镜像内固定为 `/data/{runs,state,reports,workspace}`。

Gitee token 也可放在面板 workspace 的 `config.toml`（`[gitee].token`）；容器内路径为
`/data/workspace/config.toml`，该文件同样不能提交。

**首次登录 / 管理员引导**：`migrate` 服务先执行 `akc-panel migrate`，再在首次启动时执行
`akc-panel create-admin --username "$PANEL_ADMIN_USERNAME"`（密码只从
`PANEL_ADMIN_PASSWORD`/`AKC_PANEL_ADMIN_PASSWORD` 读取，不经过命令行参数，也不打印）。
成功后写入标记 `/data/.admin-bootstrapped`，后续 `docker compose up` 不会重置在 UI 中改过的
密码。首次登录用户名 `PANEL_ADMIN_USERNAME`（默认 `admin`），密码为 `.env` 中的
`PANEL_ADMIN_PASSWORD`。

需要重置管理员密码或数据库已重建但标记仍在时，显式执行：

```bash
cd deploy
docker compose run --rm api akc-panel create-admin --username admin
# 密码取自当前 .env 的 PANEL_ADMIN_PASSWORD；幂等，会更新已有用户的哈希
```

从 0.3.0 导入数据时沿用旧用户与 Argon2 哈希，可先用旧密码登录再在设置页修改。

---

## 5. 启动与验证

```bash
cd deploy
docker compose up -d --build
docker compose ps
docker compose logs -f api
```

启动顺序：`postgres` 健康 → `migrate` 执行迁移和首次管理员引导并退出 0 → `api` 启动并健康
→ `web` 启动。`migrate` 非 0 会阻止 `api` 启动，`docker compose logs migrate` 可查看原因。

```bash
# API 健康检查（宿主 loopback）
curl -fsS http://127.0.0.1:8000/api/health

# 容器内健康检查（与 compose healthcheck 相同）
docker compose exec api curl -fsS http://127.0.0.1:8000/api/health

# 打开面板
# http://127.0.0.1:3000
```

`/api/health` 正常返回类似：

```json
{
  "status": "ok",
  "version": "<crate version>",
  "database_ok": true,
  "disk_free_bytes": 0,
  "checked_at": "2026-12-06T05:30:00Z"
}
```

`/api/health` **即使数据库不可用也返回 200**，此时 `status` 为 `"degraded"`、`database_ok`
为 `false`。Compose 的 api healthcheck 只做 HTTP 存活探针；需要就绪判断时用：

```bash
docker compose exec api sh -c \
  "curl -fsS http://127.0.0.1:8000/api/health | grep -q '\"database_ok\":true'"
```

生产告警应同时监控该字段与 `docker compose ps` 的 health 状态。`disk_free_bytes` 目前是
占位值 `0`（`DESIGN.md` §11 的实现注记），不要据此做磁盘告警。

---

## 6. 数据库迁移

- 迁移文件：`crates/akc-panel/migrations/NNNN_*.sql`，**只追加、不修改**；sqlx 在编译期嵌入
  二进制，运行期不依赖源码。
- 编排中的 `migrate` 服务执行 `akc-panel migrate`（幂等），并在首次启动时执行一次
  `akc-panel create-admin`；`api` 通过
  `depends_on: migrate: condition: service_completed_successfully` 等待其成功。
- 手工执行（升级、排障、首次初始化）：

```bash
cd deploy
docker compose run --rm migrate
# 只跑 schema 迁移、跳过管理员引导：
docker compose run --rm migrate akc-panel migrate
# 或直接对 api 服务执行：
docker compose run --rm api akc-panel migrate
```

> `docker compose run --rm migrate` 会重新执行 `command`（迁移 + 首次管理员引导）；由于
> `/data/.admin-bootstrapped` 标记存在，不会覆盖已有管理员密码。

- 迁移记录在 `_sqlx_migrations`，不是 13 张业务表之一。
- **没有 down migration**。回滚镜像前先评估 schema 兼容性；需要降级数据时从备份恢复（§9）。

### 从 0.3.0 SQLite 导入（可选）

不自动导入。先备份，再执行（命令以当前 `akc-panel --help` 为准）：

```bash
cd deploy
docker compose run --rm \
  -v /absolute/path/panel.db:/legacy/panel.db:ro \
  migrate akc-panel import-legacy \
  --source /legacy/panel.db \
  --old-secret "$OLD_PANEL_SECRET_KEY" \
  --secret-key "$PANEL_SECRET_KEY"
```

导入会输出每表行数/跳过数/错误，不打印明文；重复执行应幂等。旧 `panel.db` 只作为导入源，
运行期扫描状态仍用 `/data/state/state-*.db`（SQLite）。`--old-secret` 会出现在进程参数中，
执行后清理 shell history；不要把旧 secret 写进 `.env` 或提交到仓库。

---

## 7. 健康检查

| 服务 | 探针 | 命令/说明 |
|---|---|---|
| `postgres` | `pg_isready` | `pg_isready -U $POSTGRES_USER -d $POSTGRES_DB`，10s 间隔 |
| `migrate` | 退出码 | `service_completed_successfully`；非 0 会阻止 api 启动 |
| `api` | HTTP `curl` | `curl -fsS http://127.0.0.1:8000/api/health`，15s 间隔，start_period 30s |
| `web` | HTTP `wget` | `wget -q -O /dev/null http://127.0.0.1:3000/login`，15s 间隔 |

全部探针使用镜像内自带的 `curl`/`wget`/`pg_isready`，不依赖 Python。查看详细状态：

```bash
docker compose ps
docker inspect --format '{{json .State.Health}}' "$(docker compose ps -q api)"
docker compose logs --tail=100 api
```

---

## 8. 无 Python 验证

镜像构建阶段最后有硬断言：`python3`、`python`、`pip`、`pip3` 任一存在都会使 `docker build`
失败；运行期可再确认：

```bash
docker compose exec api sh -c \
  'command -v python3 || command -v python || command -v pip || echo no-python'
# 期望输出：no-python

docker compose exec api sh -c "dpkg -l | grep -Ei '^ii +(python|pip)' || echo no-python-packages"
```

api 镜像只安装 `ca-certificates`、`curl`、`git`、`libssl3`（`fernet` 的系统依赖），
不安装 Python、pip、编译工具链或 Node。
前端 web 镜像使用 `node:24-alpine`，与 Python 无关。

---

## 9. 备份、升级与回滚

### 9.1 备份

```bash
cd deploy
docker compose exec -T postgres pg_dump -U panel -d panel -Fc > panel-$(date +%F).dump
# 媒体/报告与状态库在 panel-data 卷；如需一并备份：
docker run --rm -v gitee-key-scan_panel-data:/data:ro -v "$PWD:/backup" \
  alpine tar czf /backup/panel-data-$(date +%F).tgz -C /data .
```

（卷名以 `docker volume ls` 为准；上面假定默认项目名 `gitee-key-scan`。）

### 9.2 升级

```bash
cd deploy
# 1) 备份数据库
docker compose exec -T postgres pg_dump -U panel -d panel -Fc > pre-upgrade.dump
# 2) 取新代码，更新 IMAGE_TAG（可选）
# 3) 重建并启动；migrate 会先跑
docker compose build
docker compose up -d
docker compose ps
```

### 9.3 回滚

1. **仅镜像回滚**（schema 仍兼容）：把 `.env` 的 `IMAGE_TAG` 改回旧值，执行
   `docker compose up -d`。若旧镜像未保留，checkout 对应 commit 后重新 `docker compose build`。
2. **schema 不兼容**：先停 api/web，恢复升级前备份，再用旧镜像启动：

```bash
cd deploy
docker compose stop api web
docker compose exec -T postgres pg_restore -U panel -d panel --clean --if-exists < pre-upgrade.dump
IMAGE_TAG=<old> docker compose up -d
```

3. 迁移是只追加的，旧镜像不会删除新表；恢复备份是唯一可靠降级路径。回滚后重新检查
   `/api/health` 与 `docker compose ps`。

---

## 10. 故障排查

| 现象 | 原因/处理 |
|---|---|
| `panel session secret must be at least 32 characters` | `.env` 的 `PANEL_SECRET_KEY` 仍是占位符或太短；`openssl rand -hex 32` 后重启 |
| `panel database URL is empty` | `.env` 的 `DATABASE_URL` 为空；复制模板后填写 |
| `migrate` 退出非 0，api 不启动 | `docker compose logs migrate`；多半是 `DATABASE_URL` 密码与 `POSTGRES_PASSWORD` 不一致、含未编码特殊字符，或 `PANEL_ADMIN_PASSWORD` 为空 |
| 登录 400 `Invalid host header` | 访问域名不在 `PANEL_ALLOWED_HOSTS`；追加后 `docker compose up -d`（loopback 会自动加入） |
| 登录提示用户名/密码错误 | 首次引导被跳过或 DB 重建：`docker compose run --rm api akc-panel create-admin --username admin`（读取当前 `.env` 的 `PANEL_ADMIN_PASSWORD`） |
| web 502 / `/api` 失败 | `api` 不健康或 `API_PROXY_URL` 不是 `http://api:8000`；改后需 `docker compose build web` 重建（rewrite 在构建期固化） |
| `KINGFISHER_MISSING` | 检查 `docker compose exec api ls -l /data/workspace/tools/kingfisher/kingfisher`；旧卷导致软链丢失时按 §3.5 重建 |
| 端口被占用 | 改 `.env` 的 `PORT`/`WEB_PORT`；两个端口都只绑定 `127.0.0.1` |
| `/data` 权限错误 | 旧卷可能由 root 创建；`docker compose down` 后删除对应卷（会丢数据）或 `docker compose exec -u root api chown -R akc:akc /data` |
| 构建报 unsupported TARGETARCH | 只支持 `amd64`/`arm64`；用 `docker buildx build --platform` 指定 |
| 构建 Kingfisher 校验失败 | 下载被代理篡改或版本不匹配；确认 `KINGFISHER_VERSION=v2.20.0` 且未改 Dockerfile 校验和 |

---

## 11. 部署文件清单

| 文件 | 作用 |
|---|---|
| `Dockerfile` | api 镜像：Rust builder、Kingfisher v2.20.0、debian-slim runtime、非 root、健康检查、无 Python 断言 |
| `.dockerignore` | api 构建上下文过滤（排除 target、web、docs、密钥、数据） |
| `deploy/docker-compose.yml` | postgres + migrate + api + web；端口、卷、健康检查、依赖顺序 |
| `deploy/.env.example` | 配置模板（无真实 token/密码） |
| `deploy/README.md` | 快速开始 |
| `docs/DEPLOY.md` | 本手册 |

编排静态校验（不需要启动容器）：

```bash
docker compose -f deploy/docker-compose.yml config >/dev/null
# 带模板变量的一次性检查（不会写 .env）：
docker compose --env-file deploy/.env.example -f deploy/docker-compose.yml config >/dev/null
```
