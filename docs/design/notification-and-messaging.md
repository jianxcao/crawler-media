# 通知与消息中枢设计方案（Notification & Messaging Hub）

> 状态：已实施
> 相关文档：[ADR-0008 SQLite 唯一事实来源](../adr/0008-sqlite-system-of-record.md)、[ADR-0012 Library 删除](../adr/0012-library-removal.md)、[ADR-0013 受控插件运行时与无密钥决策](../adr/0013-wasm-plugin-runtime.md)、[API 合同](../api-contracts/self.md)、[app.db 字典](../database/app.md)

## 1. 背景与设计目标

### 1.1 设计定位
- **宿主承载通知与消息中枢**：Telegram `bot_token`、企业微信 `corpsecret` / `bot_secret`、个人微信 `bot_token` 与 `notify_token` 均属敏感凭据，且双向交互涉及 WebSocket 长连接、长轮询与 `access_token` 单飞刷新。因此通知与消息渠道作为宿主内置模块（对标 `Site` / `Downloader`）由宿主统一保管凭据、维护连接与调度投递。
- **插件直接调用宿主通知能力**：WASM 插件无需保管任何渠道密钥，通过既有 WIT 1.0.0 合同的 `notify:send` 权限（`Command::NotifySend` 与 `notify.emit-event`）经宿主路由发送通知。
- **取代简陋的单通道发送**：用有界异步投递、结构化事件分类、海报/默认大图封面与前端管理页，取代现有的单 KV `notify_url` / `notify_token` 与无界 `std::thread::spawn` 纯文本发送。

### 1.2 核心设计原则
1. **宿主一等公民（对标 `Site` / `Downloader`）**：通知与消息渠道存放在 `app.db`，凭据仅由宿主持有，对外 API 严格脱敏不回显明文。
2. **面向扩展的统一渠道抽象**：通过宿主 `ChannelDriver` trait 与 `ChannelRegistry` 注册表管理所有渠道类型。第一期内置 5 种驱动（覆盖 `Notify`、`Telegram`、企业微信自建应用、企业微信智能机器人长连接、个人微信 iLink 扫码），后续新增飞书、钉钉、Discord、Bark、通用 Webhook 只需实现驱动并注册，无需改动分发器、路由器或前端通用表单框架。
3. **业务与渠道解耦、按类别控制**：业务侧发布强类型 `NotificationEvent`，归入 7 个明确类别（含兜底分类 `other`）；每个渠道实例独立勾选订阅的类别。
4. **插件无缝接入**：WASM 插件通过既有 WIT 1.0.0 合同（`Command::NotifySend` 与 `notify.emit-event`）经宿主路由发通知，不接触任何渠道密钥。
5. **双向交互 + 多用户预留**：第一期支持面向管理员的确定性交互（搜片建订阅、搜种子下载、查进度/任务、触发签到）；数据库与路由层直接按 `UserId` 建模并预留 `notification_channel_bindings` 与配对码流程，后续开放普通成员自主绑定零返工。
6. **零向后兼容与锁纪律**：按仓库硬性规则，直接以统一渠道模型替换旧单 KV `notify_url` / `notify_token` 与 `/notify/config`（保留调用 `jianxcao/notify` 服务的完整能力）；任何网络 IO 与渠道等待严禁持有 SQLite writer/reader 锁或 `LibraryWorkLease`。

---

## 2. 通知范围与事件分类体系

### 2.1 七大通知类别（`NotificationCategory`）
每个渠道实例保存启用的分类集合（默认管理员告警与核心结果开启，可逐项关闭；无法归类的事件统一归入 `other`）：

| 分类标识 | 中文名 | 覆盖的典型事件（`event_kind`） | 默认开启 | 说明 |
|---|---|---|---|---|
| `subscribe` | 订阅 | `subscribe.created`、`subscribe.completed`、`subscribe.wash_cut_completed`、`subscribe.next_season_created`、`subscribe.probe_exhausted` | 是 | 订阅生命周期、收齐/洗版完成、自动续订下一季、洗版文件质量探测耗尽 |
| `download` | 下载 | `download.started`、`download.failed`、`download.unknown_entered`、`download.unknown_reconciled`、`downloader.error`、`downloader.deleted` | 是 | 命中 `Torrent` 开始下载（含站点/大小/清晰度）、提交失败或进入/完成 Unknown 对账异常、下载器故障/删除 |
| `transfer` | 转移与入库 | `transfer.completed`、`transfer.failed`、`transfer.hardlink_fallback`、`transfer.unidentified` | 是 | Transfer 入库完成（同轮多集汇总 + 海报）、转移失败/文件丢失、硬链接回退复制、产生待认领 `Unidentified` 文件 |
| `library` | 媒体库与删除 | `library.items_added`、`library.deleted`、`library.files_deleted` | 否 | 扫描发现新入库媒体、Library 删除完成（ADR-0012）、媒体文件被删除清理 |
| `site` | 站点与维护 | `site.checkin_completed`、`site.checkin_failed`、`site.auth_failed` | 是 | 站点签到完成/失败（对接 `site.checkin.after`）、站点凭据失效或触发验证挑战 |
| `plugin` | 插件 | `plugin.message`、`plugin.alert` | 是 | 已安装插件主动发送的业务通知（带 `source_plugin_id`，支持可选按插件过滤）及插件出箱死信/异常告警 |
| `other` | 其他 | `other.system` 及未显式归类的扩展事件 | 是 | 兜底分类，确保无法归入前六类的通知依然可控、可单独关闭 |

