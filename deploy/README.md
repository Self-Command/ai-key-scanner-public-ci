# 部署（Compose / 镜像）

本目录是 M6（Task 6.4）的 Docker Compose 部署入口：`api`（Rust 面板 + 扫描器 + Kingfisher）、
`web`（Next.js standalone）、`postgres:16`，外加一次性 `migrate` 初始化服务。

完整说明（安全边界、构建、迁移、Kingfisher 校验、健康检查、备份/回滚、故障排查）见
[`../docs/DEPLOY.md`](../docs/DEPLOY.md)。

## 快速开始

```bash
cd deploy
cp .env.example .env

# 生成随机值，分别替换 .env 里的占位符（不要提交 .env）
openssl rand -hex 32     # PANEL_SECRET_KEY
openssl rand -hex 32     # POSTGRES_PASSWORD，并同步到 DATABASE_URL
openssl rand -hex 16     # PANEL_ADMIN_PASSWORD（首次登录用）
```

`.env` 中至少确认：

- `DATABASE_URL` 与 `POSTGRES_PASSWORD` 的密码一致；
- `PANEL_SECRET_KEY` ≥ 32 字符；
- `PANEL_ADMIN_PASSWORD` 已填写（模板默认为空，未填时 migrate 会失败）；
- 需要扫描 Gitee 时填 `GITEE_TOKEN`（不要提交）。

启动并检查：

```bash
docker compose up -d --build
docker compose ps
curl -fsS http://127.0.0.1:8000/api/health
```

打开 <http://127.0.0.1:3000>。首次启动由 `migrate` 服务执行 `akc-panel migrate` 和一次
`akc-panel create-admin`（用户名 `PANEL_ADMIN_USERNAME`，密码取 `PANEL_ADMIN_PASSWORD`）；
用这两项登录，之后可在设置页改密码。

`api`/`web` 只发布在宿主 `127.0.0.1`；容器内 `api` 监听 `0.0.0.0:8000` 以便 `web` 通过
`http://api:8000` 代理，不要把宿主端口改成 `0.0.0.0`。

## 文件

| 文件 | 用途 |
|---|---|
| `docker-compose.yml` | postgres / migrate / api / web 编排 |
| `.env.example` | 配置模板（无真实密钥） |
| `../Dockerfile` | Rust api 镜像（无 Python，内置 Kingfisher v2.20.0） |
| `../.dockerignore` | api 构建上下文过滤 |
| `../docs/DEPLOY.md` | 完整部署与运维手册 |

## 常用命令

```bash
# 只校验编排（无需启动）
docker compose -f docker-compose.yml config

# 手工重跑迁移（幂等）
docker compose run --rm migrate

# 验证 Kingfisher 版本
docker compose exec api /opt/kingfisher/kingfisher --version

# 日志 / 停止（保留数据卷）
docker compose logs -f api
docker compose down
```
