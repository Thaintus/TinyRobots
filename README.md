# TinyRobots

轻量级 **QQ 官方机器人（API v2）** 全能伴侣与监控服务：在一个单进程、约 `50 MiB` 内存占用的 Python 服务里，集成**高“活人感”多模态 AI 熟人聊天**、**三层长期记忆与动态好感度**、**表情包斗图**、**AI 生图与改图**、**区级天气提醒**、**OpenAI Codex / Google Antigravity 额度重置监控**，以及开箱即用的 **Web 管理控制台**。

---

## 核心特性

### 1. 高“活人感”多模态 AI 熟人聊天
- **多协议多供应商热切换**：原生支持 **OpenAI 兼容（`/chat/completions`）**、**Anthropic（`/messages`）** 与 **Google Gemini** 三大协议，支持多供应商配置、快捷模型切换与单模型独立 Thinking 思考强度控制。
- **自然聊天节奏**：
  - **消息防抖合并**：连续发多条短消息自动合并后一次回复（`/` 指令即时响应）。
  - **拆分多气泡回复** + **QQ 原生表情 `<faceType>` 解码** + **图片/表情包语义理解**（自动处理大图与 GIF 首帧提取）。
  - **每日生活状态 + 7 时段作息节律**：零额外 Token 注入当日一致的生活状态与时间感。
  - **防刷限额**：支持单人每日轮数上限与全局每日 Token 熔断保护。
- **三层长期记忆与差异化人格印象（按人/按群严格隔离）**：
  - **L1 核心画像**（自动增删改）+ **L2 带日期近况与跟进事项**（自动归档不丢失）+ **L3 SQLite FTS5 全文按需回溯**。
  - **第一人称滚动前情压缩（`rolling_summary`）**：超出上下文窗口自动压缩历史，避免失忆与机器人总结腔。
  - **跨会话私人印象（`persona_note`）+ 3 档熟络度 + 5 档阻尼好感度曲线（`-50 ~ 100`，默认 `20` 慢热有点拽）**：对不同好友态度自然分化，随友好交流逐步软化，且 `/clear` 清上下文时不丢失好感与印象。
- **表情包斗图**：
  - 支持本地图库（Web 上传或 QQ `/save` 收藏并自动 AI 打标）、**ChineseBQB** 分类图库与 **MemeCub** 在线搜图（可选自动入库）。
  - 内置冷却节流、阶梯鼓励提示与本地情绪词零成本兜底。
- **AI 生图与多轮改图**：
  - 支持显式指令 `/draw`、`/edit`、`画图`、`改图` 以及自然聊天中自动触发画图/改图（OpenAI `/v1/images/generations` & `/v1/images/edits`）。
  - 生成或发送的图片自动缓存 3 分钟，支持连续多轮自然改图或 `/save` 收藏。

### 2. 区级天气提醒
- **精准定位到区/县**：中文地名优先走免费免 Key 的 **OpenStreetMap Nominatim**（自动匹配行政区划边界），搭配 **Open-Meteo** 兜底地理编码与 2 日公里级网格预报。
- **简洁预报卡片 + 机器人感想**：上半部分固定展示地点、实况温感湿度与今明预报（精准无幻觉），末尾附上结合当前好友印象生成的 1～2 句口语化感想与穿衣/带伞提醒，并同步记入「对话记录」方便后续接茬聊天。
- **灵活模式**：支持**仅雨雪提醒**（默认，省主动推送额度）与**每天提醒**，可自定义提醒时间、随时暂停/恢复，亦可在控制台管理与测推。

### 3. Codex & Antigravity 全局额度重置监控
- **多源覆盖**：
  - 权威专源：`antigravity_resets`、`resetbeacon_codex`（支持状态流转提醒与 `fulfilledBy` 去重）、`codexreset_in`（备用）。
  - 社区与官方 RSS 源：`aihot`（Codex / Antigravity）、`v2ex_latest`、`nodeseek_rss`、`openai_status`、`openai_codex_releases`，并支持在 `config.yaml` 自由扩展任意 RSS / Atom / JSON API。
- **智能去重与防刷屏**：双语置信度过滤 + 首次启动基线录入（`seed_on_first_run`）+ 权威源优先 + 跨源去重 + 社区冷却窗口 + 静默时段延迟 + SQLite 指数退避重试队列。

### 4. QQ 官方机器人 API v2 & Web 管理控制台
- **双模式接入**：默认 **WebSocket 长连接模式**（免公网 IP/域名/HTTPS），同时支持 **Webhook 模式**（完整实现 `op=13` 校验与 `Ed25519` 验签）。
- **零外部 CDN 依赖的 Web 控制台**：密码登录 + 会话 Cookie + 登录限流，内置五大面板：
  1. **模型与供应商**：协议配置、模型拉取、连接测试、Thinking 强度、余额查询与 Token 统计。
  2. **聊天设置**：人设提示词、真人模式/气泡拆分、防抖、每日状态、记忆归纳模型、生图配置与今日用量。
  3. **对话记录**：按会话查看历史、管理 L1/L2 记忆、查看/编辑私人印象与好感度、手动触发记忆归纳与前情压缩。
  4. **表情包库**：本地图库管理、ChineseBQB 浏览入库与 MemeCub 在线检索配置。
  5. **监控概览**：重置源启停与单源实时测试、最新公告、天气提醒订阅管理与测推。

---

## 快速开始

### 1. 安装依赖（Python 3.11+）

推荐使用 `uv`：

```bash
git clone git@github.com:Thaintus/TinyRobots.git
cd TinyRobots
uv venv
uv pip install -e ".[dev]"
```