### 2.2 统一事件载荷（`NotificationMessage`）
```rust
pub struct NotificationMessage {
    pub event_id: String,                      // 全局唯一标识，用于日志与去重
    pub category: NotificationCategory,        // 7 大分类之一
    pub event_kind: String,                    // 如 "transfer.completed"
    pub severity: NotificationSeverity,        // Info | Warning | Error
    pub title: String,                         // 标题（宿主截断上限 256 chars）
    pub body: String,                          // 清晰多行纯文本/轻结构摘要（上限 4096 chars）
    pub poster: Option<PosterSource>,          // MediaId 或本地缓存路径；宿主在锁外读字节
    pub deep_link: Option<String>,             // 站内相对路径，如 "/media/<uuid>"
    pub owner_user_id: Option<UserId>,         // 事件归属用户（预留多成员路由）
    pub source_plugin_id: Option<String>,      // 插件通知来源标识
    pub dedupe_key: Option<String>,            // 业务幂等键（如 subscribe:<id>:complete）
    pub occurred_at_ms: i64,
}
```

### 2.3 聚合与防刷屏规则
- **Transfer 同轮多集汇总**：同一轮 `transfer_one` 产生多个入库文件时，合并为一条 `transfer.completed`（展示作品名、季集区间如 `S01E01-E03`、文件数、探测分辨率/HDR 与海报），绝不逐文件连发。
- **幂等去重**：`NotificationHub` 维护按 `(channel_id, dedupe_key)` 的有界滑窗去重表（容量 2048，TTL 10 分钟），叠加既有业务侧去重（如 `claim_completion_notice`），防止重试或重复触发轰炸用户。
- **凭据脱敏**：所有消息标题、正文、错误摘要与投递日志均经过统一脱敏器（复用/扩展 `hooks` 脱敏规则与 `mask_proxy_url`），剥离 Bearer token、URL passkey/key/token、bot token 与 webhook 路径密钥。

### 2.4 默认通知图片与封面解析优先级
当通知事件本身**没有关联具体 Media 海报**（例如站点签到结果、下载器告警、插件消息、测试通知或 `other` 分类通知）时，支持使用**全局默认通知图片**，让企业微信（`mpnews` 图文卡片 / 智能机器人）、Telegram（`sendPhoto`）和个人微信通知统一具备清晰封面，而不是纯文字。

- **全局配置（存 `app.db` `settings['notification.default_image']`）**，支持 4 种模式：
  1. `builtin`（**开箱默认**）：内置一张专用的 **App 横版宽幅大图**（`crates/api/assets/notification-default-banner.jpg`，尺寸 **1068×455 / 2.35:1**，深色渐变底图 + App 图标与 `crawler-media` 标识，完美契合企业微信 `mpnews` 推荐封面比例与 Telegram / 微信横图展示；编译期 `include_bytes!` 内嵌，内网零外网依赖）。
  2. `upload`：管理员上传自定义本地图片（仅接受 JPG/PNG，上限 5 MiB，保存于 `<data_dir>/notification-assets/default-image.{jpg,png}`，支持随时替换或恢复默认）。
  3. `url`：管理员填写自定义 HTTP(S) 图片地址（宿主在锁外有界下载 ≤ 10 MiB 并校验 JPG/PNG 文件头后上传平台）。
  4. `none`：关闭默认封面，无海报事件直接发送纯文本。
- **单渠道开关**：支持图片的渠道配置项包含 `use_default_image`（默认 `true`），管理员可针对单个渠道关闭默认图片（如高频告警群仅发纯文本）；不支持图片的渠道（如 `notify`）自动忽略图片。
- **封面解析优先级与格式归一化**（由 `NotificationHub` 在锁外统一执行）：
  1. 事件自带的 `PosterSource::Media(media_id)`（直接复用宿主 `state.media_posters.get(media_id)` 获取本地缓存或上游拉取字节，无需等待 `Scrape` 落盘）或 `PosterSource::LocalPath(...)`；
  2. 事件无图片且渠道 `use_default_image == true` 时，回退到全局默认通知图片；
  3. **WebP 自动转码**：豆瓣等元数据源可能返回 `image/webp`，而企业微信临时素材仅接受 `JPG/PNG`；加载器检测到非 `JPG/PNG`（如 `WebP`）时，在受控 blocking 预算中通过 workspace 既有 `image` crate 内存转码为 `JPEG`；
  4. 默认图片为 `none`、读取/转码/上传失败或超过平台图文限制（如 TG `caption > 1024` UTF-16 单元）时，自动无损退化为纯文本发送，绝不因封面失败丢消息。
