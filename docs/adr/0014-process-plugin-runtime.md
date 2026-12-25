# ADR-0014 托管子进程插件运行时与统一流式代理

状态：已采纳并实施（宿主 M1–M5）。

设计：[托管子进程插件规范](../plugins/process-plugins.md)；实施：[详细实现文档](../superpowers/plans/2026-12-25-process-plugin-and-115-implementation.md)。

关联决策：[ADR-0008 SQLite 唯一事实来源](0008-sqlite-system-of-record.md)、[ADR-0012 Library 删除语义](0012-library-removal.md)、[ADR-0013 WASM 插件运行时](0013-wasm-plugin-runtime.md)。

## 背景

[ADR-0013](0013-wasm-plugin-runtime.md) 引入的 WASM Component 插件适合策略 Hook、轻量任务、Indexer 与 Site 维护，但受限于无本地文件 IO、`64 MiB` 内存、`60s` 任务墙钟、`max_http_calls = 8`、`5 MiB` HTTP 响应上限，且插件不使用密钥、现有 `/api/v1/plugins/{id}/endpoints/*` 禁止外部 `Location` 跳转并强制登录态。

网盘上传与 `.strm` 播放网关（以 `pan-302` 的 115 合并驱动为例）需要：
- 对几十 GB 的本地文件做零拷贝 SHA1、区间校验与分片长连接上传；
- 维护独立的登录态、OAuth `refresh_token` 单锁串行旋转、独立数据库（目录缓存 / 签到记录 / 生活事件游标与日志 / 上传队列）与直链缓存；
- 支持 115 每日积分签到与 115 生活事件增量监听（并触发 `.strm` 增量同步）；
- 响应外部播放器（Infuse / VidHub / PotPlayer）无 Cookie 的 302 跳转与可选代理 302 视频流，并透传真实 `User-Agent` / `Range`；
- 对用户保持“插件页点安装 → 启用 → 扫码/配置即用”，不要求额外部署 Docker 容器、不配外部地址、不配路径映射、不多开端口；
- 保持 `crawler-media` 主宿主彻底与网盘解耦：宿主不感知任何网盘概念、不存网盘凭据、不依赖网盘 `fileId`/`pickcode`，网盘失效时卸载替换插件即可。

## 决策

1. **双运行时 `.cmplugin` 与按平台分发**：
   - 在既有 `runtime = "wasm"`（默认）之外，扩展 `runtime = "process"` 托管子进程插件。
   - 运行时协议本身**语言无关**（任意实现 HTTP over UDS 的原生静态二进制均可接入）；官方第一方栈（配套 `sdk/crawler-process-plugin-sdk` 与参考插件 `cm.pan115`）统一采用**纯 Rust** 实现，以复用单一工具链并获得更小的包体积（压缩后约 `3~5 MiB`/平台）与更低的常驻内存（约 `10 MiB`）。
   - 包内携带静态可执行文件与 SHA-256 摘要，并复用现有 React Module Federation UI 契约。
   - 仓库分发继续复用**统一的官方插件市场索引**（`crawler-media-plugins/registry/index.json`），支持**按平台拆分 `.cmplugin` 包**（通过 `platforms` 映射由宿主按自身 OS/Arch 自动拉取 `linux-amd64` / `linux-arm64` / `darwin-arm64`），用户无需添加第二个仓库源；本地上传仍兼容多架构 fat 包。
2. **宿主 100% 网盘无关**：宿主不引入网盘账号表、不存网盘 `fileId`/`pickcode`、不配置 `.strm` 域名前缀、不区分普通 302 与代理 302 流量模式；这些全部由插件自行管理。
3. **Unix Domain Socket（`.sock`）单向通信与多实例隔离**：
   - 子进程只监听宿主在原生 `/tmp` 短路径分配的 `.sock`：`/tmp/cm-psock/<hash12>.sock`（其中 `<hash12>` 为 `sha256(canonical_data_dir + "\0" + plugin_id)` 前 12 位小写 hex，规避 macOS 104 / Linux 108 字节上限并隔离同机多实例，严禁放在 NFS/SMB/Docker Desktop 挂载卷上），父目录 `0700`、socket 文件 `0600`。
   - 通信为宿主到子进程的**单向 HTTP over UDS**；子进程永不连接宿主数据库或反向调用宿主管理 API，也不得自行修改 `library_files`。
4. **严格的进程身份与提权收紧**：
   - 子进程必须直接继承主宿主的 `UID`、`GID`、附加组与 `umask`；禁止 `sudo`、`su` 或任何切用户/提权行为。
   - 安装解压时显式剥离 `setuid`/`setgid` 位（二进制权限设为 `0700`）。
   - Linux 下在 `exec` 前设置 `PR_SET_NO_NEW_PRIVS` 与 `PR_SET_PDEATHSIG(SIGTERM)`，防止意外提权及宿主异常退出后产生孤儿进程。
   - 子进程 `stdout`/`stderr` 由宿主异步有界读取并写入独立轮转日志，避免 64KB 管道写满死锁。
5. **统一流式 HTTP 反向代理网关**：
   - 所有针对 `process` 插件的 HTTP 请求都经由宿主统一反向代理转发至对应的 `.sock`，支持流式响应体（不缓冲整段响应，天然兼容 JSON API、SSE 进度流、普通 302 与代理 302 视频流、`Range` 206）。
   - 默认所有路由必须通过宿主 `admin` / `user` 鉴权并禁止外部跳转。
   - **唯一豁免**：插件 Manifest 显式声明 `auth = "public"`（如外部播放器 302 入口）且经管理员显式授予 `endpoints:public` 权限的路由，允许跳过宿主登录；仅当同时声明 `allow_external_redirect = true` 且获授权时允许返回外部 `302/307 Location`。
   - 代理层**始终剥离**请求侧宿主 `Cookie` / `Authorization` / `Proxy-Authorization`，**始终拒绝**响应侧 `Set-Cookie`。
