# Deploy

API + Jellyfin 兼容服务是单个 Rust 二进制（`crates/api`）。前端是 Vite + React SPA（`web/`，pnpm）。

## 部署形态

- **开发**：两个端口。Vite dev（3334）将同源 API 请求代理到后端（18765），
  跨域由后端 CORS 层放行（`CRAWLER_MEDIA_CORS_ORIGINS`，默认放行 127.0.0.1:3334 / localhost:3334）。
- **生产**：一个端口。Rust 监听 `CRAWLER_MEDIA_LISTEN`（默认 127.0.0.1:18765），同时托管：
  - `/` —— 前端静态产物（`CRAWLER_MEDIA_UI` 指向 `web/dist`，SPA fallback 到 index.html）
  - `/api/v1/*` —— 自有 API
  - Jellyfin 兼容路径（/Items、/Videos/...、/Sessions/...）—— 播放器直连同一端口

## 本地运行

媒体信息读取速度可在「设置 → 刮削与整理 → 媒体信息探测」调整：媒体信息并发默认 1、共享远程并发默认 1、远程读取间隔默认 500ms。保存持久化并立即控制后续任务，活动读取继续完成；降低并发后等待活动数下降再准入。完整范围、权限和 API 见[探测设置契约](api-contracts/probe-settings.md)。声纹开关与媒体信息、截图及 TheIntroDB 查询独立，关闭声纹不代表停止所有远程视频读取。

```bash
# 1. 后端（数据目录默认 ./data，可用 CRAWLER_MEDIA_DATA 覆盖）
cargo run -p api --bin crawler-media -- serve

# 2. 前端（开发模式，浏览器同源请求由 Vite 代理到后端）
cd web
pnpm dev   # 监听 127.0.0.1:3334；可用 VITE_BACKEND_TARGET 指定后端，局域网/mDNS 域名通过 CM_DEV_ALLOWED_HOSTS 放行

# 3. 在仓库根目录另开终端：生产构建 + 单端口烟测
pnpm --dir web build             # 产出 web/dist/
CRAWLER_MEDIA_UI="$PWD/web/dist" cargo run -p api --bin crawler-media -- serve
# 打开 http://127.0.0.1:18765；启动成功不是完整播放/协议验收。
```

默认监听：后端 `127.0.0.1:18765`，前端 `127.0.0.1:3334`。首次创建管理员时须独立设置 `CRAWLER_MEDIA_ADMIN_PASSWORD`；已有管理员使用当前保存的口令，不能把该启动变量当作每次重启都会覆盖口令。CLI token 与网页登录口令独立。

构建服务端需要 rustc ≥ 1.97.0（当前锁定的 Wasmtime 和 Cranelift 的最低版本要求）。`Dockerfile` 使用 `rust:bookworm`，自建镜像或使用旧缓存时请先检查 `rustc --version`。

## Docker Compose

```bash
export CRAWLER_MEDIA_TOKEN=your-cli-bearer-token
export CRAWLER_MEDIA_ADMIN_PASSWORD=your-distinct-admin-password
docker compose up --build
```

镜像内单进程（`crawler-media`）监听 18765：静态 UI（`web/dist` 拷入
`/usr/share/crawler-media/ui`）+ API + Jellyfin 兼容，浏览器和播放器都打这一个端口。
镜像内默认 **无 Chromium**。实例级 Browser 开关决定是否使用 CDP：**关闭**时所有请求走 HTTP，不探测端点、不下载、不启动任何浏览器进程，Site 的 `cdp_url` 也不生效；**开启**时端点按 Site `cdp_url` → 实例 `cdp.url` → 受管 Obscura 解析，浏览器只用于 Site 的登录与签到（Site 上选择「浏览器」方式，`maintenance_via = browser`）；**搜索与 RSS 始终走 HTTP**。失败回退规则见下段。端点只接受 `http` CDP discovery URL（不接受 `https`/`ws`/`wss`、内嵌凭据或 query）。