- **出站 URL SSRF 边界（复用 `net-guard`）**：
  - `default_image_url`（`url` 模式）必须通过 `net-guard` 公网目标策略校验（禁止访问本实例 `self_listen`、回环/私网及链路本地 `169.254.0.0/16`，跨重定向不携带敏感头）；
  - 各渠道自定义 `api_base_url` / `ws_url` / `notify.url` 允许指向用户内网自建反代或内网 `notify` 服务，但必须拒绝指向本实例自身监听地址 `self_listen` 与 `169.254.0.0/16`。

---

## 3. 可扩展渠道架构（Channel Registry & Driver）

### 3.1 渠道抽象边界
宿主维护 `ChannelRegistry`，集中管理所有内置与未来扩展的 `ChannelDriver`：

- **声明式元数据（`ChannelKindDescriptor`）**：
  - `kind: &'static str`（如 `"notify"`、`"telegram"`、`"wecom_app"`、`"wecom_bot"`、`"weixin_ilink"`）
  - `display_name`、`description`
  - `capabilities: ChannelCapabilities { outbound: bool, inbound: bool, photo: bool, interactive_buttons: bool, binding_mode: ChannelBindingMode }`
  - `fields: Vec<ChannelFieldSpec>`（`key`, `label`, `secret`, `required`, `placeholder`, `help`, `kind: Text|Password|Select|Bool`, `options`）
  - 前端「设置 → 通知」直接消费 `GET /api/v1/notifications/channel-kinds` 渲染表单，新增渠道时前端无需写死每套表单字段。
- **驱动行为契约（`ChannelDriver` trait）**：
  - `validate_and_normalize_config(&self, raw: &Value, existing: Option<&Value>) -> Result<Value, ChannelConfigError>`（编辑时允许敏感字段留空保留旧值，新建时强制校验必填）
  - `redact_config(&self, config: &Value) -> Value`（屏蔽全部 `secret = true` 字段，返回 `has_<field>: true` 布尔标记供 UI 提示已配置）
  - `send(&self, ctx: &SendContext, account: &ChannelAccountRuntime, target: &OutboundTarget, msg: &RenderedOutbound) -> BoxFuture<DeliveryOutcome>`
  - `spawn_inbound(&self, ctx: &InboundContext, account: ChannelAccountRuntime, cancel: CancellationToken) -> Option<JoinHandle<()>>`（仅 `capabilities.inbound` 渠道实现）
  - `test_connection(...)`（复用 `send` 发送标准测试通知或执行凭据探测，不落脏状态）
- **标准投递结果（`DeliveryOutcome`）**：
  - `Delivered`：平台明确确认成功。
  - `Retryable { retry_after_ms: Option<u64>, reason: String }`：网络抖动、`429` 限流、企微 `access_token` 失效等，可按退避重试。
  - `Permanent { reason: String, auth_invalid: bool }`：`400/401/403/404` 或目标非法；当 `auth_invalid == true` 时宿主将渠道状态标为 `stale` 并停止无效重试/轮询。
  - `Unknown { reason: String }`：请求已发出但读响应超时或连接中途断开——**不盲目重发**，防止重复推送给用户。

### 3.2 第一期内置的 5 种渠道驱动

#### 1. `notify`（保留 `jianxcao/notify` 能力）
- **能力**：`outbound = true`, `inbound = false`, `photo = false`, `binding_mode = Form`。
- **配置**：`url`（如 `https://notify.example.com/system_alerts`）、`token`（`secret = true`）。
- **协议**：严格保留现有 `POST {root}/api/v1/notify/{app_id}` + `Authorization: Bearer {token}` + `{"title", "content"}` 约定，注入 `NotifyTransport` trait 便于测试替换。