或使用标准 `venv` + `pip`：

```bash
git clone git@github.com:Thaintus/TinyRobots.git
cd TinyRobots
python -m venv .venv
# Windows PowerShell: .\.venv\Scripts\Activate.ps1
# Linux / macOS:     source .venv/bin/activate
pip install -e ".[dev]"
```

> 如需 SOCKS5 代理，额外安装：`pip install -e ".[socks]"`

### 2. 配置环境变量

完整 QQ 机器人申请与配置指南见 **[docs/qq-bot-setup.md](docs/qq-bot-setup.md)**。

```bash
cp .env.example .env
# 编辑 .env，填入 QQ_APP_ID、QQ_CLIENT_SECRET、ADMIN_PASSWORD（以及可选的 QQ_SUBSCRIBE_TOKEN / HTTPS_PROXY）
```

### 3. 启动服务

- **本机直接运行**：
  ```bash
  tinyrobots run
  ```
- **Windows 本机脚本**：
  ```powershell
  .\deploy\run-windows.ps1
  ```
- **Docker Compose（推荐服务器常驻）**：
  ```bash
  docker compose up -d --build
  ```
  > 生产服务器如需自定义端口、TLS 证书路径或内存限制，可在同目录新建未入库的 `docker-compose.override.yml`。
- **Linux systemd**：参考 [deploy/tinyrobots.service](deploy/tinyrobots.service)。

启动后访问 `http://127.0.0.1:8080/`（或你配置的 `WEB_BIND` / HTTPS 地址），输入 `ADMIN_PASSWORD` 即可配置大模型供应商与聊天参数。

---

## 常用 QQ 指令

| 指令 | 说明 |
| --- | --- |
| 直接发消息 / 发图（群里 `@机器人`） | 多模态 AI 熟人聊天、自动识别图片与表情包、自然触发斗图/生图 |
| `/weather <地区> [每天\|仅雨雪] [HH:MM]` | 开启或修改区级天气提醒（也支持 `/weather+地区`、`/天气`；如 `/weather 烟台莱山区 每天 07:00`） |
| `/weather` / `/weather 每天` / `/weather 仅雨雪` / `/weather 08:00` / `/weather 关闭` | 实时查天气或快捷调整提醒模式、时间与开关 |
| `/draw <描述>` · `/edit <要求>` | AI 文生图或基于附带图 / 3 分钟内最近图片进行多轮改图 |
| `/save [标签]` | 收藏附带或 3 分钟内刚发/刚画的图片进表情包库（留空标签时自动视觉打标） |
| `/clear` | 清空当前上下文对话与前情压缩（保留长期画像、私人印象与好感度） |
| `/models` · `/model <名称>` | 查看或切换当前对话模型 |
| `/subscribe [口令]` · `/unsubscribe` | 订阅或退订 Codex / Antigravity 额度重置推送 |
| `/latest` · `/status` · `/check` · `/id` · `/help` | 查看最新重置消息、监控状态、手动检查、查询 OpenID 与指令帮助 |

---

## 常用 CLI 命令

| 命令 | 说明 |
| --- | --- |
| `tinyrobots run` | 启动常驻服务（监控轮询 + QQ 网关 + Web 控制台；支持 `--dry-run`、`--mode websocket\|webhook\|push_only`） |
| `tinyrobots check --preview` | 实时只读抓取重置源并预览命中结果，不写库、不推送 |
| `tinyrobots check --dry-run` | 执行一轮完整检查与入库，模拟推送并打印格式化消息 |
| `tinyrobots check --source antigravity_resets` | 仅检查指定数据源 |
| `tinyrobots seed` | 仅录入历史基线，不发送通知 |
| `tinyrobots latest [--product codex\|antigravity] [--limit 8] [--urls]` | 查看最近记录的重置公告 |
| `tinyrobots status` | 查看配置、推送目标、队列与各源健康状态 |
| `tinyrobots test-push [--target-type c2c --target-id <openid>]` | 发送测试通知验证 QQ 推送链路 |

---

## 项目结构

```text
TinyRobots/
├── src/tinyrobots/
│   ├── cli.py              # CLI 入口
│   ├── config.py           # YAML + 环境变量配置加载
│   ├── store.py            # SQLite 持久化（监控、聊天、记忆、表情包、天气订阅）
│   ├── service.py          # 多源轮询、去重推送与天气定时调度
│   ├── llm.py              # 多协议 LLM / 生图改图 / 长期记忆 / 好感度与斗图引擎
│   ├── meme_sources.py     # ChineseBQB 与 MemeCub 在线表情包客户端
│   ├── weather.py          # Nominatim 区级定位 + Open-Meteo 天气预报
│   ├── matcher.py          # 双语额度重置匹配与置信度分级
│   ├── fetchers/           # 各类重置专源 / RSS / JSON API / AIHOT 抓取器
│   ├── qq/                 # QQ 官方机器人 API v2 客户端、WebSocket/Webhook 与指令路由
│   └── web/                # FastAPI Web 控制台接口、登录鉴权与单文件前端 UI
├── tests/                  # pytest 自动化测试套件
├── deploy/                 # Windows 启动脚本与 Linux systemd 服务模板
├── docs/                   # QQ 官方机器人申请与避坑指南
├── config.yaml             # 默认运行配置
├── config.example.yaml     # 完整注释配置示例
├── docker-compose.yml      # Docker Compose 部署编排
└── Dockerfile
```

---

## 运行测试

```bash
pytest -q
```

## License

MIT License — 详见 [LICENSE](LICENSE)。