回退规则：登录与签到只在**导航之前**失败（端点不可达、排队超时、target/WebSocket 建立失败、cookie 注入失败）时回退 HTTP 并 warn；导航之后失败直接报错，不会再发一次 HTTP 签到。回退不等于成功。浏览器全局并发默认 3，同一可注册域按公共后缀表串行。每个会话创建独立 BrowserContext，结束时 dispose；不发送 cookie 删除/清空命令，也不修改第三方浏览器的默认上下文。Site cookie 以当前 URL 经 `Network.setCookies` 做 host-only 注入，并经 `Network.getCookies{urls}` 定向回读；当前 Obscura 的回读另限制 path=`/`。不支持 BrowserContext 的端点在导航前失败并回退 HTTP。公共后缀 cookie 拒收能力缺少实测证据，不能宣称已验证。浏览器会话不使用 Site 代理，`maintenance_via = browser` 与 Site 代理在保存时互斥。实现见 `crates/indexer/src/cdp_page.rs`，验证方法见 [ADR-0007](adr/0007-cdp-browser-opt-in.md)。

**数据库启动边界**：Store 初始化空文件并重开匹配五文件生产定义的数据库。启动在写入前只读核对文件身份与生产 DDL 的表/索引/视图定义（含约束），不自动修复不同定义。`library.db` 为 `application_id=1129139249`、`user_version=8`，其余身份见[数据库字典](database/README.md)。v7 及更早目录不匹配当前定义；保留原目录及一致备份，使用独立空目录验收，不自动迁移。首次评估使用独立空数据目录；已有目录不被启动过程重置。新 Site 默认 `maintenance_via = http`，CDP 默认关闭；Profile `render` 不控制搜索。依据：`crates/store/src/open.rs`、`schema/layout.rs`、`schema/definitions.rs`。

从插件系统引入前的构建切换时，即使 `user_version` 一致，旧数据目录也可能因 `app.db`、`library.db`、`subscribe.db` 或 `jobs.db` 的表、索引或触发器定义不同而被拒绝。不要直接替换原实例的可执行文件验证。保留原程序及完整、一致的数据备份，先用独立空目录验收；空目录启动成功不代表原数据已迁移。

验证环境使用独立数据目录。在仓库根目录指定一个尚未用于实例的路径启动，例如：

```bash
CRAWLER_MEDIA_DATA=/absolute/path/to/new-data cargo run -p api --bin crawler-media -- serve
```

新目录初始化独立的 Library、User、Playback 与 Jobs。运行期间需要备份时，使用 SQLite online backup 或先停写并关闭连接；恢复使用与备份文件身份匹配的程序。启动成功不代表查询性能或实例行为已验收。

查询投影的原始事实、精确协议成员、边际计数和查询配置都位于 `library.db`；`library_query_config` 只存一个实例默认语言及 revision。`GET/PATCH /api/v1/settings/metadata-language` 以 revision CAS 更改默认语言，并为受影响 Library 登记持久 `default_locale` 操作；单库 `display_locale` 通过 `PATCH /api/v1/libraries/{id}` 登记持久 `locale` 操作。重建期间读查询可能返回 typed 503 `library.reindexing`，客户端应轮询对应操作。失败的当前 owner 可用 `POST /api/v1/libraries/{id}/operations/{operation_id}/retry` 重试原 ID/游标。查询性能与容量验证见[性能测试方法](testing/storage-performance.md)。

非空且不可验证的管理员凭据使启动失败；环境变量不会隐式覆盖已有密码。凭据规则见 [ADR-0010](adr/0010-password-hashing.md)。Jobs 文件身份、DDL 和初始单例在同一事务初始化；已有数据库只读预检。Jobs 是持久队列，不能当作可删缓存。

**受管 Obscura 启动条件**：开关开启、未配置 `cdp.url`、至少有一个启用的 Site 选择浏览器登录/签到且没有自己的 `cdp_url`、二进制可用。不满足时设置页显示未启动原因（`no_managed_browser_sites`、`not_installed` 等）。受管 daemon 每次启动使用随机空闲端口并只绑定 `127.0.0.1`；只管理本进程拉起的 daemon，关闭开关或应用退出会停止它，外部服务不受影响。

**安装策略**（持久设置项 `obscura.install`，默认 `preinstalled`）：

- `preinstalled`（默认）：不联网。推荐把默认版本 `v0.2.8`（或通过 `CRAWLER_MEDIA_OBSCURA_VERSION` 指定版本 + `CRAWLER_MEDIA_OBSCURA_SHA256` / `obscura.sha256sums` 校验）对应平台原始发布归档（如 `obscura-x86_64-linux.tar.gz`）放为 `<data>/bin/obscura.tar.gz`，应用校验 SHA-256 后解包。实现也接受 `obscura`、`obscura-worker` 加同目录部署者提供的 `obscura.sha256sums`；该方式只能校验与部署者清单一致，不能提供代码固定归档哈希的信任保证，须保证整个目录来源可信。
- `download`：首次需要或版本切换时从 GitHub Releases 下载对应平台归档（默认 `v0.2.8` 使用内置固定 SHA-256 与大小；若通过 `CRAWLER_MEDIA_OBSCURA_VERSION` 指定其他版本，会优先校验 `CRAWLER_MEDIA_OBSCURA_SHA256`，未提供时自动拉取同标签的 `SHA256SUMS` 校验），上限 200 MiB，通过后原子落盘。