#### 2. `telegram`（Telegram Bot）
- **能力**：`outbound = true`, `inbound = true`, `photo = true`, `interactive_buttons = true`, `binding_mode = FormWithPairing`。
- **配置**：`bot_token`（`secret = true`）、`chat_id`（可选默认目标，支持私聊/群/频道，或通过配对码自动绑定）、`message_thread_id`（可选话题 ID）、`api_base_url`（默认 `https://api.telegram.org`）、`proxy_mode`（`system` / `custom` / `direct`）、`custom_proxy_url`（`secret = true`，脱敏展示）。
- **出站协议**：
  - 有海报且文案 UTF-16 长度 ≤ 1024 时，宿主将海报字节以 `multipart/form-data` 调用 `sendPhoto`（不依赖外网访问内网海报 URL）；超长或 `sendPhoto` 失败自动退化为 `sendMessage`。
  - 长文本按段落边界切分（每段 ≤ 4096 UTF-16 单元），默认纯文本发送（避免 MarkdownV2 未转义符号触发 `400` 丢消息）；交互消息支持附带 `reply_markup.inline_keyboard`。
  - 解析 `429 parameters.retry_after` 冷却等待（单次上限 60s）；HTTP `401/404` 归类 `Permanent { auth_invalid: true }`。
- **入站协议**：
  - 启用 `interactive_enabled` 且处于可写主实例时，自动调用 `setMyCommands` 同步快捷指令菜单（`/subs`、`/jobs`、`/checkin`、`/help`），并启动后台 `getUpdates` 长轮询（`timeout = 30s`，`allowed_updates = ["message", "callback_query"]`），`offset` 持久化到 `state_json.update_offset` 防止重启重复处理。
  - 支持先发配对码完成管理员绑定，支持文本与按钮回调（调用 `answerCallbackQuery` 消去按钮加载态）。

#### 3. `wecom_app`（企业微信 · 自建应用）
- **能力**：`outbound = true`, `inbound = true`（配置回调参数时启用）, `photo = true`, `binding_mode = FormWithPairing`。
- **配置**：`corp_id`、`agent_id`、`app_secret`（`secret = true`）、`to_user`（默认 `@all`，支持 `u1|u2`）、`api_base_url`（默认 `https://qyapi.weixin.qq.com`，支持填写反代地址绕开企业微信固定公网出口 IP 白名单 `60020` 限制）、`proxy_mode` / `custom_proxy_url`；可选回调入站字段 `callback_token`（`secret = true`）、`encoding_aes_key`（`secret = true`）。
- **出站协议**：
  - 宿主内存按渠道实例维护 `access_token` 单飞刷新缓存（提前 120s 过期）；遇 `errcode ∈ {40014, 41001, 42001}` 清空缓存并自动重试一次；遇 `errcode ∈ {-1, 45009, 45011}` 返回 `Retryable`；遇 `40003 / 81013` 或 `invaliduser` 返回 `Permanent`。
  - **无公网 URL 带海报图文卡片**：有海报时，宿主先校验图片为 JPG/PNG（≤ 10 MiB）并调 `cgi-bin/media/upload?type=image` 获取临时 `media_id`，发送 **`mpnews`** 图文卡片（使用 `thumb_media_id`，同时支持企业微信与个人微信「微信插件」直接展示封面图，无需暴露公网图片地址）；无海报或上传失败退化为 `text`（按 UTF-8 **2048 字节**安全切分，不截断多字节字符）。
- **可选入站回调**：
  - 挂载公开路由 `GET|POST /api/v1/notifications/webhooks/wecom/{channel_id}`（设置表单提供一键复制回调 URL）：必须已配置 `callback_token` + `encoding_aes_key` 且启用交互；启用交互时自动同步企业微信自建应用自定义菜单（快捷触发 `/subs`、`/jobs`、`/checkin`、`/help`）；`GET` 完成 SHA-1 签名校验与 AES-256-CBC `echostr` 解密校验；`POST` 校验 `msg_signature` 并解密 XML 文本消息与菜单 `click` 事件后投入统一入站路由器（立即回 200 空串，异步回复结果避免 5 秒超时）。

#### 4. `wecom_bot`（企业微信 · 智能机器人长连接）
- **能力**：`outbound = true`, `inbound = true`, `photo = true`, `binding_mode = FormWithPairing`。
- **配置**：`bot_id`、`bot_secret`（`secret = true`）、`default_chat_id`（可选，支持 `user:<id>` 或 `group:<id>`）、`ws_url`（默认 `wss://openws.work.weixin.qq.com`）。
- **连接与入站协议**：
  - 由宿主主动向 `ws_url` 建立 TLS WebSocket 长连接（**免公网域名、免回调端口、免固定 IP 反代**）；连接建立后发送 `{"cmd":"aibot_subscribe","headers":{"req_id":...},"body":{"bot_id":...,"secret":...}}` 完成鉴权。
  - 鉴权成功后每 30 秒发送 `{"cmd":"ping",...}` 心跳；断线按 `1s / 2s / 5s / 10s / 30s / 60s` 指数退避重连，收到 `CancellationToken` 时在 5 秒预算内优雅关闭。
  - 收到私聊/群聊回调消息后归一化为 `InboundMessage` 交由入站路由器，并记录互动过的目标。
