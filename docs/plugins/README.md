# 插件系统架构与方案总览

> **无插件密钥约束**：遵循 [ADR-0013](../adr/0013-wasm-plugin-runtime.md#插件不使用密钥)。插件发布、安装、配置与自定义端点均不提供插件公私钥、签名验签、配置密钥或端点委托密钥；包与静态资产校验 SHA-256 摘要，登录认证与 Site/Downloader/通知凭据由宿主统一托管隔离，前端联邦 UI 由管理员按包摘要显式授权。

本目录定义 `crawler-media` 插件系统的架构边界、WASM 组件契约、React 模块联邦前端与管理 HTTP API：

- [插件编写与组件 API（`authoring.md`）](authoring.md)：`.cmplugin` 包结构、`plugin.toml` 清单、WIT `crawler:plugin@1.0.0` 导入/导出、权限作用域、示例与开发者 CLI。
- [React 插件 UI 与宿主 SDK（`frontend.md`）](frontend.md)：独立前端构建、Module Federation 加载、四类挂载面（Config / Page / AppPage / Dashboard）、`mc_session` 静态资产鉴权、按包 UI 信任与 Host SDK。
- [管理界面与 HTTP API（`ui-and-api.md`）](ui-and-api.md)：页面路由、生命周期交互、CAS/幂等异步操作合同与 `/api/v1/plugin-*`、`/api/v1/plugins/*` 接口明细。
- [架构决策（ADR-0013）](../adr/0013-wasm-plugin-runtime.md) 与 [通知与消息中枢设计](../design/notification-and-messaging.md)：WASM 运行时边界及插件经 `notify:send` 调用宿主通知渠道的职责划分。
- [托管子进程插件规范（`process-plugins.md`，提议）](process-plugins.md)：`runtime = "process"`、Unix Socket 协议、流式 HTTP 反向代理与通用 `replace_with_strm` 原地切换（支撑 `pan-302` / 115 网盘插件化）；见 [ADR-0014](../adr/0014-process-plugin-runtime.md) 与 [详细实现计划](../superpowers/plans/2026-12-25-process-plugin-and-115-implementation.md)。

---

## 1. 模块职责与现行交付范围

| 模块 / 目录 | 职责边界 |
|---|---|
| `crates/plugin-api` | 唯一 WIT 协议源（`crawler:plugin@1.0.0`）、可执行 World 与 11 个核心 Hook 目录常量、无运行时依赖的类型化 DTO 与错误码 |
| `crates/plugin-package` | `.cmplugin` 确定性 ZIP 校验、路径穿越与压缩比防护、`plugin.toml` 闭集解析、UI 资产清单 SHA-256 核验 |
| `crates/plugin-host` | Wasmtime 50.0.1 Component 沙箱池、每调用独立 Store/实例、内存与 fuel 配额、epoch 墙钟截止、权限与调用上下文门禁 |
| `crates/hooks` | 类型化 Filter / Gate / Notify 流水线、策略预算、轨迹审计与敏感错误脱敏 |
| `crates/net-guard` | HTTP 与 Browser 出站 SSRF 防护、DNS/连接 IP 绑定校验、跨 Origin 重定向凭据剥离与 `CredentialSlot` 注入 |
| `crates/indexer` / `crates/downloader` / `crates/subscribe` | 原子 `RegistrySnapshot` 与 `plugin:<id>/<provider>` 命名空间、严格 `.torrent` bencode 解析、统一 `DownloadSubmitter` 与工作流 Hook 接入 |
| `crates/store` / `crates/jobs` | `app.db` 插件生命周期/配置/授权/Scoped KV & Blob/操作命令/UI 信任、`subscribe.db` 下载归属与刷流账本、三库事务性 `plugin_event_outbox`、`jobs.db` 任务与回执围栏 |
| `crates/api/src/{plugins,http/plugins}` | 宿主端口适配、插件仓库与官方市场（`cm.checkin` / `cm.boost`）、内置 `builtin.nexusphp-maintenance`、BrushFlow 刷流服务、窄 `BrowserSession`、Outbox 分发对账与管理 API |
| `sdk/` | Guest Rust SDK（`crawler-plugin-sdk`）、测试组件夹具、前端契约与组件库（`plugin-ui`、`plugin-ui-kit`） |
| `tools/plugin` | 开发者 CLI（集成于 `crawler-media plugin` 子命令：`scaffold` / `validate` / `test` / `build` / `pack` / `dev`） |
| `web/components/plugins`、`web/lib/plugins` | 插件管理与插件市场界面、Module Federation 动态加载器、在线配置保存（`savePluginConfigLive`）与前端 Host SDK 运行时 |

---

## 2. 可执行 World 与核心工作流 Hook 目录

### 2.1 Phase 1 开放的 5 个 WIT World
1. `crawler:plugin/hook-plugin@1.0.0`：工作流 Filter / Gate / Notify 扩展。
2. `crawler:plugin/task-plugin@1.0.0`：周期或手动后台任务（投影为 `jobs.db` 的 `plugin_task`）。
3. `crawler:plugin/endpoint-plugin@1.0.0`：宿主登录鉴权下的自定义 JSON/文本只读查询或异步命令受理端点。
4. `crawler:plugin/indexer-plugin@1.0.0`：自定义站点搜索、RSS、详情、下载引用解析（`dlref-*`）与站点用户统计。
5. `crawler:plugin/maintenance-plugin@1.0.0`：站点会话验证（`verify-session`）与每日签到（`check-in`）。

此外支持无 WASM 组件的纯声明式 `sites/*.yaml` 包与纯前端 `[ui]` 包。

### 2.2 Phase 1 开放的 11 个工作流 Hook（`GET /api/v1/plugin-hook-catalog`）

前置 Filter/Gate 均在数据库 writer 锁、reader lease 与 `LibraryWorkLease` 之外运行；Notify 经所属库事务性 `plugin_event_outbox` 至少一次异步投递，插件按 `event_id` 幂等去重。

| Hook ID | 类型 | 触发时机与允许的干预边界 |
|---|---|---|
| `search.before` | Filter / Gate | 站点搜索派发前：改写查询关键词/授权站点子集，或 `reject` / `defer` 本次搜索 |
| `search.site.after` | Filter | 单站点返回后：过滤或重排该站点的原始候选列表 |
| `search.after` | Filter | 多站点汇总后：跨站点过滤或重排合并后的候选列表 |
| `filter.after` | Filter | 宿主 Filter 准入后：在有界分值上限内调整 `rescore`、剔除候选或调整顺序（不可复活宿主淘汰项） |
| `subscribe.score` | Filter | Subscribe 候选评分阶段：施加有界分值增量（与 `filter.after` 共享累计加分上限）或剔除候选 |
| `subscribe.select` | Filter / Gate | Subscribe 最终选种阶段：从已准入候选句柄集合中重选合法子集，或 `reject` / `defer` |
| `download.before` | Filter / Gate | 提交 Downloader 前：修改授权范围内的目标下载器、相对子目录、分类、标签、限速或暂停标记，或 `reject` / 持久 `defer` |
| `download.after` | Notify | 下载提交结果落定后（含 `Unknown` 对账结算）：观察脱敏提交事实 |
| `transfer.rename` | Filter | `LibraryWorkLease` 与 `recorder.prepare` 之前：提议规范化相对目标路径，宿主随后复核磁盘身份 |
| `transfer.completed` | Notify | Library 文件转移提交发布后：观察已入库文件事实（Library 删除后立即取消未决投递） |
| `site.checkin.after` | Notify | 站点签到维护回执落库后：观察签到结果与窗口状态 |

### 2.3 明确关闭的 Phase 2 预留范围
以下能力在当前版本不开放，`plugin.toml` 中声明会在校验阶段直接拒绝，且无对应路由入口：
- `media-provider`（元数据刮削来源插件）与 `downloader-plugin`（下载器适配器插件）
- `list-plugin` 榜单订阅管理面（`/list-subscriptions*`）
- `site.create.before`、`site.request.before`、`subscribe.create.before`、`playback.started`、`scrape.before` 等 Phase 2 扩展 Hook

---

## 3. 安全、并发与生命周期不变量

- **锁外执行（Zero `.await`/IO/WASM under Locks）**：`app` / `subscribe` / `library` / `cache` 与 `jobs.db` 单写者锁互不嵌套；任何互斥锁、reader lease 与 `LibraryWorkLease` 均不跨 `.await`、网络请求、磁盘 IO 或 WASM 执行持有。
- **凭据域与出站隔离（`net-guard`）**：WASM Guest 永不接触明文 Site `cookie` / `api_key` / `cdp_url` / 代理密码或通知渠道密钥。凭据绑定插件固定运行在 `security_scope = (site_id, credential_epoch)` 域内，`CredentialSlot` 仅对绑定 Origin 的 `SiteRelative` 请求注入，跨 Origin 重定向自动剥离敏感头，且禁止凭据绑定插件调用自由文本 `Command::NotifySend` 外泄认证内容。
- **受控 Browser 三重门禁**：仅内置或实例可信名单插件可申请 `BrowserSession`，且必须同时满足全局 CDP 开关、目标 Site 显式开启 `maintenance_via = browser` 或 `browser_search = true`、以及管理员按站点授予 `browser:maintenance` 或 `browser:search`。
- **副作用幂等与 Unknown 对账**：插件业务写统一提交异步 `Command` 返回 `operation_id`。下载提交遇网络/超时中断保留 `Unknown` 与磁盘预算预留，先经宿主 info-hash 与归属证据对账，绝不换幂等键盲目重投；删除 Library（ADR-0012）立即取消关联插件调用并拒绝迟到结果发布。
- **前端同页面信任边界**：React Module Federation 远程组件运行在当前管理员浏览器会话中，不具备后端 WASM 沙箱隔离；首次加载与每次包 SHA-256 变更均须管理员经 `/api/v1/plugin-reauth` 重新鉴权并写入 `plugin_ui_trust`，静态资产经 `/api/v1/plugin-ui-assets/*` 校验 `mc_session` Cookie、`nosniff` 与 `Cache-Control: private, no-store`。
- **探测限流常量锁定**：媒体信息默认单 worker、声纹默认单 worker、远程读取默认并发 `1`、冷却间隔 `500ms`，不因插件系统改动放宽默认值。

---

## 4. 开发者 CLI 工具链

`tools/plugin`（集成于 `crawler-media plugin` 子命令）提供脚手架、静态校验、离线测试、WASM/React 构建、确定性打包与开发模式热重载：

```sh
crawler-media plugin scaffold [--world hook-plugin|task-plugin|endpoint-plugin|indexer-plugin|maintenance-plugin] [--api 1.0.0] [--ui react] [--id <id>] [--name <name>] <dir>
crawler-media plugin validate <dir-or-.cmplugin>
crawler-media plugin test <dir> [--offline]
crawler-media plugin build <dir>
crawler-media plugin pack <dir> --output <out.cmplugin>
crawler-media plugin dev <dir> --instance <url> [--token <token>] [--once|--watch]
```