归档安装的信任根是代码中写死的哈希与大小；部署者清单方式的信任根则是部署者提供的目录，二者不能混称同一供应链保证。实现见 `crates/api/src/obscura_install.rs`，决策与验证方法见 [ADR-0007](adr/0007-cdp-browser-opt-in.md)。

**`network_mode: host` 风险**：受管 daemon 虽只绑定回环，但同宿主的任何进程都能访问该无鉴权 CDP 端口并读取站点 cookie；在共享宿主上请使用 bridge 网络或改用独立容器中的外部端点。

也可自行运行外部 Browser 并在设置中填 `cdp.url`。非法端点在保存时会被拒绝；保存合法地址只表示配置成功，不等于连通性验证。

## 下载器

qBittorrent / Transmission 通过 `/api/v1/downloaders` 配置（持久化到 SQLite）；进程也接受 `CRAWLER_MEDIA_QB_URL/USER/PASS/API_KEY` 环境变量覆盖（`QB_URL + QB_API_KEY` 优先于账号密码及数据库记录）。`docker-compose.yml` 只启动 crawler-media；qBittorrent / Transmission 需单独部署，文件中保留了可选 qBittorrent 配置示例。部署配置与启动脚本语法可用 `bash scripts/check-deployment.sh` 离线静态核验。

下载器可停用（`enabled = false`）：停用后不再被自动投递选中，手动提交仍可用。

## 环境变量

主要服务启动配置由 [config](<../crates/api/src/config.rs>) 解析，并对未注册的 `CRAWLER_MEDIA_*` 打 warning。Web 构建、类型检查与测试要求 **Node.js ≥ 22**（`web/package.json`）；Docker 构建镜像使用 Node 22。部分运行时工具仍有独立读取点，下面是部署常用变量，不是全部运行时配置的唯一注册表；typed settings 的完整收敛仍待实施。

