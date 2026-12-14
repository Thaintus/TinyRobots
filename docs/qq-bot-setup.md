# QQ 官方机器人申请与配置指南

本服务使用 **QQ 开放平台官方机器人 API v2**，默认采用 **WebSocket 长连接模式**（无需公网 IP、域名或 HTTPS 证书），也完整支持 **Webhook 回调模式**（含 `op=13` 校验与 `Ed25519` 验签）。

---

## 1. 创建 QQ 官方机器人

1. 访问 [QQ 开放平台](https://q.qq.com/) 并使用 QQ 扫码登录（个人开发者完成实名认证即可创建测试/自用机器人）。
2. 进入控制台，点击 **创建机器人**，填写名称、头像和简介。
3. 进入机器人管理页 -> **开发管理**：
   - 记录 **`AppID`**
   - 生成并保存 **`AppSecret`（即 `ClientSecret`）**（页面只展示一次，请妥善保存）
4. 配置 **IP 白名单**：
   - 在 **开发设置 -> IP 白名单** 中填入**运行本服务的机器公网出口 IP**（本机查询出口 IP 可用 `curl https://ifconfig.me`）。
   - 如果配置了 `HTTPS_PROXY` 访问海外源，**无需担心**：本服务向 `api.bot.qq.com` 发起的请求默认直连（`trust_env=False`），不会走代理，避免触发 IP 白名单拦截。
5. 配置 **沙箱测试（个人自用最快路径）**：
   - 在 **沙箱配置** 中添加你自己的 QQ 号作为单聊测试成员（或在消息列表里添加你的测试群/测试频道）。
   - 未正式发布上线前，即可在 QQ 客户端搜索/扫码添加该机器人进行私聊收发消息。

---

## 2. 选择接入模式

### 方案 A：WebSocket 模式（推荐，免公网服务器）

1. 在开放平台 **开发设置 / 事件订阅** 中选择 **WebSocket** 模式。
2. 勾选事件订阅：**群和单聊消息（`GROUP_AND_C2C_EVENT`）**，至少包含：
   - `C2C_MESSAGE_CREATE`（单聊消息）
   - 如需拉群：`GROUP_AT_MESSAGE_CREATE`（群聊 @ 机器人）
   - 如需频道：`AT_MESSAGE_CREATE`（并在 `.env` 填入 `QQ_CHANNEL_IDS`）
3. 复制 `.env.example` 为 `.env`，填入凭证：

```dotenv
QQ_APP_ID=你的AppID
QQ_CLIENT_SECRET=你的ClientSecret
QQ_SUBSCRIBE_TOKEN=自定义一个订阅口令
```

4. 启动服务：

```powershell
tinyrobots run
```

5. 在 QQ 中打开与机器人的私聊窗口，发送：

```text
/subscribe 你的订阅口令
```

机器人会回复 `订阅成功！` 并附带你的 `user_openid`，此后有新重置公告就会自动推送给你。
如希望把 ID 固化到配置中，可发 `/id` 获取 `user_openid`，写入 `.env` 的 `QQ_C2C_OPENIDS`。

---

### 方案 B：Webhook 模式（适合已有公网 HTTPS 服务器的场景）

1. 将 `config.yaml` 中 `qq.mode` 改为 `"webhook"`。
2. 配置 Nginx / Caddy 等反向代理，将公网 HTTPS 路径（例如 `https://bot.yourdomain.com/qq/webhook`）转发到本机 `http://127.0.0.1:8080/qq/webhook`。
3. 先启动服务：`tinyrobots run`（确认 `curl http://127.0.0.1:8080/health` 返回 `{"status":"ok",...}`）。
4. 在 QQ 开放平台后台 **回调地址配置** 填入 `https://bot.yourdomain.com/qq/webhook` 并保存。
   - 本服务会自动处理 `op=13` 握手验证（使用 `ClientSecret` 派生 Ed25519 私钥签名 `event_ts + plain_token`）。
   - 后续所有事件推送均会校验 `X-Signature-Ed25519` 与 `X-Signature-Timestamp` 请求头，未通过直接返回 `401`。

---

## 3. 验证推送

```powershell
# 查看当前识别到的推送目标（静态 + 动态订阅）
tinyrobots status

# 发送一条测试消息到已配置/已订阅的目标
tinyrobots test-push

# 或手动指定单个目标测试
tinyrobots test-push --target-type c2c --target-id 你的user_openid
```

---

## 4. QQ 官方机器人主动推送重要限制与避坑

1. **客户端总开关**：在 QQ 客户端的机器人资料页中，必须保持 **“允许接收主动消息”** 为开启状态，关闭后所有后台主动推送都会失败。
2. **发送频率限制**：
   - 官方对单用户（C2C）/ 单群的主动消息上限通常为 **1000 条/天、20 条/分钟**；本服务默认内置单目标 **15 条/分钟** 的滑动窗口限流。
   - 互动召回消息（`is_wakeup=true`）受 30 天内 4 个周期配额限制，默认关闭（`qq.use_wakeup_on_active_c2c: false`）。
3. **纯文本外链（URL）限制**：
   - QQ 官方单聊/群聊纯文本消息（`msg_type=0`）对未报备的外部 `http(s)://` 链接有严格风控，可能导致报错或被拦截。
   - 因此 `config.yaml` 默认设置 `qq.url_mode: "omit"`（消息中不附带裸链接，改为保留**来源名称、作者与 X 推文 ID**）。
   - 如果你在 QQ 频道使用或确认当前环境允许发链接，可改为 `qq.url_mode: "raw"`（配合 `fallback_without_url: true`，若被拒会自动改用无链接文本重发一次）。
4. **常见错误码排查**：
   - `code=100007` / `100016`（获取 Token 失败）：`QQ_APP_ID` 或 `QQ_CLIENT_SECRET` 填写错误，或机器人状态异常。
   - HTTP `400` / `403` 或 IP 相关报错：出口公网 IP 未加入 QQ 开放平台 IP 白名单（家庭宽带重启光猫后公网 IP 可能变化）。
   - `40034102`（无主动消息权限）：确认机器人已完成对应单聊/群聊沙箱或审核配置，且目标用户已开启主动消息接收。
   - `40034025`（`event_id` 无效）：仅出现在被动回复场景（上下文过期或超过 60 分钟有效期）。
   - `22009`（频控超限）：调低 `qq.max_messages_per_minute`；失败消息会自动进入 SQLite 重试队列按指数退避重发。
5. **群聊门槛说明**：普通个人开发者拉群与群主动推送可能受平台阶段性资质/审核策略限制，**个人自用最推荐 C2C 单聊私聊推送**。