- **出站协议**：
  - 文本与图文通过同一长连接发送 `aibot_send_msg` 并按 `req_id` 等待平台 ACK（超时 10s 归为 `Unknown` 不盲目重发）。
  - Markdown 按 UTF-8 **4000 字节**安全切块；有海报时按官方分片协议（每片 512 KiB：`aibot_upload_media_init` → `aibot_upload_media_chunk` → `aibot_upload_media_finish`）上传图片拿到 `media_id` 后发送图片 + Markdown 说明，上传失败自动退化为纯 Markdown。

#### 5. `weixin_ilink`（个人微信 · iLink 扫码，免部署 OpenClaw）
- **能力**：`outbound = true`, `inbound = true`, `photo = true`, `binding_mode = QrFlow`。
- **网络策略**：直连 `https://ilinkai.weixin.qq.com`（国内直连，**刻意不走境外代理**）。
- **扫码绑定状态机（`QrFlow`）**：
  - 同一时刻单飞（重新发起扫码自动终止旧 challenge 避免孤儿任务）；TTL 5 分钟，二维码过期最多自动刷新 3 次。
  - 后台异步长轮询 iLink 扫码状态，前端 `GET /api/v1/notifications/bindings/flows/{flow_id}` 只读内存快照毫秒级返回；状态流转：`pending` → `scanned` →（可选 `need_input` 提交手机配对数字）→ `confirmed`（落库凭据并热启动通道后对外返回 `confirmed`）或终态 `already_bound` / `expired` / `failed`。
- **收发协议与关键防坑约束**：
  - 凭据 `bot_token` + `base_url` 存 `config_json`，游标 `sync_buf` 与最近会话 `context_token` 存 `state_json`。
  - 入站循环长轮询 `getupdates`（单次超时属正常控制流）；**仅当 `from_user_id == bound_user_id` 时才更新持久 `context_token`**（严禁被未授权陌生人的入站消息污染推送会话令牌）；且必须在整批入站消息完成路由后才推进并持久化 `sync_buf`（停机取消置位后停止推进游标，防丢消息）。
  - **首次未激活会话提示**：扫码绑定刚完成、绑定人尚未在微信发过第一条消息前，`context_token` 为空；此时执行主动推送或「测试通知」不报底层协议错，直接返回明确引导*「微信已绑定，请先在手机微信向机器人发送任意一条消息激活会话后，即可接收主动通知」*（扫码完成弹窗同步提示）。
  - **出站图片加密上传协议**：调用 `getuploadurl` 获取上传参数，生成随机 16 字节 AES 密钥并对 JPG/PNG 字节执行 **AES-128-ECB（PKCS#7）** 加密后直传 `https://novac2c.cdn.weixin.qq.com/c2c`，再携带 `encrypt_query_param`、`base64(hex(aes_key))` 与 `mid_size` 发送 `item_list[type=2]` 图片消息；上传失败自动退化为纯文本发送。
  - 收到 `ret == -14` 或 `errcode == -14` 时立即将渠道标为 `stale`、停止轮询并提示重新扫码，绝不死循环重试。

---

## 4. 存储设计（`app.db`，ADR-0008）

新增 3 张表至 `crates/store/src/schema/v1/app.sql`，将 `APP_USER_VERSION` 递增为 `2`（遵循零向后兼容与 `definitions::validate` 严格 DDL 校验）。

```sql
CREATE TABLE notification_channels(
  id TEXT PRIMARY KEY NOT NULL,
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
  interactive_enabled INTEGER NOT NULL DEFAULT 0 CHECK(interactive_enabled IN (0,1)),
  categories_json TEXT NOT NULL,
  config_json TEXT NOT NULL,
  state_json TEXT NOT NULL DEFAULT '{}',
  owner_scope TEXT NOT NULL DEFAULT 'global' CHECK(owner_scope IN ('global','user')),
  owner_user_id TEXT REFERENCES users(id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','stale','error')),
  last_error TEXT,
  revision INTEGER NOT NULL DEFAULT 1 CHECK(revision > 0),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX notification_channels_kind_enabled_idx
  ON notification_channels(kind, enabled);

CREATE TABLE notification_channel_bindings(
  id TEXT PRIMARY KEY NOT NULL,
  channel_id TEXT NOT NULL REFERENCES notification_channels(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  platform_user_id TEXT NOT NULL,
  platform_chat_id TEXT NOT NULL,
  platform_thread_id TEXT,
  display_name TEXT,
  receive_notifications INTEGER NOT NULL DEFAULT 1 CHECK(receive_notifications IN (0,1)),
  allow_interaction INTEGER NOT NULL DEFAULT 1 CHECK(allow_interaction IN (0,1)),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  UNIQUE(channel_id, platform_user_id)
);
CREATE INDEX notification_channel_bindings_user_idx
  ON notification_channel_bindings(user_id);

CREATE TABLE notification_delivery_logs(
  id TEXT PRIMARY KEY NOT NULL,
  event_id TEXT NOT NULL,
  channel_id TEXT NOT NULL REFERENCES notification_channels(id) ON DELETE CASCADE,
  category TEXT NOT NULL,
  event_kind TEXT NOT NULL,
  title TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('delivered','failed','unknown','dropped')),
  error_message TEXT,
  attempts INTEGER NOT NULL DEFAULT 1 CHECK(attempts > 0),
  created_at INTEGER NOT NULL,
  finished_at INTEGER NOT NULL
);
CREATE INDEX notification_delivery_logs_created_idx
  ON notification_delivery_logs(created_at DESC);
CREATE INDEX notification_delivery_logs_channel_idx
  ON notification_delivery_logs(channel_id, created_at DESC);
```

