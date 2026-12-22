<div align="center">

# TinyRobots

**极低内存占用的自托管 QQ 官方 AI 聊天、长期记忆、表情包斗图、区级天气与额度重置监控机器人**

基于 **Rust（Tokio + Axum + SQLite/FTS5）** 与 **Svelte 5 Runes** 构建，前后端编译为单一静态二进制，开箱即用。

[![Rust](https://img.shields.io/badge/Rust-1.85%2B-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Svelte 5](https://img.shields.io/badge/Svelte-5_Runes-ff3e00?logo=svelte&logoColor=white)](https://svelte.dev/)
[![SQLite FTS5](https://img.shields.io/badge/SQLite-Bundled_%2B_FTS5-003b57?logo=sqlite&logoColor=white)](https://www.sqlite.org/fts5.html)
[![Docker Image](https://img.shields.io/badge/Docker_Image-28_MB-2496ed?logo=docker&logoColor=white)](Dockerfile)
[![Runtime Memory](https://img.shields.io/badge/Memory-~10_MiB-22c55e)](#实测性能与资源占用)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[核心特性](#核心特性) · [实测性能](#实测性能与资源占用) · [系统架构](#系统架构) · [快速部署](#快速部署) · [QQ 指令速查](#qq-指令速查) · [配置参考](#环境变量与配置) · [开发与测试](#开发与测试)

</div>

---

## 简介

TinyRobots 是一套面向个人与小团队的自托管 QQ 官方机器人平台。它把日常最常用的几项能力整合在一个轻量服务里：

- **像朋友一样聊天的多模态 AI**：支持多厂商协议、思考强度控制、图片理解、生图/改图、表情包斗图与三层长期记忆；
- **多源额度重置监控**：自动追踪 Codex / Antigravity 官方与社区重置动态，权威优先去重后实时推送；
- **区级天气定时播报**：支持精确到区/县的每日播报或仅雨雪提醒；
- **开箱即用的 Web 控制台**：前端通过 `rust-embed` 直接编入二进制，零外链 CDN，内网与公网（原生 HTTPS）均可稳定访问。

> 原 Python（FastAPI + 单页 HTML）版本已完整封存于 [`legacy-python`](https://github.com/Thaintus/TinyRobots/tree/legacy-python) 分支。当前 `main` 分支的 Rust + Svelte 5 版本 **100% 向下兼容原有 `.env`、`config.yaml` 与 SQLite 数据库**，可零损平滑迁移。

---

## 实测性能与资源占用

在 1 vCPU / 960 MiB RAM 的 Linux VPS 上，使用同一份生产数据库（500+ 对话记录、长期记忆、表情包库与 10 个监控源）实测对比：

| 指标 | 原 Python 版（`legacy-python`） | 当前 Rust + Svelte 5 版（`main`） | 变化 |
| :--- | :---: | :---: | :---: |
| **容器运行内存（`docker stats`）** | `60.8 MiB` | **`3.4 ~ 9.8 MiB`** | **降低 84% ~ 94%** |
| **Docker 镜像体积（磁盘 / 内容）** | `254 MB` / `61.2 MB` | **`28 MB` / `8.22 MB`** | **缩减 89%** |
| **进程 / 线程数（`PIDS`）** | `6` | **`3`** | **减半** |
| **冷启动至 QQ 网关就绪** | — | **`~2.4 秒`** | 瞬时启动 |
| **外部系统依赖** | Python + OpenSSL + `libsqlite3` | **零依赖静态二进制**（纯 `rustls` + 内置 SQLite/FTS5 + IANA 时区库） | 无环境摩擦 |

---

## 核心特性

### 1. 多协议 AI 引擎与类人聊天体验
- **四大原生协议**：`OpenAI Chat Completions`、`OpenAI Responses (/v1/responses)`、`Anthropic Claude`、`Google Gemini`。
- **12 套开箱预设**：OpenAI、OpenAI Responses、DeepSeek、Google Gemini、Anthropic Claude、OpenRouter、硅基流动 SiliconFlow、智谱 GLM、Moonshot Kimi、通义千问 Qwen、自定义中转（OneAPI / NewAPI）、Ollama 本地模型。
- **推理与兼容自适应**：全局与单模型独立 Thinking 强度控制；自动识别并缓存 `max_tokens`/`max_completion_tokens`、温度限制及始终思考模型（如 `glm-5.4`）的参数降级。
- **自然聊天节奏**：支持连续发消息防抖合并、拟人多气泡分段发送、每日小状态、按人隔离的动态好感度系统，以及日调用次数 / 全站 Token / 画图次数熔断保护。

### 2. 三层长期记忆与中文全文检索
- **分层记忆模型**：L1 长期用户画像 + L2 事件/经历记忆 + 机器人私人印象（`persona_note`）+ 超长对话自动滚动压缩（Rolling Summary）。
- **低成本按需召回**：内置 SQLite **FTS5 trigram** 中文三元组索引，仅在触发回忆意图时按关键词检索历史片段，不无脑撑爆上下文窗口。
- **后台空闲归纳**：支持为记忆归纳指定独立轻量模型，空闲时段自动提炼新记忆并平缓演进好感度；支持在控制台手动增删改与一键导出 Markdown。

### 3. 多模态识图、生图改图与表情包斗图
- **图片理解**：直接解析 QQ 发送的图片（自动提取 GIF 首帧），保留最近 3 分钟图片上下文，支持围绕刚发过的图继续追问或改图。
- **AI 生图与改图**：聊天中自然触发或通过 `/draw`、`/edit` 指令生图/修图，并发限流可控。
- **本地 + 远端表情包库**：
  - 本地库支持拖拽/粘贴批量上传、QQ 内 `/save` 偷图收藏、视觉模型自动打标；
  - 可选接入 **MemeCub** 与 **ChineseBQB** 远端表情包源，在线预览并一键导入本地库；
  - 内置 12 情绪桶零成本兜底匹配，聊到兴头上也能自然配图。

### 4. 多源额度重置监控
- **6 类抓取器**：`antigravity_resets`、`resetbeacon`、`aihot`、`v2ex`、`rss`/`atom`、`json_api`，支持 `ETag` / `Last-Modified`（304 跳过）与单源独立轮询周期。
- **权威优先去重**：同产品官方/权威源推送后自动抑制社区重复刷屏；支持静默时段排队与推送失败指数退避重试。
- **热控与探活**：控制台支持随时启停单个数据源或点击立即探测，无需重启服务。

### 5. 区级精准天气提醒
- 基于 **Nominatim** 行政区划解析 + **Open-Meteo** 预报，支持精确到国内区/县级（如 `烟台莱山区`、`杭州余杭区`）。
- 支持 `/weather` 一句话开启/调整：**每天定时播报**或**仅雨雪预警推送**，结合当前模型与人设生成不重复的自然语言天气感想并记入会话上下文。

### 6. 内嵌 Svelte 5 Web 管理控制台
- 暗色 OLED 风格五大面板：**模型与供应商**（含额度查询与用量统计）、**聊天设置与在线演练场**、**对话记录与记忆抽屉**、**表情包库**、**监控概览与天气订阅**。
- 静态资源编译后直接嵌入二进制（gzip 仅约 62 KB），不依赖任何外部 CDN。
- 原生支持 `rustls` HTTPS 监听，提供 HMAC-SHA256 会话 Cookie / Bearer 鉴权与登录防爆破限流。

---

## 系统架构

```mermaid
flowchart LR
    User["QQ 用户 / 群聊"] <-->|"WebSocket / Webhook (Ed25519)"| Bot["QQ 接入与指令路由"]
    Admin["管理员浏览器"] <-->|"HTTP / 原生 HTTPS (TLS)"| Web["Axum Web API + 内嵌 Svelte 5 UI"]

    subgraph Core["TinyRobots 单一静态二进制 (Rust / Tokio)"]
        Bot --> Chat["AI 引擎 · 长期记忆 · 生图 · 斗图"]
        Web --> Chat
        Web --> Mon["多源重置监控 · 区级天气调度"]
        Bot --> Mon
        Chat --> DB[("SQLite WAL + FTS5 + 本地表情包")]
        Mon --> DB
    end

    Chat <-->|"OpenAI / Responses / Anthropic / Gemini"| LLM["上游大模型与绘图 API"]
    Chat <-->|"MemeCub / ChineseBQB"| Meme["远端表情包源"]
    Mon <-->|"Nominatim / Open-Meteo"| Weather["天气与地理编码"]
    Mon <-->|"ETag / 304 轮询"| Sources["ResetBeacon / Antigravity / RSS / 社区源"]
```

---

## 快速部署

### 准备配置文件

```bash
git clone https://github.com/Thaintus/TinyRobots.git
cd TinyRobots

cp .env.example .env
cp config.example.yaml config.yaml
```

编辑 `.env`，至少填写以下三项（QQ 机器人凭证可在 [QQ 开放平台](https://q.qq.com/) 创建获取）：

```env
QQ_APP_ID=你的机器人AppID
QQ_CLIENT_SECRET=你的机器人ClientSecret
ADMIN_PASSWORD=设置一个高强度控制台密码
```

> 安全设计：若 `ADMIN_PASSWORD` 留空，Web 管理接口会自动返回 `503` 安全锁定；若未填写 QQ 凭证，服务会自动降级为 `dry_run` 模式便于本地联调。

---

### 方式一：Docker Compose（推荐）

```bash
# 构建镜像并后台启动
docker compose up -d --build

# 查看启动日志（看到 QQ Bot WebSocket READY 即上线成功）
docker compose logs -f tinyrobots

# 查看镜像体积与实时内存
docker images tinyrobots-rs:latest
docker stats --no-stream tinyrobots
```

默认访问地址为 `http://127.0.0.1:8080`。

<details>
<summary><b>展开查看：开启原生 HTTPS TLS 配置</b></summary>

1. 将证书目录挂载进容器（可在 `docker-compose.yml` 中取消注释，或新建本地 `docker-compose.override.yml`）：

```yaml
services:
  tinyrobots:
    volumes:
      - ./certs:/app/certs:ro
```

2. 在 `.env` 中配置证书路径（容器内路径），若修改监听端口请同步调整 `config.yaml` 的 `web.port` 与 `.env` 的 `WEB_PORT`：

```env
WEB_PORT=2087
WEB_SSL_CERTFILE=/app/certs/fullchain.pem
WEB_SSL_KEYFILE=/app/certs/privkey.pem
```

3. 重启生效：`docker compose up -d`（程序会自动启用原生 `rustls` HTTPS 监听）。

> 若宿主机证书私钥权限为 `0600 root:root`（如 Certbot / acme.sh 默认权限），可在本地 `docker-compose.override.yml` 中指定 `user: "0:0"`，避免破坏宿主证书自动续期权限。

</details>

<details>
<summary><b>展开查看：低配 VPS（如 1C / 1G）极速部署方案</b></summary>

Release 默认开启了 `lto = "thin"`、`codegen-units = 1` 与 `opt-level = "s"` 以获得最小体积与最低常驻内存；若在 1 GB 内存以下的 VPS 上直接跑多阶段 Docker 构建较慢，推荐直接用本机多核环境交叉编译静态 `x86_64-unknown-linux-musl` 二进制并上传封装：

```powershell
# Windows（前置：WSL2 Ubuntu 安装 rustup + x86_64-unknown-linux-musl 与 musl-tools）
.\scripts\deploy.ps1 -RemoteHost your-vps -RemoteDir /opt/TinyRobots
```

脚本会自动在本机构建 Svelte 5 前端与静态 musl 二进制，压缩上传至服务器后通过 [`Dockerfile.prebuilt`](Dockerfile.prebuilt) 秒级封装 `alpine:3.21` 镜像并平滑重启容器，完全不在小配 VPS 上跑重编译。

</details>

---

### 方式二：本地源码构建与运行

前置环境：**Rust 1.85+**、**Node.js 22+**、**pnpm**。

#### Linux / macOS

```bash
# 1. 构建 Svelte 5 前端产物（编译 Rust 时会自动内嵌）
(cd frontend && pnpm install --frozen-lockfile && pnpm run build)

# 2. 编译 Release 二进制
cargo build --release

# 3. 启动服务（监控循环 + QQ 机器人 + Web 控制台）
./target/release/tinyrobots run -c config.yaml
```

#### Windows（PowerShell）

```powershell
# 1. 构建前端
Set-Location frontend
pnpm install --frozen-lockfile
pnpm run build
Set-Location ..

# 2. 编译 Release 二进制
cargo build --release

# 3. 启动服务
.\target\release\tinyrobots.exe run -c config.yaml
```

#### CLI 子命令一览

| 命令 | 说明 |
| :--- | :--- |
| `tinyrobots run [-c config.yaml] [--dry-run] [--mode websocket\|webhook\|push_only] [--no-web]` | 启动完整后台服务（监控调度 + QQ 网关 + Web 控制台） |
| `tinyrobots check [--preview] [--dry-run] [--source <name>]` | 执行单次全源或指定源拉取（`--preview` 为只读预览不入库） |
| `tinyrobots seed [--source <name>]` | 仅将当前历史条目作为基线写入 SQLite，不发送推送 |
| `tinyrobots latest [--product all\|codex\|antigravity] [--limit 8] [--urls]` | 查看数据库中最近的额度重置记录 |
| `tinyrobots status` | 查看配置摘要、SQLite/FTS5 状态、推送目标与各源健康度 |
| `tinyrobots test-push [--target-type c2c\|group\|channel] [--target-id <id>] [-m <text>] [--dry-run]` | 向指定或全部已订阅目标发送测试消息 |
| `tinyrobots eval [--suite all\|qa\|memory\|human\|new] [--provider <name>] [--model <id>] [--offline] [--json]` | 在完全隔离的临时库中运行标准评测（问答、记忆、活人感、网页/联网/惦记），不污染真实数据 |

---

### 从旧 Python 版无缝迁移

如果你此前运行的是 [`legacy-python`](https://github.com/Thaintus/TinyRobots/tree/legacy-python) 分支：

1. 备份现有 `data/tinyrobots.db`、`config.yaml` 与 `.env`；
2. 切换至 `main` 分支后，直接复用原有 `.env`、`config.yaml` 与整个 `data/` 目录（含 `tinyrobots.db` 及 `data/memes/`）；
3. 启动新版容器或二进制，原有供应商、500+ 聊天记录、三层记忆、好感度、表情包库、天气订阅与监控源开关状态均可直接读取，无需任何手工迁移脚本。

---

## QQ 指令速查

直接发送文字或图片即可日常聊天与识图；同时内置以下指令（支持中英文常用别名）：

| 指令 | 常用别名 | 功能说明 |
| :--- | :--- | :--- |
| `/subscribe [口令]` | `/sub`、`订阅` | 订阅当前私聊/群聊/频道的额度重置推送 |
| `/unsubscribe` | `/unsub`、`退订`、`取消订阅` | 取消当前会话的重置推送订阅 |
| `/latest [codex\|antigravity]` | `最新`、`最近` | 查看最近记录到的额度重置动态 |
| `/status` | `状态` | 查看全部监控源在线健康度与延迟 |
| `/check [口令]` | `检查`、`刷新` | 立即触发一次手动拉取 |
| `/models` | `模型列表` | 列出已配置的 AI 模型供应商与快捷模型 |
| `/model [名称或模型ID]` | `切换模型` | 查看当前生效模型，或快速切换供应商/模型 |
| `/save [标签]` | `/steal`、`存图`、`存表情`、`偷图` | 收藏当前消息中的图片（或 3 分钟内发过的图）到斗图库 |
| `/draw <描述>` | `/img`、`画图`、`生图` | 调用图像模型生成图片 |
| `/edit <修改说明>` | `改图`、`修图` | 基于当前附带图片或 3 分钟内发过的图片进行二次编辑 |
| `/weather <地址> [每天\|仅雨雪] [HH:MM]` | `/天气`、`天气提醒` | 查询区级实时天气，并开启/修改/关闭定时天气提醒 |
| `/checkin [on\|off\|状态]` | `/惦记`、`主动关心`、`惦记开关` | 开启/关闭基于待跟进日记的克制主动惦记（白天静默外触发、冷却 ≥ 36h） |
| `/nick <昵称\|清除>` | `/昵称`、`改昵称` | 在群聊中设置自己的专属称呼，辅助群聊认人与分人记忆 |
| `/clear` | `/new`、`清空对话`、`新对话` | 清空当前上下文记忆，开启新对话（保留已沉淀的长期记忆） |
| `/id` | `openid` | 查看当前会话的 QQ OpenID |
| `/help` | `/start`、`帮助`、`菜单` | 显示指令帮助清单 |

---

## 环境变量与配置

所有配置项详见 [`config.example.yaml`](config.example.yaml)（支持 `${VAR:-default}` 语法并自动加载同目录 `.env`）：

| 环境变量 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `QQ_APP_ID` | 是 | — | QQ 官方机器人 AppID |
| `QQ_CLIENT_SECRET` | 是 | — | QQ 官方机器人 ClientSecret |
| `ADMIN_PASSWORD` | 是 | — | Web 管理控制台登录密码（留空则管理 API 锁定返回 `503`） |
| `QQ_SUBSCRIBE_TOKEN` | 否 | 空 | `/subscribe` 与 `/check` 口令；公网可见机器人强烈建议配置 |
| `QQ_SANDBOX` | 否 | `false` | 是否连接 QQ 沙箱环境 API |
| `QQ_C2C_OPENIDS` / `QQ_GROUP_OPENIDS` / `QQ_CHANNEL_IDS` | 否 | 空 | 静态推送目标（逗号分隔，可与 `/subscribe` 动态订阅叠加） |
| `HTTP_PROXY` / `HTTPS_PROXY` | 否 | 空 | 上游抓取或海外模型访问代理（支持 HTTP / HTTPS / SOCKS5） |
| `WEB_PORT` | 否 | `8080` | Docker 端口映射变量（需与 `config.yaml` 中 `web.port` 一致） |
| `WEB_SSL_CERTFILE` / `WEB_SSL_KEYFILE` | 否 | 空 | 原生 HTTPS TLS 证书与私钥路径（容器内路径） |
| `WEB_SESSION_SECRET` | 否 | 自动生成 | Web Session HMAC 签名密钥（留空会自动生成并持久化至 SQLite） |
| `TOKIO_WORKER_THREADS` | 否 | `2` | Tokio 工作线程数（默认 2 线程以压低常驻内存，高并发可按需调大） |

---

## 项目结构

```text
TinyRobots/
├── Cargo.toml                # Rust 依赖与 release 极致体积优化（lto=thin + codegen-units=1 + opt-level=s + strip）
├── Dockerfile                # 三阶段静态构建（node:22-alpine -> rust:alpine -> alpine:3.21）
├── Dockerfile.prebuilt       # 预编译静态二进制极速封装镜像（配合 scripts/deploy.ps1）
├── scripts/deploy.ps1        # 本机 WSL2 交叉编译 + 一键秒级部署脚本
├── docker-compose.yml        # 容器编排配置（默认 128M 内存限额）
├── config.example.yaml       # 完整运行配置模板
├── .env.example              # 环境变量模板
├── src/
│   ├── main.rs / cli.rs      # Tokio 低内存运行时入口与 6 项 CLI 子命令
│   ├── config.rs / models.rs # .env + YAML 配置解析与核心领域模型
│   ├── net.rs / media.rs     # 限长 HTTP 读取、SSRF 逐跳防护与 GIF 首帧提取
│   ├── service.rs / matcher.rs # 调度核心、跨源去重规则引擎与推送队列
│   ├── weather.rs            # Nominatim 区级定位 + Open-Meteo 预报
│   ├── meme_sources.rs       # MemeCub / ChineseBQB 远端图库接入
│   ├── fetchers/             # 6 类监控数据源抓取器
│   ├── qq/                   # QQ 官方 API v2（WebSocket / Webhook + Ed25519 / 指令与防抖）
│   ├── llm/                  # 多协议调用、思考参数适配、额度查询、生图改图、三层长期记忆
│   ├── store/                # SQLite WAL + FTS5 持久化层（15 张表，零外部库依赖）
│   └── web/                  # Axum 管理后台（56 路由 + HMAC 鉴权 + 原生 TLS + 静态嵌入）
├── frontend/                 # Svelte 5 Runes + TypeScript + Tailwind CSS v4 控制台源码
└── tests/                    # 覆盖底座、集成、LLM 引擎、Web API 与限长读取的自动化测试
```

---

## 安全与稳定性设计

- **鉴权与会话安全**：控制台默认在未设置 `ADMIN_PASSWORD` 时锁定拒绝访问；支持 `HttpOnly` + `SameSite=Lax` 的 HMAC-SHA256 签名 Cookie 与 Bearer Token，全路径使用常量时间比对，内置登录防爆破限流器（8 次 / 300 秒）。
- **Webhook 验签**：完整实现 QQ 官方 `op=13` 回调验证与 Ed25519 请求体签名校验。
- **SSRF 防护**：图片下载与远端表情包代理均关闭自动重定向并逐跳校验目标解析 IP（拦截回环、内网、链路本地与保留地址）。
- **内存与响应上限保护**：全部上游 HTTP 响应采用流式限长读取（普通 JSON/文本上限 8 MiB，生图响应上限 40 MiB）；QQ WebSocket 帧上限 4 MiB；SQLite 启用 WAL、低缓存占用与自动 checkpoint 策略，所有内存缓存与防抖表均设有界容量。

---

## 开发与测试

```bash
# 前端类型检查与生产构建（严格 Svelte 5 Runes 语法）
(cd frontend && pnpm install --frozen-lockfile && pnpm run check && pnpm run build)

# Rust 严格 Lint 检查与全量集成测试
cargo clippy --all-targets -- -D warnings
cargo test
```

---

## License

本项目基于 [MIT License](LICENSE) 开源。