6. **灵活的目录授权边界**：
   - 对于单文件上传 + `replace_with_strm` 场景，插件仅需对 Library 根路径有**只读**权限即可（宿主亲自执行原子 `.strm` 写入、原地账本切换与旧 `.mkv` 清理，确保整理记录始终只有 1 条）。
   - 对于云盘目录批量生成 `.strm`、下载云端字幕或基于生活事件的增量同步，管理员可在插件授权界面**显式绑定可写目标目录**（可以是专用输出目录，也可以按需直接绑定为某 Library 根路径，不强行限定只读）。无论是否可写，插件都绝不直接写宿主 SQLite 数据库。
7. **纯文件级原地替换原语 `replace_with_strm`**：
   - 宿主提供网盘无关的 `replace_with_strm(library_id, root_id?, relative_path, strm_url, delete_local)`（多根 Library 用 `root_id` 消歧，无任何网盘 `fileId`）。
   - 执行顺序：校验 Library 可写 → 原子写入同 stem `.strm` → 单事务原地更新该 `library_files` 行（`hardlink`/`copy`/`move` → `strm`），保留同一 `file_id`、`source_path`、已探测 `file_details`（音字幕轨/章节/分辨率/编码/HDR/时长），并**同步重绑 `playback_units` 中的 `resume_file_revision` / `resume_source_version`**，确保续播位置与收藏不丢失、媒体整理记录（`GET /api/v1/transfers`）始终只有 **1 条**且不触发远程重测。
   - 当 `delete_local = true` 时，检查 `playback_sessions` 是否有该文件的活跃本地会话；有则通过 `pending_file_deletions` 的显式会话等待字段（`wait_for_playback_file_id` + `file_id = NULL` + `RequiredDeletionTarget`）延迟删除，无则按设备/inode/size/mtime 证据立即删除。同 stem `.strm` 保护 sidecar（NFO/字幕/海报），`hardlink` 模式不影响 Downloader 做种。
8. **显式按包信任、独立数据库与只读实例保护**：
   - 原生子进程不在 WASM 内存沙箱内，沿用 `plugin_ui_trust` 模式新增 `plugin_process_trust`：管理员经 Reauth 按 `(plugin_id, package_sha256, binary_sha256)` 显式确认后才允许启动。
   - 每个 `process` 插件（如 `cm.pan115`）拥有**完全独立的 SQLite 数据库**，存放在宿主分配的 `CM_PLUGIN_DATA_DIR` 下，与宿主 ADR-0008 五库彻底隔离（零共享表、零跨库外键），也不违反 ADR-0013“插件配置不使用密钥”的宿主表约束。
   - **只读实例禁止启动**：当 `instance_writable == false` 时，宿主严禁 `spawn` 任何 `process` 插件，防止副实例与主实例并发读写同一份 `CM_PLUGIN_DATA_DIR` SQLite 或同时旋转 OAuth `refresh_token`。
   - **先停后清**：执行 `uninstall`（含清除数据）或 `state-reset` 时，必须确认子进程已完全退出并 `wait()` 回收后，才允许删除或清空 `CM_PLUGIN_DATA_DIR`。
   - 保留 ADR-0008 五文件边界与锁纪律：UDS 请求、磁盘 IO 与 SSE 消费期间绝不持有任何数据库 writer 锁或 reader lease。
   - 保留 ADR-0012 删库语义：删除 Library 立即取消该库相关 `replace_with_strm` 与事件投递，迟到结果不得发布。

## 理由与被否决的备选方案

- **否决“纯 WASM 数据面 IO 承载网盘上传与 302 网关”**：需要新增磁盘切片哈希/流式 PUT 原语、将 20GB 上传改写为 KV 分片状态机、开放受控公开 302 路由并修订 ADR-0013 插件敏感态存储条款，复杂且易受 64 MiB/60s 沙箱边界制约。相比之下，原生纯 Rust `process` 插件直接获得零拷贝磁盘 IO、长连接分片上传、独立 SQLite 与原生流式 302/代理能力，同时照 `pan-302` 做 1:1 协议移植而不破坏 WASM 沙箱不变量。
- **否决“挂载 `/var/run/docker.sock` 拉起插件容器”**：`docker.sock` 等价于宿主机 root 权限，在 macOS 裸机/受限 NAS/K8s 中不可用，且存在容器挂载路径反查映射、容器网络互通与 Registry 拉镜像失败等问题。网盘插件本身是零依赖静态单二进制，直接托管子进程更安全、轻量且全环境通用。
- **否决“先写 `.strm` 再删 `.mkv`、不改宿主”**：现有 `fs_watcher` 只把被删的 `.mkv` 标为 `missing` 而不自动删行，会导致 `GET /api/v1/transfers` 出现 2 条记录（旧 `missing` `.mkv` + 新 `.strm`），并丢失本地探测结果与触发不必要的远程 115 探测。

## 代价与约束

- `process` 插件需要按 OS/CPU 架构构建静态二进制（推荐仓库按平台分包分发）。
- `process` 插件属于“管理员显式信任的本地原生进程”，权限与安全性低于 Wasmtime 内存沙箱；必须在安装/升级确认页明确展示运行模式、二进制 SHA-256 与请求的目录/公开路由权限。
- 在线运行期间需做好子进程健康探测、退避重启、优雅 drain、日志轮转、残留 `.sock` 清理与 `plugin_action_receipts` 幂等对账。