### 多用户预留设计说明
- `notification_channels` 的 `owner_scope` / `owner_user_id` 第一期固定为 `'global'` / `NULL`（仅管理员可读写）。
- `notification_channel_bindings` 已将 `(channel_id, platform_user_id)` 绑定到宿主 `users.id`，并在删除用户时随 `ON DELETE CASCADE` 自动清理。
- 第一期：仅允许管理员生成配对码、创建绑定和触发机器人交互；但出站路由已支持「若事件携带 `owner_user_id` 且渠道存在该用户绑定，优先发往其绑定目标，否则回退管理员绑定/渠道默认目标」。二期只需放开成员侧配对码 API 与成员设置入口即可启用普通成员自主绑定。

---

## 5. 有界异步投递与锁纪律

1. **绝不跨锁 IO**：业务代码在释放 `Store` 写锁及 `LibraryWorkLease` 之后调用 `state.notifications.publish(event)`，该方法仅做轻量内存入队（非阻塞 `try_send`）。
2. **每渠道独立串行发送泵**：
   - 每个启用的渠道拥有一个容量为 `128` 的有界队列和独立异步 worker 任务；
   - 串行发送天然防止同一 Bot 并发打穿平台限频，也使企微 `access_token` 刷新与 `wecom_bot` 长连接写入无锁竞争；
   - 队列满时优先丢弃 `Info` 级别或新入项，记录 `dropped` 投递日志与 `warn!` 计数，绝不阻塞调用线程。
3. **有限重试与停机收敛**：
   - `Retryable` 最多重试 2 次（退避 `2s` / `5s`，若平台给出 `retry_after_ms` 则按其值并封顶 `60s`）；
   - `Unknown` 记 `unknown` 日志且不重发；
   - `Permanent` 记 `failed` 日志，若 `auth_invalid` 则经 `store_write` 将渠道标为 `stale` 并停止该渠道入站任务；
   - 投递日志后台按 7 天保留期或最多 2000 条定期修剪。
4. **只读实例隔离**：遵循 `write_gate` / `instance_writable`，当实例处于只读模式（另一实例持有租约）时，**不启动任何入站轮询/长连接**（防止 TG 409 冲突或抢占企微长连接），写接口一律返回 `409 instance.read_only`。

---

## 6. 入站交互与配对设计（第一期确定性交互）

### 6.1 入站处理流水线
```
渠道入站（TG getUpdates / 企微长连接 / 企微回调 / 微信 iLink）
  → 归一化 InboundMessage
  → 幂等去重（按 channel_id + chat_id + 类型化 InboundId(Message/Callback)，LRU 512；与有界会话队列入队同锁原子完成，队满时返回可重试繁忙提示且不写入去重表）
  → 优先检查 6 位配对码（10 分钟有效、单码最多 5 次失败即作废）
  → 身份解析：查 notification_channel_bindings 联表核验 users 实时状态
      - 必须同时满足 users.enabled == 1 且（一期限制）users.role == 'admin'
      - 未绑定、已禁用（含 DELETE /users/{id} 202 异步清理中）或降权账号：立即拒绝业务查询与操作（出站个人路由同样跳过 enabled == 0 用户）
  → 按 (channel_id, chat_id, platform_user_id, thread_id) 隔离的有界串行会话队列（InteractiveRouter，内存会话 TTL 10 分钟，核验会话归属 user_id 一致）
  → 按钮回调仅接受当前阶段不透明令牌格式（sel:<token>:<idx> / act:<token>:sub / act:<token>:dl / dl:<token>:<idx>，1~64 字节）；缺失、不匹配或旧格式一律提示过期且不刷新会话 TTL
  → 通过渠道回复文本 / 海报 / TG 按钮
```