| 变量 | 默认 | 说明 |
|---|---|---|
| `CRAWLER_MEDIA_DATA` | `data` | 数据目录（SQLite / 缓存 / 图片 / 日志） |
| `CRAWLER_MEDIA_TOKEN` | 必填 | 实例访问令牌（用于 CLI 与受信服务调用；CLI 子命令直接读取该环境变量，不支持 `_FILE`） |
| `CRAWLER_MEDIA_ADMIN_PASSWORD` | 首次必填 | 管理员初始登录口令（不可与 TOKEN 相同，Argon2id 加盐哈希存储，支持 `_FILE`） |
| `CRAWLER_MEDIA_LISTEN` | `127.0.0.1:18765` | 监听地址 |
| `CRAWLER_MEDIA_URL` | `http://127.0.0.1:18765` | CLI 子命令访问本实例的基础 URL |
| `CRAWLER_MEDIA_UI` | 空 | 前端静态产物目录 |
| `CRAWLER_MEDIA_CORS_ORIGINS` | `http://127.0.0.1:3334,http://localhost:3334` | CORS 白名单（逗号分隔） |
| `CRAWLER_MEDIA_BROWSER` | 关 | 启动期 Browser 开关默认值（`1`/`true`/`yes`/`on`），仅在未保存过开关时生效。**只控制开关**：受管浏览器还需预置二进制或将设置项 `obscura.install` 改为 `download`，且至少一个选择浏览器登录/签到的 Site，否则不会启动（设置页显示原因） |
| `CRAWLER_MEDIA_OBSCURA_ALLOW_PRIVATE_NETWORK` | 关闭 | 允许受管 Obscura 访问局域网/私网地址（仅认 `1` 或 `true`，注意 SSRF 风险） |
| `CRAWLER_MEDIA_TMDB_KEY` | 空 | 非空 env／`_FILE` 固定 TMDB API Key 时，UI `PUT /settings/metadata` 返回 409 `settings.env_pinned`；留空时 UI 保存即时生效 |
| `CRAWLER_MEDIA_TVDB_KEY` | 空 | TVDB API Key（支持 `_FILE`；非空时同样锁定 `PUT /settings/metadata` 返回 409，UI 修改后需重启生效） |
| `CRAWLER_MEDIA_QB_URL` / `_USER` / `_PASS` / `_API_KEY` / `_CATEGORY` | 空 | qBittorrent 覆盖（`_PASS` 与 v5.2+ `_API_KEY` 均支持 `_FILE`） |
| `CRAWLER_MEDIA_QB_PATH_MAP` | 空 | qB 路径映射 `容器路径=宿主路径,...` |
| `CRAWLER_MEDIA_TR_PATH_MAP` | 空 | Transmission 路径映射 |
| `CRAWLER_MEDIA_METADATA_PROXY` | 空 | 元数据代理 URL（如 `socks5://127.0.0.1:1080`；非空时锁定 `PUT /settings/proxy` 返回 409；未设时可回退通用 `ALL_PROXY` / `HTTP_PROXY` 而不锁定 UI） |
| `CRAWLER_MEDIA_METADATA_PROXY_USER` | 空 | 元数据代理认证用户名（直接变量非空时锁定 `PUT /settings/proxy`；`_FILE` 仅在数据库未存用户名时作运行时回退且不锁定 UI） |
| `CRAWLER_MEDIA_METADATA_PROXY_PASS` | 空 | 元数据代理认证密码（支持 `_FILE`，非空时锁定 `PUT /settings/proxy`） |
| `CRAWLER_MEDIA_SLOW_REQUEST_MS` | `1000` | 慢请求日志阈值（毫秒），0 禁用 |
| `CRAWLER_MEDIA_FFMPEG_LOG_LEVEL` | `info` | Chromaprint 声纹采集 ffmpeg 日志等级：`info` / `verbose` / `debug`（其他值回退 `info`） |
| `CRAWLER_MEDIA_LEASE_HEARTBEAT_MS` | `20000` | 实例租约心跳间隔（毫秒） |
| `CRAWLER_MEDIA_LEASE_TTL_MS` | `60000` | 实例租约失效窗口（正整数毫秒） |
| `CRAWLER_MEDIA_LEASE_RETRY_MS` | TTL 的一半 | 只读实例重试获取租约的间隔（毫秒） |
| `CRAWLER_MEDIA_ALLOW_MULTI_INSTANCE` | 关闭 | 显式绕过单实例租约，仅用于有意配置的隔离环境 |
| `RUST_LOG` | 全局 `info` + 核心业务 crate `debug` | Rust tracing 日志过滤指令（默认另设 `html5ever=off,selectors=warn`） |

### 密钥文件模式

服务端保密变量支持 `_FILE` 变体，值为存放密钥的文件路径；直接变量优先于文件。
用于 Docker Swarm / Kubernetes Secret 卷，避免密钥出现在 `docker inspect`
或 `/proc/<pid>/environ`：

```bash
CRAWLER_MEDIA_TOKEN_FILE=/run/secrets/cm_token
CRAWLER_MEDIA_ADMIN_PASSWORD_FILE=/run/secrets/cm_admin_password
CRAWLER_MEDIA_QB_PASS_FILE=/run/secrets/qb_pass
CRAWLER_MEDIA_QB_API_KEY_FILE=/run/secrets/qb_api_key
CRAWLER_MEDIA_TMDB_KEY_FILE=/run/secrets/tmdb_key
CRAWLER_MEDIA_TVDB_KEY_FILE=/run/secrets/tvdb_key
CRAWLER_MEDIA_METADATA_PROXY_USER_FILE=/run/secrets/proxy_user
CRAWLER_MEDIA_METADATA_PROXY_PASS_FILE=/run/secrets/proxy_pass
```

文件内容会被 trim；空文件视为未设置（不会用空值覆盖已有配置）。

## 凭证

Site 凭证（cookie / API key / RSS URL）按 [ADR-0003](<adr/0003-plaintext-site-credentials.md>) 明文持久化于 SQLite，须保护数据目录与一致备份。部署 secret 文件／env 必须不进入 Git 或 Docker 构建上下文；“不进版本库”不等于“不进数据库”。

## 数据库维护与当前定义

默认文件共五个：Store 管理 `<data>/app.db`（User/token、Site、Downloader、Filter、设置）、`cache.db`（按来源分表的 HTTP 响应缓存）、`library.db`（Media/别名/采用元数据、Library/根、文件/覆盖/摘要、Playback、Probe/Scan）、`subscribe.db`（Subscribe）；另有独立队列 `<data>/jobs.db`（定义、调度配置、在途任务与历史）。`jobs.db` 不是可丢弃缓存。连接间无跨文件原子事务，备份需保持整体一致。DDL 与布局入口见 `crates/store/src/schema/layout.rs`、`crates/store/src/schema/v1/*.sql`，队列入口见 `crates/api/src/management/state.rs`。

