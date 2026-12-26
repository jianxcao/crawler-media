# 托管子进程插件规范（`runtime = "process"`）

状态：提议（待实施）。决策摘要见 [ADR-0014](../adr/0014-process-plugin-runtime.md)；分阶段工程实现见 [详细实现文档](../superpowers/plans/2026-12-25-process-plugin-and-115-implementation.md)。

本文定义 `crawler-media` 宿主支持托管子进程插件（`.sock` + 流式 HTTP 反向代理 + 通用 `.strm` 原地转换原语）的完整协议与安全契约。整套规范对网盘、115 或任何第三方云存储协议 **100% 无关**。

---

## 1. 架构总览与职责边界

### 1.1 宿主与插件分工

| 侧 | 职责 | 明确不负责 |
|---|---|---|
| **`crawler-media` 宿主** | 1. 双运行时 `.cmplugin` 安装/校验/启停/保活（`wasm` + `process`）<br>2. 统一流式 HTTP over UDS 反向代理网关（含唯一公开 302/流式转发）<br>3. Outbox 事件投递（如 `transfer.completed`、`host.libraries.updated`）与插件动作回执消费（`replace_with_strm` / `library_refresh`）<br>4. 纯文件级原地转换原语 `replace_with_strm`（保留 `file_id`、本地探测结果、续播进度与收藏） | 不感知网盘概念、不存网盘凭据、不懂 `fileId`/`pickcode`、不配置 `.strm` 域名前缀、不区分普通 302 与代理 302 流量模式、不管理 115 签到或生活事件 |
| **`process` 插件子进程** | 监听宿主分配的 Unix Domain Socket（`.sock`），维护**完全独立的 SQLite 数据库**，实现自身业务（如云盘扫码登录、Token 旋转、目录浏览与缓存、每日签到、生活事件监听与增量同步、大文件上传队列、批量生成 `.strm`、`.strm` URL 前缀与签发、普通 302 / 代理 302 流式播放） | 不直接写宿主 SQLite 数据库、不反向连接宿主 API、不占用宿主机 TCP 端口；单文件上云场景下不自行删除 Library 中原有视频文件 |

### 1.2 总体架构图

```mermaid
flowchart TB
    User["管理员浏览器 / 外部播放器 (Infuse / VidHub / Web)"]

    subgraph Host["crawler-media 主宿主 (仅认识本地文件与 .strm)"]
        Sup["进程托管器 (Supervisor)<br/>SHA-256 校验 / 同 UID:GID 拉起 / 保活 / 日志 / Drain"]
        ProxyAuth["鉴权管理代理<br/>/api/v1/plugins/{id}/endpoints/*"]
        ProxyPub["公开流式播放代理 (唯一免登录豁免)<br/>/api/v1/plugins/{id}/public/*"]
        Outbox["Outbox 事件投递<br/>transfer.completed / host.libraries.updated"]
        Consumer["动作消费与回执 (action_consumer)<br/>plugin_action_receipts 幂等"]
        StrmOp["原地转换原语 replace_with_strm<br/>保留 file_id / file_details / playback_units"]
    end

    subgraph Child["process 插件子进程 (如 cm.pan115，零 TCP 端口)"]
        Sock["Unix Socket (/tmp/cm-psock/hash12.sock, 0600)"]
        Core["插件内核<br/>• 独立 SQLite 库 (CM_PLUGIN_DATA_DIR)<br/>• 上传 / 签到 / 生活事件 / 目录缓存<br/>• 只读或按授权目录可写"]
        Sock --- Core
    end

    Sup -- "spawn / SIGTERM / health / stdout-stderr" --> Child
    User -- "Cookie / Bearer (admin/user)" --> ProxyAuth
    ProxyAuth -- "HTTP over UDS (剥离宿主 Cookie)" --> Sock
    User -- "无 Cookie, 带 User-Agent / Range" --> ProxyPub
    ProxyPub -- "流式 HTTP over UDS (302 或 200/206)" --> Sock
    Outbox -- "POST /events over UDS" --> Sock
    Consumer -- "GET /actions/stream (SSE) + pending + ack" --> Sock
    Consumer --> StrmOp
```

### 1.3 单文件 Transfer → 上云 → 原地转 `.strm` 端到端时序

```mermaid
sequenceDiagram
    participant DL as Downloader
    participant H as crawler-media 宿主
    participant DB as library.db / app.db
    participant P as 插件子进程 (.sock)
    participant C as 外部播放器 / Web

    DL->>H: 下载完成
    H->>DB: Transfer 落盘 + 本地探测 + 写 library_files (hardlink)
    H->>DB: 同事务写 Outbox: transfer.completed (含 root_id)
    Note over C,H: 此时用户已可立即播放本地文件 (Transfer 记录 1 条: hardlink)

    H->>P: POST /events (transfer.completed, 含 root_id + local_path)
    P-->>H: 202 Accepted (插件按 event_id 去重并写入独立 DB)
    Note over P: 零拷贝读盘算 SHA1 / 秒传 / 分片上传至云端

    P-->>H: SSE /actions/stream 推送 action: replace_with_strm
    H->>DB: 校验 Library 可写 & 幂等查 plugin_action_receipts
    H->>H: 同目录原子写入 <stem>.strm (URL 由插件决定)
    H->>DB: 单事务原地 UPDATE library_files (.mkv -> .strm)<br/>保留 file_id / source_path / file_details<br/>同步重绑 playback_units 续播版本
    H->>DB: 写入 plugin_action_receipts (applied)
    H->>P: POST /actions/{action_id}/ack
    alt 无活跃本地 playback_sessions
        H->>H: 按 dev/ino/size/mtime 证据 unlink 本地 .mkv
    else 存在活跃本地播放会话
        H->>DB: 写入 pending_file_deletions (wait_for_playback_file_id)
    end
    Note over C,H: 媒体整理记录 (GET /api/v1/transfers) 仍只有 1 条，模式已变为 strm

    C->>H: Playback 请求 /Videos/{id}/stream
    H-->>C: 302 Location: <.strm 中的 URL>
    C->>H: GET /api/v1/plugins/{id}/public/play/... (带真实 User-Agent)
    H->>P: HTTP over UDS 透传 User-Agent / Range
    alt 普通 302 模式
        P-->>H: 302 Location: <云端直链>
        H-->>C: 302 Location: <云端直链>
    else 插件代理流式模式
        P-->>H: 200/206 流式媒体字节
        H-->>C: 200/206 流式转发 (不缓冲整包)
    end
```

