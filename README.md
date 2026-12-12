# ai-key-scanner (Rust)

Gitee-only AI Key 扫描器的 Rust 重写版：关键词发现 → 仓库过滤 → head/全历史扫描 → 判假/分级 → 报告；可选的独立验证层与 Web 面板。

- 产品基线：`gitee-key-scan 0.3.0`（Gitee-only）
- 验证层基线：`ai-key-scanner bab5024`（322 route / 77 厂商）
- 全历史扫描：外部 Kingfisher v2.20.0（单次调用）
- 面板：0.3.0 Next.js 前端（最小删改）+ Rust axum 后端 + PostgreSQL 16
- 交付：纯 Rust，0 Python

## 快速开始

```bash
# 构建
cargo build --release --workspace

# 测试（workspace）
cargo test --workspace

# 扫描一个本地/远程仓库（head 模式，22 列 CSV）
cargo run -p akc-cli --bin akc-cli -- scan \
  --repo fixtures/repos/.generated/head-key-repo \
  --out scratch/demo --state-db scratch/demo.db

# 关键词发现 + 扫描（需要 Gitee token）
cargo run -p akc-cli --bin akc-cli -- pipeline \
  --query "ai 助手" --max-repos 5 \
  --out scratch/run --state-db scratch/state.db

# canary 自检
cargo run -p akc-cli --bin akc-cli -- canary

# 全历史（需要 Kingfisher；可用 fixtures/kingfisher 桩）
cargo run -p akc-cli --bin akc-cli -- scan \
  --repo <repo> --scan-mode full-history \
  --kingfisher-bin fixtures/kingfisher/kingfisher-stub.cmd
```

产物在 `--out` 目录：`events.jsonl`、`candidates.csv`（22 列，默认明文；`--masked` 脱敏）、`report.json`、`report.md`、`summary.json`。

### 面板

```bash
# PostgreSQL 16（DATABASE_URL）
cargo run -p akc-panel --bin akc-panel -- migrate
cargo run -p akc-panel --bin akc-panel -- create-admin --username admin
cargo run -p akc-panel --bin akc-panel -- serve --host 0.0.0.0 --port 8000
```

前端（`panel/frontend`）：

```bash
cd panel/frontend
npm ci
npm run build
```

容器部署见 `deploy/docker-compose.yml` 与 `docs/DEPLOY.md`（api + web + postgres，宿主仅发布 127.0.0.1）。

## 配置

| 变量/文件 | 用途 |
|---|---|
| `config.toml`（gitignored） | `[gitee] token = "..."` |
| `GITEE_TOKEN` | 环境变量 token（优先于 config.toml） |
| `DATABASE_URL` | 面板 PostgreSQL |
| `PANEL_*` | 面板设置（secret/admin/端口等，保持 0.3.0 名称） |
| `--kingfisher-bin` / `PANEL_KINGFISHER_BIN` | Kingfisher 路径 |

## 目录

```
crates/
  akc-core      领域模型/配置/错误/事件/脱敏
  akc-keyrules  厂商家族与 key 变体
  akc-rules     72 条检测规则（单遍匹配）
  akc-classify  假 Key 过滤/候选分级
  akc-gitee     Gitee widget/API 客户端
  akc-discover  关键词发现
  akc-git       tiered 缓存/cat-file
  akc-scan      head 内置 + API 模式
  akc-history   Kingfisher 全历史/HEAD 适配
  akc-verify    322 路由验证引擎（纯）
  akc-store     SQLite 扫描状态库
  akc-report    CSV/JSON/Markdown
  akc-panel     axum 面板 + PostgreSQL + ingest/import
  akc-cli       CLI/pipeline/canary
panel/frontend  0.3.0 Next.js 前端（最小删改）
fixtures/       控制仓库、Kingfisher 桩、API 夹具、性能清单
docs/           DESIGN/SPEC/PLAN/DEPLOY/PERF/VERIFICATION
```

## 文档

- [设计报告](docs/DESIGN.md)（v1.4，三份子 agent 复检 PASS）
- [工程规范](docs/SPEC.md)
- [实施计划](docs/PLAN.md)
- [部署](docs/DEPLOY.md)
- [性能记录](docs/PERF.md)
- [验证记录](docs/VERIFICATION.md)

## 已知缺口（2026-12-06）

- 前端 Playwright 对实时栈的结果是 10 passed / 2 failed / 3 skipped / 4 did
  not run；2 个失败来自种子 finding 行的点击落到仓库链接而不是详情抽屉，
  需要调整种子数据或行点击目标。设置/关键词用例在修复后通过。
- 真实 Gitee 的 `so.gitee.com` widget 搜索被 Gitee 验证码拦截（HTTP 405）；
  官方 API 路径（`/api/v5/...`）带 token 可用。真实环境的关键词发现需要
  可绕过验证码的出口或改用 API 搜索回退。
- 真实 Kingfisher v2.20.0 可调用并解析；控制仓的合成 key 不在其规则命中
  范围内，因此真实全历史结果为 0（映射路径由桩覆盖）。
- `keywords /live` 的快照形状、部分验证 sweep 语义等细节仍待收口。
- 0.3.0 大样本/1000 仓队列基线未测；`docs/PERF.md` 记录了 Rust 大样本
  1.7s 与 0.3.0 小仓对比。

已实跑：PostgreSQL 16 gated 测试全过、真实面板 run、Compose 镜像构建与
api/web/postgres 健康栈、容器内登录。详见 `docs/VERIFICATION.md`。
- `keywords /live` 快照形状、部分验证 sweep 语义等细节仍待收口（见 PLAN 剩余项）。