默认注册数据库轻量 optimize（每6小时）、Jobs历史清理（每天、90天、启用）、Playback历史清理（每天、90天、**关闭**），以及分类历史保留 `data_retention`（默认关闭、dry_run=true，QoE/临时目录缓存/探测历史窗口 90 天、操作历史窗口 30 天）。默认只在首次注册时应用，重启保留已有 def 配置。首个启用任务可能立即执行，Jobs超90天终态历史可能在首次后台调度即删除；各def保留latest/tie组，运行／排队行不删。VACUUM默认关闭，绝不因每次DELETE自动重建库。依据 `crates/api/src/maintenance/mod.rs`。

`maintenance/runner.rs` 在批/库边界检查禁用、取消与停机；`jobs::update_def_config_cas` 同事务保存 payload/可选周期并刷新 queued payload，running 保持快照；预览通过 blocking budget 执行。payload token 不含周期版本，不能检测仅改周期的冲突；2 秒清理预算只在批间检查，不是单条 SQL 的硬时间上限；VACUUM 的部分页拷贝无法被 SQLite interrupt 硬停止。性能观察与维护验证方法见[性能测试方法](testing/storage-performance.md)。

不要在运行时复制单个主体文件忽略WAL当备份；采用SQLite online backup或停机后对有关文件的一致备份。不要手工删除DB/WAL/SHM来缩空间。

Library items/gallery/facets 与覆盖的 Jellyfin Items/Latest/Episodes 查询使用统一 `ReaderPool`：app/subscribe/library/cache 容量为 4/2/8/2。API `store_read` / `store_read_handle` 按声明的库获取快照，顺序为 library → app → subscribe → cache，同阶段每库复用一个 lease；读不取得 writer 锁。Jobs 查询另用容量 2 的严格只读池。各库快照不是跨库原子授权快照，响应发布前仍需重验原凭据、角色、ACL 与 Library roster。`store_write` 在实际目标 writer 获取后复查实例和维护准入，写作用域预算 1s；普通 `store_read` 读阶段预算 5s，Library/Jellyfin 多阶段读取使用 30s 请求预算的剩余时间。池满或预算耗尽返回 503；只读实例仍可提供合法读取，写入按合同拒绝。实现入口和边界见 [ADR-0008](adr/0008-sqlite-system-of-record.md)。

metadata/discovery/Playback 和 Jellyfin/Emby 的 mutation 统一经过实例只读与维护门禁，受保护的文件事实删除拒绝且保留数据库事实和视频字节；安全读与显式只读预览保持可用。门禁是准入检查，不能代替停写、等待在途 worker 完成及关闭连接。

HTTP 超时不代表 SQLite worker 已停止；连接与 blocking permit 在实际退出、rollback 和回调清理前继续占用。活跃快照可能限制 checkpoint，不能据 WAL 文件长度判断活跃 frame 数，也不能删除 WAL/SHM“释放”读者。停机或文件身份变化会停止新租用并排空；数据库替换须在所有连接关闭后进行。每个覆盖请求记录独立阶段耗时、最终结果数量、重试和超时阶段；普通请求不安装 SQL trace。认证、准备与重验同样走只读连接；每库单 writer 串行化该库的写入。读池不提升单条 SQL 自身速度，SQL 工作量仍需独立测量。


### Obscura 受管浏览器补充
- **预置方式**（设置项 `obscura.install=preinstalled`，默认值）：归档与部署者清单方式及其不同信任边界见上文「安装策略」，不要求同时准备两套输入。安装器会核对已有安装标记与二进制 hash，不能把同目录手写清单视为防篡改证据。
- **局域网或内网站点**：Obscura 默认禁止访问私网地址。如果确实需要，设置 `CRAWLER_MEDIA_OBSCURA_ALLOW_PRIVATE_NETWORK=1`（默认关闭，注意 SSRF 风险）。
- **版本核对**用 `obscura --version`；不符时显示在状态的 `last_error` 里。
- **进程回收**：daemon 以独立进程组运行，停止时整组回收。应用崩溃后，由下次启动时的 pidfile 回收。
- **权限**：Browser 设置和 Obscura 状态接口仅管理员可读，因为里面有 CDP 端口和二进制路径。