---

## 2. `.cmplugin` 包格式与 `plugin.toml` 扩展

在现有 `crates/plugin-package/src/manifest.rs` 的 `PluginManifest` 上增量扩展，保持 `runtime = "wasm"` 为默认值，既有 WASM 插件包无需任何改动。

### 2.1 包分发形态与体积限制

支持两种打包形态，统一使用确定性 ZIP 与 SHA-256 校验：

1. **按平台拆包（推荐仓库分发默认形态）**：
   - 如 `cm.pan115-1.0.0-linux-amd64.cmplugin`、`cm.pan115-1.0.0-linux-arm64.cmplugin`、`cm.pan115-1.0.0-darwin-arm64.cmplugin`；
   - 每个包只包含对应目标架构的单个静态可执行文件。官方推荐纯 Rust 静态构建（`opt-level = "s"`、`lto = true`、`strip = true`，Linux 使用 `musl`），未压缩约 `5~10 MiB`、压缩后仅约 `3~5 MiB`；
   - **共用统一插件市场仓库**：`process` 插件与既有 WASM 插件共同发布在同一个官方索引 `crawler-media-plugins/registry/index.json` 中（无需用户维护第二套插件市场源）。索引条目通过可选 `platforms` 映射列出 `linux-amd64` / `linux-arm64` / `darwin-arm64` 对应的 `package_url` 与 `sha256`，宿主自动按自身平台下载并复用既有的 `update_available`、`prepare_upgrade`、`execute_upgrade` 与 `rollback_plugin` 机制。
2. **多架构 Fat 包（兼容本地手动上传）**：
   - 单个 `.cmplugin` 内同时包含多平台 `bin/*`，便于离线分发。
3. **官方配套 Rust SDK（`sdk/crawler-process-plugin-sdk`）**：
   - 与 WASM 的 `sdk/crawler-plugin-sdk` 并列存放于 `sdk/` 下，封装 `CM_PLUGIN_*` 环境变量解析、`tokio::net::UnixListener::bind` 创建 `.sock` + `chmod 0600`、`axum::serve`、`SIGTERM` 优雅 drain、`/health`、`/events`、SSE `/actions/stream` + `/actions/pending` + `/actions/{id}/ack` 队列协议及 `X-CM-*` 身份提取器，让所有 Rust `process` 插件开箱即用。
   - **独立运行与调试支持**：当未注入 `CM_PLUGIN_SOCK` 时，SDK 支持 `--listen 127.0.0.1:PORT` 回退到标准 TCP 监听，使插件可完全脱离宿主独立启动调试或测试。
   - 协议本身保持语言无关，第三方仍可用 Go/Zig/其他语言实现同等 HTTP over UDS 协议。

**宿主包体积与内存约束调整**：
- 仓库拉取限制（`crates/api/src/plugins/repositories_catalog.rs` 中的 `MAX_PACKAGE_BYTES`）：对 `process` 插件包放宽至 `64 MiB`（`wasm` 包维持既有 `16 MiB` 上限）；
- 本地上传限制（`crates/api/src/http/plugins/multipart.rs` 中的 `MAX_UPLOAD_BODY_BYTES`）：维持 `66 MiB`；
- 归档校验与解包（`crates/plugin-package/src/archive.rs`）：对 `process` 大包改为**流式落盘到临时文件并边写边算 SHA-256**，避免整包读入 `Vec<u8>` 造成内存峰值。

### 2.2 `plugin.toml` 完整示例

```toml
manifest_version = 1
id = "cm.pan115"
name = "115 网盘 STRM 与上传"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["crawler-media"]
description = "基于 115 Cookie + Open API 合并驱动的上传、签到、生活事件、目录浏览与 STRM/302 插件"
config_schema = "{}"
state_schema = 1
runtime = "process"

[process]
health_path = "/health"
startup_timeout_secs = 10
drain_timeout_secs = 30
max_restart_attempts = 5
# 显式声明所需的可写目标目录用途标签。
# 管理员可绑定到专用目录，也可按需直接绑定到某 Library 根路径（不强制只读）。
# 若仅使用“单文件上传 + replace_with_strm”，可不绑定可写目录，只授 library:read 即可。
writable_dir_slots = ["strm_output"]

[process.binaries."linux-amd64"]
path = "bin/cm-pan115-linux-amd64"
sha256 = "<64 位小写 hex>"

# 若为按平台拆分包，则只保留对应单个平台条目；fat 包可同时列出多个平台。

[[components]]
id = "main"
entry = "process"
world = "process-plugin"
permissions = [
  "events:transfer.completed",
  "library:read",
  "command:library.replace-with-strm",
  "command:library.refresh",
  "endpoints:public",
  "endpoints:external-redirect",
]

# process 插件显式通过 [[components.events]] 声明订阅的宿主事件，
# 仅需单权限 events:<kind>（不需要 WASM hook-plugin 的 hooks:<kind> 双权限）。
[[components.events]]
id = "transfer.completed"

[[components.endpoints]]
id = "admin-api"
method = "ANY"
path = "/admin/*"
auth = "admin"
input_schema = "{}"
streaming = true

[[components.endpoints]]
id = "public-play"
method = "GET"
path = "/play/*"
auth = "public"
input_schema = "{}"
allow_external_redirect = true
streaming = true

[ui]
kind = "react-mf"
contract = "1.0.0"
remote_name = "cm_pan115"
entry = "ui/remoteEntry.js"
asset_manifest = "ui/assets-manifest.json"
react = "19.x"
react_dom = "19.x"
capabilities = ["endpoints"]

[[ui.surfaces]]
id = "page"
kind = "page"
expose = "./Page"
title = "115 网盘"
```