### 6.2 第一期支持的确定性交互指令
| 输入 | 行为 | 复用的宿主能力 |
|---|---|---|
| `/help` 或 `帮助` | 展示可用指令与当前绑定身份 | — |
| `/subs` 或 `订阅` | 列出当前活跃 `Subscribe`（标题、季数、已入库/目标集数、状态） | `Store::list_subscribes`（只读池） |
| `/jobs` 或 `任务` | 列出最近 8 条 `Job` 的类型、状态与摘要 | `jobs_readers`（只读池） |
| `/checkin` 或 `签到` | 触发已启用站点签到任务并回执任务状态 | 现有站点维护 / `cm.checkin` 任务入口 |
| 直接发片名 或 `/search <片名>` | 调用 TMDB catalog 搜索，返回编号 `1`~`8` 的候选列表（TG 同时下发 Inline Keyboard 按钮） | 现有 `http::discover` / `media` catalog 服务 |
| 回复序号 `1`~`8` 或点击候选按钮 | 展示所选作品详情并提示操作：`s`（或按钮「添加订阅」）、`d`（或按钮「搜索种子」） | — |
| 回复 `s` / 点「添加订阅」 | 使用默认匹配 `Library` 与默认 `Filter` 创建 `Subscribe` 并返回结果（TV 默认最新季或提示指定季号 `s 2`） | 现有订阅创建服务（含全部校验与调度同步） |
| 回复 `d` / 点「搜索种子」 | 并发搜索已启用 `Site`，返回前 5 个 `Torrent`（编号、站点、体积、做种数、清晰度、Free 标记） | 现有 `indexer` + `search.before/after` Hook |
| 回复 `d1`~`d5` 或点下载按钮 | 通过统一 `DownloadSubmitter` 提交所选种子到默认下载器（经过全部 `download.before` Gate 与预算检查） | 现有 `DownloadSubmitter` |

---

## 7. 插件系统接入通知能力（符合 ADR-0013）

复用现有 `crates/plugin-api/wit/`（v1.0.0，零破坏性变更），并在 `plugin-package` manifest 校验中拒绝已废弃的 `channel-plugin` world 与 `notify:channel` 权限：
1. **`Command::NotifySend((message, channel_ids))`**（`task-plugin` / `endpoint-plugin`）：
   - 在 `crates/api/src/plugins/commands.rs`（及 effect adapter）支持 `"notify.send"` 命令；
   - 通过 `Store::authorize_plugin_command` 精确校验 **`command:notify.send`** 授权（对应 `plugin-package/src/policy.rs` 的 `"notify.send"` 命令白名单，默认目标 `PluginCommandTarget::Global`）；
   - **Site 凭据域防外泄隔离**：若当前调用处于 `PluginSecurityScope::Site`（或插件持有 `http:site-auth` / `indexer:provide` / `maintenance:provide` / `browser:*` 站点凭据域能力），宿主直接拒绝自由文本 `Command::NotifySend`（返回 `permission-denied`），防止站点认证内容借外部通知文本外泄；此类插件只允许经 `notify.emit-event` 触发宿主固定模板通知；
   - 构造 `NotificationMessage { category: NotificationCategory::Plugin, event_kind: "plugin.message", source_plugin_id: Some(plugin_id), ... }`；
   - 若 `channel_ids` 非空则仅投递到其中启用且勾选了 `plugin` 分类的渠道；为空则广播给所有勾选 `plugin` 分类的启用渠道；
   - 宿主强制校验标题/正文长度、脱敏凭据，且通知过程不触发任何新的插件 Hook（杜绝递归循环）。
2. **`HostPorts::notify_emit_event(event_id, channel_ids)`**（`hook-plugin` 的 `GuestRole::Notify`）：
   - 按 `plugin-host/src/phase1_ports.rs` 既有门禁校验 **`notify:send`** 权限与 `GuestRole::Notify` 上下文；
   - 核验 `event_id` 对应真实已提交的 `plugin_outbox` 记录（禁止伪造任意正文）；
   - 由宿主按固定安全模板渲染该事件（不携带任何原始凭据域内容），投递到宿主目标渠道并返回投递追踪 ID。
3. **插件系统告警**：
   - `plugin_outbox` 连续失败入 dead-letter、插件启动/升级异常时，宿主主动发出 `plugin.alert` 通知（归属 `plugin` 分类）。

---

## 8. HTTP API 与前端设置页

