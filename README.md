# TinyRobots (Rust + Svelte 5)

高性能、极低内存占用的 **Rust (Tokio + Axum + SQLite/FTS5) + Svelte 5 Runes** 全栈重构版，100% 平滑兼容原 Python `TinyRobots` 的 `.env`、`config.yaml` 与 SQLite 数据库（含全部 15 张表、FTS5 中文三元组检索、L1/L2 长期记忆、私房印象 `persona_note`、好感度、滚动前情摘要、表情包文件目录、天气订阅与额度重置记录）。

## 核心亮点

- **极致轻量与零外部依赖**：Svelte 5 + Tailwind CSS v4 静态产物通过 `rust-embed` 直接编入单一二进制文件；纯 `rustls`（无 OpenSSL 依赖）、`rusqlite bundled` 内置 SQLite 3 + FTS5 trigram（无需宿主机 `libsqlite3`）；零外链 CDN，内网/离线完全可用。
- **1:1 完整功能对齐**：
  - **QQ 官方机器人 API v2**：WebSocket 长连接 / Webhook + Ed25519 验签、Token 自动刷新、15 项指令与别名、消息防抖合并、富媒体图片/表情包收发、被动分片与拟人延迟。
  - **AI 核心引擎**：4 协议（`openai` / `openai_responses` / `anthropic` / `gemini`）、Thinking 强度控制与 `glm-5.4` 中文始终思考自动降级、Prompt Prefix Cache 排布、多气泡拆分、`[MEME]`/`[MEME_SEARCH]`/12 情绪桶兜底、`[DRAW]`/`[DRAW_EDIT]` 生图与改图、三层长期记忆、滚动前情压缩、动态好感度与防复读天气感想。
  - **多源重置监控与区级天气**：6 类抓取器（Antigravity / ResetBeacon / AIHot / V2EX / RSS-Atom / JSON API）、权威优先跨源去重、静默时段与指数退避推送队列；Nominatim 行政区划 + Open-Meteo 预报。
  - **Web 管理控制台（56 API + 原生 HTTPS TLS）**：Svelte 5 Runes 五大面板（模型与供应商、聊天设置与演练场、对话记录与记忆管理、本地/MemeCub/ChineseBQB 表情包库、监控概览与天气订阅）。

---

## 快速开始

### 1. 准备配置文件（与原 Python 版 100% 通用）

```bash
cp .env.example .env
cp config.example.yaml config.yaml
# 编辑 .env，至少填写 QQ_BOT_APP_ID、QQ_BOT_CLIENT_SECRET 与 ADMIN_PASSWORD
```

> **从原 Python `TinyRobots` 无缝迁移**：直接将原有 `.env`、`config.yaml` 与 `data/` 目录（含 `tinyrobots.db` 及 `data/memes/`）复制或挂载到本项目同级目录即可，无需任何手工数据迁移，全部记忆、好感度、表情包、天气订阅和重置记录开箱即用。

---

### 2. 本地源码构建与运行（Windows / Linux / macOS）

前置环境：Rust 1.85+、Node.js 22+、`pnpm`。

#### Windows (PowerShell)

```powershell
# 1. 构建 Svelte 5 前端产物（将自动内嵌进 Rust 二进制）
Set-Location frontend
pnpm install --frozen-lockfile
pnpm run build
Set-Location ..

# 2. 编译 Release 二进制
cargo build --release

# 3. 常用 CLI 命令
.\target\release\tinyrobots.exe status -c config.yaml
.\target\release\tinyrobots.exe check --preview -c config.yaml
.\target\release\tinyrobots.exe seed -c config.yaml
.\target\release\tinyrobots.exe latest --limit 8 -c config.yaml
.\target\release\tinyrobots.exe test-push --dry-run -c config.yaml
.\target\release\tinyrobots.exe run -c config.yaml
```

#### Linux / macOS

```bash
# 1. 构建前端
(cd frontend && pnpm install --frozen-lockfile && pnpm run build)

# 2. 编译 Release 二进制
cargo build --release

# 3. 启动（监控 + QQ 机器人 + Web 管理控制台）
./target/release/tinyrobots run -c config.yaml

# 可选参数：
#   --dry-run      不真实推送 QQ（本地联调）
#   --mode         覆盖 QQ 模式（websocket / webhook / push_only）
#   --no-web       仅运行监控与 QQ 机器人，不启动 Web 控制台
```

---

### 3. Docker 一键部署（目标镜像 < 30MB）

```bash
# 构建并后台启动
docker compose up -d --build

# 查看实时日志
docker compose logs -f tinyrobots

# 查看镜像体积与实时内存占用
docker images tinyrobots-rs:latest
docker stats --no-stream tinyrobots
```

#### 开启原生 HTTPS TLS

在 `.env` 中指定证书路径并将证书目录挂载到容器：

```env
WEB_PORT=2087
SSL_CERTFILE=/app/certs/fullchain.pem
SSL_KEYFILE=/app/certs/privkey.pem
```

服务启动后将自动切换为原生 `rustls` HTTPS 监听。

---

## 开发与自动化测试

```bash
# 前端类型检查与构建（严格 Svelte 5 Runes）
(cd frontend && pnpm run check && pnpm run build)

# 后端严格静态检查与全量自动化测试（覆盖 Phase 2 ~ Phase 5 全部核心链路）
cargo clippy --all-targets -- -D warnings
cargo test
```