### 2.3 Manifest 校验规则（`plugin-package`）

1. `runtime` 仅允许 `"wasm"`（缺省默认值）或 `"process"`。
2. `runtime = "process"` 时：
   - 必须存在 `[process]` 表，且 `binaries` 至少包含 1 个受支持平台键（仅允许 `linux-amd64`、`linux-arm64`、`darwin-arm64`）。
   - 每个 `binaries.<platform>.path` 必须通过路径穿越校验（禁止绝对路径、`..`、`\`、控制字符），且对应条目必须存在于归档内并匹配声明的 64 位小写 `sha256`。
   - `health_path` 必须以 `/` 开头且不含 query/fragment/穿越段。
   - `startup_timeout_secs` 范围 `1..=60`；`drain_timeout_secs` 范围 `1..=300`；`max_restart_attempts` 范围 `0..=10`。
   - `components` 仅允许 `world = "process-plugin"` 与 `entry = "process"`。
3. 事件订阅校验（`[[components.events]]`）：
   - `process` 插件通过 `[[components.events]]` 声明所订阅的宿主事件 ID（如 `"transfer.completed"`），并校验 `permissions` 包含对应单权限 `events:<id>`（不需要 `hooks:<id>`）。
   - 既有 `wasm` `hook-plugin` 仍沿用 `[[components.hooks]]` 与双权限规则，互不干扰。
4. 端点字段校验（扩展 `EndpointManifest`）：
   - `auth` 仅允许 `"admin"`、`"user"`、`"public"`。
   - 当 `auth = "public"` 时：仅允许 `method` 为 `"GET"` 或 `"HEAD"`，且必须声明权限 `"endpoints:public"`。
   - 当 `allow_external_redirect = true` 时：必须同时声明权限 `"endpoints:external-redirect"`。
   - 禁止在非 `process` 插件（Phase 1 `wasm`）的端点上开启 `auth = "public"` 或 `allow_external_redirect = true`。
   - `path` 支持精确路径与尾部 `/*` 前缀通配，禁止中间通配与穿越段。

---

## 3. 安全、信任、独立数据库与进程身份不变量

### 3.1 显式按包信任（`plugin_process_trust`）

与现有 `plugin_ui_trust` 保持同一安全等级与交互模式：
- 原生子进程不受 Wasmtime 内存/文件系统沙箱约束，安装后默认 `installed-disabled`。
- 管理员在启用或升级 `process` 插件时，必须经过现有 Reauth 流程（`POST /api/v1/plugin-reauth` 传 `purpose = "plugin-process-trust"`），再调用 `POST /api/v1/plugins/{id}/process-trust/grant`（请求体含 `expected_revision`、`reauth_token` 及可选 `package_sha256` / `binary_sha256` 校验）显式确认信任后，宿主才允许 `spawn` 子进程。
- 撤销执行信任（`POST /api/v1/plugins/{id}/process-trust/revoke`）会立即停止运行中的子进程并将已启用插件持久化置为停用状态。
- 每次 `spawn` 前宿主必须**再次计算磁盘上二进制文件的 SHA-256**，与 `plugin_process_trust.binary_sha256` 比对不一致时拒绝启动并置为 `disabled` / 记录 `error!` 日志。
- 升级产生新 `package_sha256` 或 `binary_sha256` 时，旧信任记录不自动延续，需重新确认。

### 3.2 严格继承主宿主身份（UID / GID / 附加组 / umask）

在 NAS / Docker（`PUID` / `PGID` / `UMASK`）环境下必须满足以下硬性不变量：
1. **同用户同组同 umask**：宿主通过 `std::process::Command` 启动子进程时**不调用** `.uid()` / `.gid()`，不调用 `sudo` / `su` / 任何提权包装器，直接继承主宿主的真实/有效 `UID`、`GID`、附加组与 `umask`。
   - 保证 `0600` 权限的 `.sock` 文件可由宿主与子进程互通；
   - 保证子进程可读宿主 Transfer 进 Library 的媒体文件；
   - 保证子进程在 `CM_PLUGIN_DATA_DIR` 及授权 `strm_output` 目录创建的文件与目录属主、权限与主宿主一致。
2. **剥离危险权限位**：解压安装 `bin/*` 时，显式将文件权限设置为 `0700`（Unix 强制清除 `04000` setuid、`02000` setgid、`01000` sticky 位）。若归档条目携带 setuid/setgid 位，`plugin-package` 直接拒绝或强制覆盖为 `0700`。
3. **Linux 内核收紧（`pre_exec`）**：
   - 调用 `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)`：防止通过 setuid/file caps 提权；
   - 调用 `prctl(PR_SET_PDEATHSIG, SIGTERM)`：即使主宿主被 `kill -9`，内核也自动回收子进程；
   - `pre_exec` 闭包仅做 async-signal-safe 的 `libc::prctl` / `getppid` / `_exit` 调用并附完整 `// SAFETY:` 注释，并在设置 `PR_SET_PDEATHSIG` 后复查 `getppid() != parent_pid` 防止竞态窗口。
4. **环境变量白名单（最小继承）**：不透传宿主全部敏感环境变量；只保留基础系统变量（`PATH`、`HOME`、`TZ`、`LANG`、`LC_ALL`、`TMPDIR`、`SSL_CERT_FILE`、`SSL_CERT_DIR`、`HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY`）加上第 4.2 节定义的 `CM_*` 变量。

### 3.3 独立数据库与目录权限边界

- **完全独立的插件数据库**：每个 `process` 插件（如 `cm.pan115`）在 `CM_PLUGIN_DATA_DIR`（`<DATA_DIR>/plugin-data/<plugin_id>/`，权限 `0700`）内维护自己**完全独立的 SQLite 数据库**（目录缓存、签到记录、生活事件游标与历史、上传队列、凭据、去重与待确认动作队列）。与 `crawler-media` 宿主的 ADR-0008 五库彻底物理隔离，无共享表、无跨库外键。
- **灵活的目录授权（不强行限制只读）**：
  - **单文件上传 + `replace_with_strm`**：只需要 `library:read` 权限即可（宿主读取 `CM_LIBRARY_ROOTS_JSON` 对应目录，插件只读盘算 SHA1 上传，写 `.strm` 与安全删 `.mkv` 由宿主完成）。
  - **批量生成 `.strm` / 下载云端字幕 / 生活事件增量同步**：管理员在授权界面将 `writable_dir_slots`（如 `strm_output`）绑定到合法绝对路径。该路径可以是**独立的 STRM 输出目录**，也可以**按需直接绑定到某个 Library 根路径**。未绑定时对应槽位为空，插件不得写入未授权路径。
- **卸载与重置安全顺序**：执行 `uninstall`（当 `purge_data = true`）或 `state-reset` 时，**必须先优雅停止子进程并完成 `wait()` 回收**，确认无进程持有 `CM_PLUGIN_DATA_DIR` SQLite 句柄后，才允许删除或清空数据目录。

---

## 4. 子进程生命周期与 `.sock` 规范

### 4.1 Socket 路径硬规则（多实例隔离）

- 路径格式：`/tmp/cm-psock/<hash12>.sock`
  - 其中 `<hash12>` 为 `sha256(canonical_data_dir + "\0" + plugin_id)` 的前 12 位小写 hex。
  - **多实例隔离**：同一台机器同时运行生产实例与测试实例（如 `./start-test.sh`，不同 `DATA_DIR`）并安装同名插件时，各自拥有独立 `.sock`，互不覆盖误删。
  - **路径长度安全**：总长仅 30 字节，远低于 macOS `104` 字节与 Linux `108` 字节的 `sun_path` 上限。
- **文件系统要求**：必须位于本机/容器原生文件系统 `/tmp`（禁止放在 `<DATA_DIR>` 以防用户将其挂载在 NFS/SMB 或 macOS Docker Desktop bind mount 上导致 `bind` 失败或随机断连）。
- **权限**：父目录 `/tmp/cm-psock` 由宿主创建并校验属主为当前 UID、权限 `0700`（防止其他本机用户抢先 `connect` 或 symlink 劫持）；子进程 `bind` 后设置 socket 文件权限为 `0600`。

### 4.2 宿主注入的环境变量

| 变量名 | 示例 | 说明 |
|---|---|---|
| `CM_PLUGIN_ID` | `cm.pan115` | 插件 ID |
| `CM_PLUGIN_VERSION` | `1.0.0` | 当前启动版本 |
| `CM_PLUGIN_GENERATION` | `3` | 插件运行代际，供日志关联与升级切换核对 |
| `CM_PLUGIN_SOCK` | `/tmp/cm-psock/3a7f91c2b04d.sock` | 子进程必须监听的 Unix Socket 路径 |
| `CM_PLUGIN_DATA_DIR` | `/data/plugin-data/cm.pan115` | 插件私有独立数据目录（宿主预先 `create_dir_all` + `0700`） |
| `CM_LIBRARY_ROOTS_JSON` | `[{"library_id":"...","name":"Movies","roots":[{"root_id":"...","path":"/media/movies"}]}]` | 获 `library:read` 授权的 Library 根路径映射（含 `root_id`，未授权时为 `[]`） |
| `CM_WRITABLE_DIRS_JSON` | `{"strm_output":["/media/strm"]}` | 管理员显式绑定并授权的可写目标目录（未授权时为 `{}`） |

> 子进程**不需要** `CM_HOST_URL` 或反向回调 Token，所有通讯均为宿主主动连接 `CM_PLUGIN_SOCK`。

### 4.3 状态机、只读实例保护与动态配置更新

1. **只读实例硬禁令**：
   - 当 `instance_writable == false`（另一个主实例持有 `instance_lock`）时，`ProcessPluginManager` **严禁**拉起任何 `process` 插件，防止双实例并发打开同一个 `CM_PLUGIN_DATA_DIR` SQLite 或并发旋转 OAuth `refresh_token`。
   - 当实例从只读切换为可写（恢复取得锁）时，再由启动恢复流程拉起已启用且已获信任的 `process` 插件。
2. **启动（Starting）**：
   - 校验 `plugin_process_trust` 已授予当前 `(plugin_id, package_sha256, binary_sha256)`；
   - 再次校验二进制 SHA-256 与权限位（无 setuid/setgid）；
   - 确保 `/tmp/cm-psock` 为当前 UID 所有且权限 `0700`；清理可能残留的同名旧 `.sock` 文件（检查 `symlink_metadata` 为 socket 或普通残留文件时 unlink，若是意外目录则报错拒绝）；
   - 拉起子进程并接管 `stdout`/`stderr` 日志管线（见 4.4 节）；
   - 按 100ms 间隔轮询 `GET <health_path>` over UDS，直到返回 HTTP `200` 且 `status == "ok"` 或超过 `startup_timeout_secs`；
   - 就绪后校验 `.sock` 存在且属主等于当前 UID。
3. **运行与保活（Running）**：
   - 监控子进程退出状态与周期健康检查（每 15s `GET <health_path>`，连续 3 次失败视为失活）；
   - 异常退出/失活时按指数退避自动重启（`1s -> 2s -> 4s -> 8s -> 16s`，上限 `max_restart_attempts`）；
   - 若连续重启超限，将状态标记为 `degraded` 并记录 `plugins.failure_reason`，停止无限重启风暴；
   - 每次重启成功后立即触发一次 `GET /actions/pending` 对账。
4. **运行期动态变更同步**：
   - **Library 新增/删除/改根路径**：宿主经 `POST /events` 向已获 `library:read` 的 `process` 插件推送 `host.libraries.updated`（携带最新授权的 `library_roots` 数组）；
   - **可写目录槽位（`writable_dir_slots`）授权变更**：宿主自动触发一次优雅重载（`drain -> restart`）并注入新的 `CM_WRITABLE_DIRS_JSON`。
5. **优雅停机与升级切换（Draining → Stopped）**：
   - 禁用、卸载、升级或主宿主收到 `SIGINT`/`SIGTERM` 时：
     1. 关闭代理网关新准入与事件投递；
     2. 断开 SSE 连接并向子进程发送 `SIGTERM`；
     3. 在 `drain_timeout_secs` 窗口内等待子进程持久化断点并退出；
     4. 超时仍未退出则发送 `SIGKILL` 并 `wait()` 回收僵尸进程；
     5. 确认进程完全退出后删除 `.sock` 文件，**绝不在旧进程退出前拉起新版本**或清理 `CM_PLUGIN_DATA_DIR`。

### 4.4 子进程 `stdout`/`stderr` 日志管线（防管道死锁）

- **禁止**使用未持续读取的 `Stdio::piped()`（64KB 内核管道写满会让子进程永久阻塞）；
- **禁止**使用 `Stdio::null()`（否则无法排查 115 上传风控、签到失败与异常崩溃）；
- **标准做法**：宿主通过独立异步行读取器持续排空 `stdout`/`stderr`（单行长度上限如 16 KiB，防止恶意或异常超长行打爆内存），按插件写入独立轮转日志文件 `<LOG_DIR>/plugins/<plugin_id>.log`（如单文件 10 MiB、保留 3 个轮转备份），并可选将 `error` 级别摘要桥接至宿主 `tracing`；
- 管理端提供受 `admin` 鉴权的只读日志尾部查询接口（`GET /api/v1/plugins/{id}/process/logs?tail=200`）。

---

## 5. `.sock` 最小 HTTP 协议契约（单向宿主 → 子进程）

所有协议均为标准 HTTP/1.1 over Unix Domain Socket，请求/响应体统一 UTF-8 JSON（流式响应除外）。

### 5.1 `GET /health`（或 `manifest.process.health_path`）

响应 `200 OK`：

```json
{
  "status": "ok",
  "version": "1.0.0",
  "active_jobs": 1,
  "drainable": true
}
```

- `status`: `"ok"` | `"starting"` | `"draining"` | `"degraded"`（可选字段 `"detail"`）。

### 5.2 `POST /events`（宿主 Outbox 至少一次投递）

宿主沿用 `plugin_event_outbox` / `plugin_event_deliveries` 投递 `[[components.events]]` 声明且已获 `events:<kind>` 授权的事件。子进程**必须**按 `event_id` 幂等去重：已受理/已处理返回 `200 OK` / `202 Accepted`；暂忙或内部错误返回 `5xx` 或 `429`，宿主按退避重试。

**① `transfer.completed`**

```json
{
  "event_id": "evt_01J...",
  "schema_version": 1,
  "event_kind": "transfer.completed",
  "occurred_at": 1766630400000,
  "library_id": "0194...",
  "root_id": "0194...",
  "file_id": "0194...",
  "file_revision": 1,
  "source_version": "s123-m456",
  "media_id": "0194...",
  "relative_path": "Movies/Example (2024)/Example (2024).mkv",
  "local_path": "/media/movies/Example (2024)/Example (2024).mkv",
  "file_count": 1,
  "total_bytes": 18432910336,
  "is_strm": false
}
```

- `root_id` 用于多根 Library 下精确消歧（宿主按发布时的根绑定写入，投递阶段不再通过磁盘探测回退到其他根）；
- `file_id`、`file_revision`、`source_version` 在发布同一事务内取自 `library_files` 权威行，供后续 `replace_with_strm` 精确绑定源版本；
- `local_path` 仅在插件持有 `library:read` 且对应 Library 处于授权范围、且 `root_id` 匹配已启用根时填充；
- `is_strm = true` 表示已是 `.strm` 文件，上传类插件应直接忽略并返回 `200` 避免循环触发。

**② `host.libraries.updated`**（运行期 Library 或其根路径变更时由宿主主动推送）

```json
{
  "event_id": "evt_lib_1766630405000",
  "schema_version": 1,
  "event_kind": "host.libraries.updated",
  "occurred_at": 1766630405000,
  "library_roots": [
    {
      "library_id": "0194...",
      "name": "Movies",
      "roots": [{ "root_id": "0194...", "path": "/media/movies" }]
    }
  ]
}
```

### 5.3 动作回执机制（SSE + 启动对账 + 显式 Ack）

坚持**单向连接**：子进程把待宿主执行的通用动作持久化在自己的独立 SQLite 队列中，由宿主通过 `.sock` 拉取并在宿主 SQLite 事务提交后显式 Ack。

1. **`GET /actions/stream`**（`Accept: text/event-stream`，支持 `Last-Event-ID`）：每 20s 心跳 `: keepalive\n\n`；事件格式 `id: <action_id>\nevent: action\ndata: <Action JSON>\n\n`。
2. **`GET /actions/pending?limit=50[&cursor=<opaque>]`**：启动与重连后立即调用，返回 `{ "items": [ <Action JSON>, ... ], "next_cursor": "<opaque>" | null }`。游标必须基于单调递增的入队序号（而非偏移量或 `action_id` 字典序），已 Ack 删除的游标记录仍可继续向后翻页；宿主每轮对账最多推进 2 页（每页默认 50 条），达到页预算时保留 `next_cursor` 供下一轮继续，到尾后回到首页，进程重启或游标失效时重置游标。
3. **`POST /actions/{action_id}/ack`**：请求体 `{ "outcome": "applied" | "duplicate" | "rejected", "detail": "optional reason" }`。

#### 允许的通用动作白名单（仅 2 种，均 0 网盘概念）

**① `replace_with_strm`**（需要 `command:library.replace-with-strm` 权限）

```json
{
  "action_id": "act_01J...",
  "kind": "replace_with_strm",
  "library_id": "0194...",
  "root_id": "0194...",
  "file_id": "0194...",
  "file_revision": 1,
  "source_version": "s123-m456",
  "relative_path": "Movies/Example (2024)/Example (2024).mkv",
  "strm_url": "http://192.168.1.10:18765/api/v1/plugins/cm.pan115/public/play/a8f92k?sig=...",
  "delete_local": true,
  "expected_size_bytes": 18432910336
}
```

- `file_id`、`file_revision`、`source_version`：必填；宿主在暂存 `.strm` 前校验当前行身份与版本是否完全一致（防止重扫或 **Wash-cut** 后的新源文件被过期上传任务误替换）。仅当已转换 `.strm` 的 `strm_from_revision` / `strm_from_source_version` 与之匹配且 URL 等价时才返回 `duplicate`。
- `root_id`：单根 Library 可省略，多根 Library 必填（否则宿主拒绝并返回 `ambiguous_root`）。
- `strm_url`：合法的 `http://` 或 `https://` URL（≤ 8192 字节，无换行/控制字符），由插件完全控制域名前缀与参数。
- `expected_size_bytes`：可选；提供时宿主在写入 `.strm` 前校验本地文件当前字节数是否一致（防 **Wash-cut** 或手动替换竞态）。

**② `library_refresh`**（需要 `command:library.refresh` 权限）

```json
{
  "action_id": "act_01J...",
  "kind": "library_refresh",
  "library_id": "0194...",
  "root_id": "0194...",
  "relative_paths": ["Movies/Example (2024)"]
}
```

- 用于插件在授权目录批量生成 `.strm` 或通过云端生活事件完成增量同步后，通知宿主增量刷新入库。
- `library_id` 与 `paths` 互斥；`root_id` 与 `relative_paths` 必须配合 `library_id` 使用。
- 指定 `library_id` + `root_id` 且省略 `relative_paths` 时仅扫描该根（若该根暂不可用则保持未回执，绝不放大为整库扫描）；仅当 `root_id` 与 `relative_paths` 均省略时才触发整库扫描。
- 宿主在 Library 库 `plugin_refresh_actions` 中按 `(plugin_id, action_id)` 与原始请求摘要（模式、明确的 `library_id`/`root_id` 与排序去重后的原始路径）做持久化幂等，并保留逐库 `plugin_scan_acceptances` 记录：App 回执写入前丢失并重放同一动作时（即使目录已删除）直接补写原结果，不会重新解析磁盘、新建扫描或推进 `dirty_rev`；多 Library 首次接收在单一 Library 事务内原子提交。

### 5.4 管理接口与公开接口路由约定

- 鉴权管理接口：去除 `/api/v1/plugins/{id}/endpoints` 前缀后原样转发至 UDS（如 `/api/v1/plugins/cm.pan115/endpoints/admin/files` → UDS `GET /admin/files`，与 `plugin.toml` 中 `path = "/admin/*"` 一一对应）。
- 公开播放接口：去除 `/api/v1/plugins/{id}/public` 前缀后原样转发至 UDS（如 `/api/v1/plugins/cm.pan115/public/play/a8f92k?sig=xxx` → UDS `GET /play/a8f92k?sig=xxx`，与 `plugin.toml` 中 `path = "/play/*"` 一一对应）。

---

## 6. 宿主统一流式 HTTP 反向代理网关

### 6.1 路由挂载与鉴权分层（对齐现有 `crates/api/src/http/routes/mod.rs`）

现有代码事实：
- 当前 `/api/v1/plugins/{id}/endpoints/{*endpoint_path}` 仅挂载在 `admin_routes`（挂有 `auth::require_admin`）之下，并带有静态 `.layer(DefaultBodyLimit::max(1 MiB + 4 KiB))`。

改造后分层约定：

| 外部路径 | 挂载位置（`crates/api/src/http/routes/mod.rs` & `http/mod.rs`） | Body 限制 | 鉴权 | 外部 `Location` |
|---|---|---|---|---|
| `/api/v1/plugins/{id}/endpoints/{*endpoint_path}` | 从 `admin_routes` 的静态 `require_admin` 中拆出为 `authenticated_plugin_endpoint_routes()`（挂在 `auth::authenticate` 之内；若某实例选择仅允许 admin，也可继续只保留 admin），**按 Manifest `auth` 字段在 handler 内精确校验 `admin` 或 `user`** | **移除**路由级 1 MiB 静态限制：`wasm` 分支在 `endpoints.rs` 内继续强制 `1 MiB` 上限；`process` 分支走流式透传并限制最大请求体 `64 MiB` | 必须登录；再按 Manifest 校验 `admin` / `user` 及 `ep.capabilities` 授权 | 默认禁止；仅当 `allow_external_redirect = true` 且已授权 `endpoints:external-redirect` 时放行 |
| `/api/v1/plugins/{id}/public/{*endpoint_path}` | `public_routes()`（与 `/images/proxy`、`/notifications/webhooks/wecom/{channel_id}` 并列） | 无请求体（仅 `GET`/`HEAD`） | 跳过宿主登录，但必须：① 插件为 `process` 且 `enabled`；② 路径匹配 Manifest 中 `auth = "public"` 条目；③ 插件持有 `endpoints:public` 授权；④ 仅允许 `GET`/`HEAD` | 仅当条目同时声明 `allow_external_redirect = true` 且已授权 `endpoints:external-redirect` 时放行 `302`/`307` |

> 既有 WASM 插件的 `endpoints.rs` 行为保持 100% 不变（仍强制登录、1 MiB 限制、禁止外部 `Location`）。<br>
> **日志兼容性**：现有 `crates/api/src/http/request_logging.rs` 的 `headers_latency_ms` 只计到响应头就绪，不含视频流 body 或 SSE 长连接传输时间，因此代理 302 长视频流与 SSE 不会误触发慢请求告警。

### 6.2 HTTP 头过滤策略

| 方向 | 规则 | 涉及头部 |
|---|---|---|
| **请求 → 子进程** | **强制剥离**（绝不透传） | `Cookie`、`Authorization`、`Proxy-Authorization`、`X-Api-Key`、`Host`、`Connection`、`Keep-Alive`、`Transfer-Encoding`、`Te`、`Trailer`、`Upgrade`、`X-CM-*`（防客户端伪造） |
| **请求 → 子进程** | **白名单透传** | `User-Agent`、`Range`、`If-Range`、`If-None-Match`、`If-Modified-Since`、`Accept`、`Accept-Encoding`、`Accept-Language`、`Content-Type`、`Content-Length`、`Last-Event-ID`、`Cache-Control` |
| **请求 → 子进程** | **宿主注入（仅鉴权路由）** | `X-CM-User-Id`、`X-CM-Role`、`X-CM-Request-Id`、`X-CM-Plugin-Generation` |
| **子进程 → 响应** | **强制拒绝/剥离** | `Set-Cookie`（遇到直接返 `502` 并记 `warn!`）、`Connection`、`Keep-Alive`、`Transfer-Encoding`、`Trailer`、`Upgrade`、`Proxy-Authenticate` |
| **子进程 → 响应** | **白名单回传** | `Content-Type`、`Content-Length`、`Content-Range`、`Accept-Ranges`、`ETag`、`Last-Modified`、`Cache-Control`、`Content-Disposition`、`Location`（按 6.1 校验）、`Vary`、`Retry-After` |
| **子进程 → 响应** | **安全加固默认头** | 对非 302 响应补充 `X-Content-Type-Options: nosniff` |

### 6.3 流式转发与容错规则

1. **零全包缓冲**：使用 `hyper` + `tokio::net::UnixStream` 建立 HTTP/1.1 Keep-Alive 连接池，请求体与响应体均以 `Body` Stream 方式边收边转，支持 GB 级代理视频流、`Range: bytes=...` `206 Partial Content` 与 `text/event-stream` SSE。
2. **超时策略**：
   - 连接超时 `3s`；
   - **首字节超时**（等待响应头）：管理接口 `30s`、公开播放/302 接口 `15s`；
   - **空闲读超时**（流式响应体两帧/两块之间）：`60s`（不使用固定总时长超时）。
3. **瞬时重启容错**：对幂等的 `GET`/`HEAD` 请求，仅当遇到 `ECONNREFUSED` / `ENOENT` 且插件处于 `enabled` 状态时，等待 `200ms` 自动重试 `1` 次；其余错误直接返回 `502`/`503`/`504`。

---

## 7. 宿主通用原语 `replace_with_strm` 事务与并发不变量

此原语保障“**先本地入库可播，上传完同一条媒体整理记录原地变成 `strm`，且续播进度与本地探测不丢**”。

### 7.1 为什么能只留 1 条记录且不丢探测/续播/收藏

当前代码事实：
- 媒体整理记录（`GET /api/v1/transfers`）直接查询 `library_files`（`crates/store/src/ledger/transfers_page.rs`），通过 `LOWER(f.display_path) LIKE '%.strm'` 判定 `is_strm`；
- 序列化时（`crates/api/src/http/library_admin/transfers.rs`），`is_strm == true` 会将 `transfer_mode` 输出为 `"strm"`，并原样保留 `id`、`source_path`、`resolution`、`codec`、`hdr`、`duration_ms`；
- `file_details`（音字幕轨/章节/指纹/时长）、`library_file_units` 通过 `file_id` 关联；
- **`playback_units` 的续播绑定同时校验 `resume_file_id` + `resume_file_revision` + `resume_source_version`**（见 `crates/store/src/playback/event.rs` 与 `crates/store/src/playback/unit_resume/connection.rs`）。若原地推进 `file_revision` / `source_version` 而不重绑 `playback_units`，用户原有续播位置会失效。

因此，必须在**同一 `library.db` 事务内原地更新 `library_files`、重绑 `file_details` 并同步重绑 `playback_units` 续播版本**。

### 7.2 严格执行步骤（严禁持数据库锁做磁盘 IO）

1. **幂等预检（`app.db` 读）**：查 `plugin_action_receipts(plugin_id, action_id)`；已存在终态则直接补发 Ack 退出。
2. **获取租约与路径校验（无 DB 锁）**：
   - 校验插件持有 `command:library.replace-with-strm` 且对目标 `library_id` 有范围授权；
   - 校验 `strm_url` 合法（`http`/`https`、≤ 8192 字节、无控制字符）且 `relative_path` 无穿越；
   - 获取 `LibraryWorkLease`（遵守 ADR-0012：删库时立即取消）。
3. **解析根路径与查目标行（`library.db` 读，立即释放 lease）**：
   - 若指定 `root_id`，按该根路径拼出目标绝对路径并校验归属 `library_id`；若未指定 `root_id` 且 Library 只有 1 个根路径则自动采用；若为多根 Library 且未传 `root_id`，拒绝并返回 `ambiguous_root`。
   - 通过 `(library_id, norm_path_key(full_path))` 查找 `library_files`（若已是 `.strm` 且内容与 `strm_url` 等价，按幂等 `duplicate` 处理）；
   - 校验行存在、`presence_state == 'present'`、`publication_state == 'published'`，且目标 `<stem>.strm` 未被其他 `file_id` 占用。
4. **磁盘观测与原子写 `.strm`（无 DB 锁）**：
   - 获取路径 claim（`file_delete::transfer_claim`）；
   - `observe_source` 读取旧本地文件身份（`size`、`dev`、`ino`、`mtime_ns`、`source_version`）；若传入 `expected_size_bytes` 且不一致，返回 `rejected`（防 **Wash-cut** 或手动替换竞态）；
   - 写入同目录临时文件 `.<stem>.strm.<rand>.tmp` → `sync_all` → 原子 `rename` 为 `<stem>.strm`；
   - `observe_source` 读取新 `.strm` 的 `SourceObservation`。
5. **单事务原地更新 `library.db`（`store_write`，极小锁粒度）**：
   - 复查 `library_accepts_work(&library_id)`、`config_revision`、`file_revision`/`source_version` 未变、目标 `path_key` 未占用、无 `pending_file_deletions` 冲突；
   - **原地 `UPDATE library_files`**：更新 `path_key`、`display_path`、`file_revision = file_revision + 1`、`source_version`、`source_digest`、`size_bytes`、`mtime_ns`、`stat_known = 1`；保留 `file_id`、`media_id`、`root_id`、`source_path`、`transfer_mode`、`resolution`、`codec`、`hdr`、`hdr_observed`、`quality_source`、`confidence`、`filter_score`、`duration_ms`、`tracks_version` 及海报/背板/剧照字段。
   - **同步重绑 `file_details`**（不清空、不重测）：
     `UPDATE file_details SET source_revision = ?new_rev, source_version = ?new_src WHERE file_id = ?file_id`。
   - **同步重绑 `playback_units` 续播版本**（确保用户续播进度与音字幕选择不失效）：
     `UPDATE playback_units SET resume_file_revision = ?new_rev, resume_source_version = ?new_src WHERE resume_file_id = ?file_id AND resume_file_revision = ?old_rev AND resume_source_version = ?old_src`。
   - 保持 `library_file_units` / `library_units` 不变，调用 `reduce_library_media` 刷新统计（如 `strm_file_count`）。
   - **活跃播放延迟清理设计（修正与现有 `file_delete.rs` 的冲突）**：
     - 现有 `crates/api/src/http/file_delete.rs` 在 `entry.file_id = Some(...)` 时，会要求该路径在 `library_files` 上仍归属该 `file_id`；而原地转换后该 `.mkv` 路径已不在 `library_files` 中，带旧 `file_id` 入队会导致 `file_changed = true` 被永久放弃；若只传 `file_id = None` 又不会等待活跃播放会话结束。
     - 因此在 `pending_file_deletions` 增加可选列 **`wait_for_playback_file_id TEXT`**：当 `delete_local = true` 且存在活跃 `playback_sessions`（`play_method = 'local'` 且 `file_id = ?file_id`）时，同事务写入 `file_id = NULL`、`wait_for_playback_file_id = ?file_id` 及旧 `.mkv` 的 `RequiredDeletionTarget`（`dev`/`ino`/`size`/`mtime_ns`）。`file_delete.rs` 执行前先校验不存在针对 `wait_for_playback_file_id` 的活跃本地会话，再核对 `RequiredDeletionTarget` 后执行 `unlink`（不误删被复用的新文件、不提前断播）。
   - **失败回滚**：DB 事务失败时删除第 4 步新建的 `.strm`，保留原 `.mkv` 不变。
6. **记录动作回执（`app.db` 写）**：写入 `plugin_action_receipts(plugin_id, action_id, outcome='applied', ...)`（若本步前崩溃，重放第 3 步命中等价 `.strm` 返回 `duplicate`）。
7. **即时清理本地副本（无活跃播放会话且 `delete_local = true`，无 DB 锁）**：再次校验旧 `.mkv` 的 `dev/ino/size/mtime_ns` 后 `unlink`。`hardlink` 模式不影响 Downloader 做种；同 stem `.strm` 已存在，sidecar（NFO/字幕/海报）不受影响。
8. **Ack 插件**：调用 `POST /actions/{action_id}/ack` over UDS。

> **关于 `fs_watcher` 竞态防抖**：第 5 步已将 `library_files` 原地更新为 `.strm` 路径：`.strm` 的 create 事件会被识别为“路径已存在且内容一致”，不重复插入行；`.mkv` 的 remove 事件在账本中已无对应 `path_key`，不触发 `missing` 或 sidecar 误删。