### 8.1 Admin API（`/api/v1/notifications/*`，统一 `{ok, data}` / `{ok, error}`）
- `GET /api/v1/notifications/settings` / `PUT /api/v1/notifications/settings` — 读写全局通知设置（默认通知图片模式 `builtin | upload | url | none` 与自定义 URL）
- `POST /api/v1/notifications/settings/default-image` / `DELETE /api/v1/notifications/settings/default-image` — 上传（JPG/PNG ≤ 5 MiB）或移除自定义默认通知封面
- `GET /api/v1/notifications/channel-kinds` — 列出所有已注册渠道类型及其能力、表单 schema、7 大通知分类目录
- `GET /api/v1/notifications/channels` — 列出已配置渠道（凭据脱敏）及状态、绑定数
- `POST /api/v1/notifications/channels` — 创建渠道并热启动（若启用且支持入站）
- `PATCH /api/v1/notifications/channels/{id}` — 更新名称、启停、交互开关、分类勾选或配置（支持可选 `revision` CAS，冲突返回 `409 notification.revision_conflict`；敏感字段留空/省略保留原值，可选密钥传显式 `null` 清空，变更凭据自动重载连接）
- `DELETE /api/v1/notifications/channels/{id}` — 停止后台连接并删除渠道及关联绑定
- `POST /api/v1/notifications/channels/{id}/test` — 走 `http_work` 有界预算发送测试通知（支持传入未保存草稿字段即时测通）
- `POST /api/v1/notifications/channels/{id}/pairing-code` — 生成 6 位绑定配对码（10 分钟有效）
- `GET /api/v1/notifications/channels/{id}/bindings` / `DELETE /api/v1/notifications/channels/{id}/bindings/{binding_id}` — 查看与解绑已绑定平台账号
- `POST /api/v1/notifications/bindings/flows` — 启动交互式扫码绑定流程（`kind = "weixin_ilink"`）
- `GET /api/v1/notifications/bindings/flows/{flow_id}` — 查询扫码绑定内存快照（毫秒级）
- `POST /api/v1/notifications/bindings/flows/{flow_id}/input` — 提交扫码配对数字
- `GET /api/v1/notifications/deliveries` — 分页查看最近投递历史（支持按 `channel_id`、`category`、`status` 过滤）

### 8.2 Public Webhook 路由（仅企业微信自建应用可选回调）
- `GET /api/v1/notifications/webhooks/wecom/{channel_id}` — 企业微信 URL 验证
- `POST /api/v1/notifications/webhooks/wecom/{channel_id}` — 接收加密回调消息（未配置回调密钥或验签失败直接返回 403）

### 8.3 前端「设置 → 通知」页面
- 在 [settings-sections.ts](../../web/lib/settings-sections.ts) 增加「通知与集成」分组下的 `notifications` 分区（Admin 可见）。
- 页面结构：
  1. **默认通知封面卡片**：在「内置默认封面 / 上传自定义图片 / 自定义图片 URL / 不使用默认图」间切换并实时预览（用于无 Media 海报的告警、签到、插件与测试通知）。
  2. **渠道卡片列表**：展示渠道图标、名称、类型、连接状态徽章（运行中 / 凭据失效需重绑 / 异常）、已订阅分类标签、启停开关、测试按钮、绑定/编辑/删除入口。
  3. **新增/编辑抽屉**：选择渠道类型后按 `channel-kinds` schema 动态渲染表单（敏感字段密码输入 + 编辑态“留空保持不变”提示，可选密钥支持显式 `null` 清空；支持图片的渠道提供“无海报时使用默认封面”开关）；勾选 7 大通知分类开关（支持全选/按类关闭，含「其他」分类）。
  4. **个人微信扫码绑定弹窗**：展示实时生成的二维码（SVG/Canvas）、轮询状态文案、按需弹出手机配对数字输入框，确认后自动刷新渠道列表。
  5. **配对码绑定弹窗**：为 TG / 企业微信智能机器人一键生成 6 位配对码并显示操作指引，轮询展示绑定完成结果。
  6. **最近投递记录面板**：展示时间、渠道、分类、标题、成功/失败状态及脱敏错误原因。

---

## 9. 依赖与安全边界

- **依赖控制**：
  - 优先复用 workspace 已有 `ureq`（含 `socks-proxy`）、`tungstenite`、`tokio`、`sha2`、`base64`、`serde_json`、`roxmltree`。
  - 若企业微信自建应用可选回调需 AES-256-CBC 解密（PKCS#7），与微信 iLink 图片加密传输（AES-128-ECB/CBC）按最小依赖引入轻量纯 Rust `aes` + `cbc` + `sha1`（或将 WebSocket TLS 复用 `rustls` / `tungstenite` TLS feature），均统一登记在根 `Cargo.toml` 的 `[workspace.dependencies]`。
- **不破坏已有不变量**：
  - 静态图片端点保持 `public_routes`；
  - 探测默认值（worker 1、远程并发 1、间隔 500ms）不改动；
  - 单元测试全部离线使用本地回环桩或 fake trait，不访问公网 `api.telegram.org` / `qyapi.weixin.qq.com` / `openws.work.weixin.qq.com` / `ilinkai.weixin.qq.com`。
