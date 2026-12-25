# 托管子进程插件规范（`runtime = "process"`）

状态：提议（待实施）。决策摘要见 [ADR-0014](../adr/0014-process-plugin-runtime.md)；分阶段工程实现见 [详细实现文档](../superpowers/plans/2026-12-25-process-plugin-and-115-implementation.md)。

本文定义 `crawler-media` 宿主支持托管子进程插件（`.sock` + 流式 HTTP 反向代理 + 通用 `.strm` 原地转换原语）的完整协议与安全契约。整套规范对网盘、115 或任何第三方云存储协议 **100% 无关**。

---

## 1. 架构总览与职责边界

### 1.1 宿主与插件分工

| 侧 | 职责 | 明确不负责 |
|---|---|---|
| **`crawler-media` 宿主** | 1. 双运行时 `.cmplugin` 安装/校验/启停/保活（`wasm` + `process`）<br>2. 统一流式 HTTP over UDS 反向代理网关（含唯一公开 302/流式转发）<br>3. Outbox 事件投递（如 `transfer.completed`）与插件动作回执消费（`replace_with_strm` / `library_refresh`）<br>4. 纯文件级原地转换原语 `replace_with_strm`（保留 `file_id`、本地探测结果、进度与收藏） | 不感知网盘概念、不存网盘凭据、不懂 `fileId`/`pickcode`、不配置 `.strm` 域名前缀、不区分普通 302 与代理 302 流量模式 |
| **`process` 插件子进程** | 监听宿主分配的 Unix Domain Socket（`.sock`），实现自身业务（如云盘扫码登录、Token 旋转、目录浏览与缓存、大文件上传队列、批量生成 `.strm`、`.strm` URL 前缀与签发、普通 302 / 代理 302 流式播放） | 不直接写宿主 SQLite 数据库、不反向连接宿主 API、不自行删除 Library 中的原有视频文件、不占用宿主机 TCP 端口 |

### 1.2 总体架构图

```mermaid
flowchart TB
    User["管理员浏览器 / 外部播放器 (Infuse / VidHub / Web)"]

    subgraph Host["crawler-media 主宿主 (仅认识本地文件与 .strm)"]
        Sup["进程托管器 (Supervisor)<br/>SHA-256 校验 / 同 UID:GID 拉起 / 保活 / Drain"]
        ProxyAuth["鉴权管理代理<br/>/api/v1/plugins/{id}/endpoints/*"]
        ProxyPub["公开流式播放代理 (唯一免登录豁免)<br/>/api/v1/plugins/{id}/public/*"]
        Outbox["Outbox 事件投递<br/>transfer.completed"]
        Consumer["动作消费与回执 (action_consumer)<br/>plugin_action_receipts 幂等"]
        StrmOp["原地转换原语 replace_with_strm<br/>保留 file_id / file_details / 进度 / 收藏"]
    end

    subgraph Child["process 插件子进程 (如 cm.pan115，零 TCP 端口)"]
        Sock["Unix Socket (/tmp/cm-p-xxxxxxxx.sock, 0600)"]
        Core["插件内核<br/>• 私有状态目录 CM_PLUGIN_DATA_DIR<br/>• 只读访问 Library 根路径<br/>• 仅在显式授权目录写批量 .strm"]
        Sock --- Core
    end

    Sup -- "spawn / SIGTERM / health 探测" --> Child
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
    H->>DB: 同事务写 Outbox: transfer.completed
    Note over C,H: 此时用户已可立即播放本地文件 (Transfer 记录 1 条: hardlink)

    H->>P: POST /events (transfer.completed, 含 local_path)
    P-->>H: 202 Accepted (插件按 event_id 去重并入队)
    Note over P: 零拷贝读盘算 SHA1 / 秒传 / 分片上传至云端

    P-->>H: SSE /actions/stream 推送 action: replace_with_strm
    H->>DB: 校验 Library 可写 & 幂等查 plugin_action_receipts
    H->>H: 同目录原子写入 <stem>.strm (URL 由插件决定)
    H->>DB: 单事务原地 UPDATE library_files (.mkv -> .strm)<br/>保留 file_id / source_path / file_details / playback_units
    H->>DB: 写入 plugin_action_receipts (completed)
    H->>P: POST /actions/{action_id}/ack
    alt 无活跃本地 playback_sessions
        H->>H: 按 dev/ino/size/mtime 证据 unlink 本地 .mkv
    else 存在活跃本地播放会话
        H->>DB: 写入 pending_file_deletions 延迟清理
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

## 2. `.cmplugin` 包格式与 `manifest.toml` 扩展

在现有 `crates/plugin-package/src/manifest.rs` 的 `PluginManifest` 上增量扩展，保持 `runtime = "wasm"` 为默认值，既有 WASM 插件包无需任何改动。

### 2.1 包目录结构

```text
cm.pan115-1.0.0.cmplugin（确定性 ZIP，沿用 plugin-package SHA-256 校验）
├── manifest.toml
├── bin/
│   ├── cm-pan115-linux-amd64
│   ├── cm-pan115-linux-arm64
│   └── cm-pan115-darwin-arm64
└── ui/                            # 沿用现有 React Module Federation 产物契约
    ├── remoteEntry.js
    ├── assets-manifest.json
    └── ...
```

### 2.2 `manifest.toml` 完整示例

```toml
manifest_version = 1
id = "cm.pan115"
name = "115 网盘 STRM 与上传"
version = "1.0.0"
api = "1.0.0"
license = "MIT"
authors = ["crawler-media"]
description = "基于 115 Cookie + Open API 合并驱动的上传、目录浏览与 STRM/302 插件"
config_schema = "{}"
state_schema = 1
runtime = "process"

[process]
health_path = "/health"
startup_timeout_secs = 10
drain_timeout_secs = 30
max_restart_attempts = 5
# 显式声明所需的可写目标目录用途标签（实际路径由管理员在授权界面绑定，插件不得自选宿主任意路径）
writable_dir_slots = ["strm_output"]

[process.binaries."linux-amd64"]
path = "bin/cm-pan115-linux-amd64"
sha256 = "<64 位小写 hex>"

[process.binaries."linux-arm64"]
path = "bin/cm-pan115-linux-arm64"
sha256 = "<64 位小写 hex>"

[process.binaries."darwin-arm64"]
path = "bin/cm-pan115-darwin-arm64"
sha256 = "<64 位小写 hex>"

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
3. 端点字段校验（扩展 `EndpointManifest`）：
   - `auth` 仅允许 `"admin"`、`"user"`、`"public"`。
   - 当 `auth = "public"` 时：
     - 仅允许 `method` 为 `"GET"` 或 `"HEAD"`（禁止通过公开路由修改插件状态）；
     - 必须声明权限 `"endpoints:public"`。
   - 当 `allow_external_redirect = true` 时：
     - 必须同时声明权限 `"endpoints:external-redirect"`。
   - 禁止在非 `process` 插件（Phase 1 `wasm`）的端点上开启 `auth = "public"` 或 `allow_external_redirect = true`。
   - `path` 支持精确路径与尾部 `/*` 前缀通配，禁止中间通配与穿越段。

---

## 3. 安全、信任与进程身份不变量

### 3.1 显式按包信任（`plugin_process_trust`）

与现有 `plugin_ui_trust` 保持同一安全等级与交互模式：
- 原生子进程不受 Wasmtime 内存/文件系统沙箱约束，安装后默认 `installed-disabled`。
- 管理员在启用或升级 `process` 插件时，必须经过现有 Reauth 流程，按 `(plugin_id, package_sha256, binary_sha256)` 显式确认信任后，宿主才允许 `spawn` 子进程。
- 每次 `spawn` 前宿主必须**再次计算磁盘上二进制文件的 SHA-256**，与 `plugin_process_trust.binary_sha256` 比对不一致时拒绝启动并置为 `disabled` / 记录 `error!` 日志。
- 升级产生新 `package_sha256` 或 `binary_sha256` 时，旧信任记录不自动延续，需重新确认（与 `plugin_ui_trust` 一致）。

### 3.2 严格继承主宿主身份（UID / GID / 附加组 / umask）

在 NAS / Docker（`PUID` / `PGID` / `UMASK`）环境下必须满足以下硬性不变量：
1. **同用户同组同 umask**：宿主通过 `std::process::Command` 启动子进程时**不调用** `.uid()` / `.gid()`，不调用 `sudo` / `su` / 任何提权包装器，直接继承主宿主的真实/有效 `UID`、`GID`、附加组与 `umask`。
   - 保证 `0600` 权限的 `.sock` 文件可由宿主与子进程互通；
   - 保证子进程可读宿主 Transfer 进 Library 的媒体文件；
   - 保证子进程在 `CM_PLUGIN_DATA_DIR` 及授权 `strm_output` 目录创建的文件与目录属主、权限与主宿主一致。
2. **剥离危险权限位**：解压安装 `bin/*` 时，显式将文件权限设置为 `0700`（Unix 强制清除 `04000` setuid、`02000` setgid、`01000` sticky 位）。若归档条目携带 setuid/setgid 位，`plugin-package` 直接拒绝或记录警告并在解包时强制覆盖为 `0700`。
3. **Linux 内核收紧（`pre_exec`）**：
   - 调用 `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)`：即使子进程后续调用其他二进制也绝不可能通过 setuid/file caps 提权；
   - 调用 `prctl(PR_SET_PDEATHSIG, SIGTERM)`：即使主宿主被 `kill -9`，内核也自动向子进程发送 `SIGTERM` 回收进程，避免孤儿进程占住 `.sock` 与上传任务。
   - 该 `pre_exec` 闭包在 Linux 下使用 `unsafe`，必须仅做 async-signal-safe 的 `libc::prctl` 系统调用并附完整 `// SAFETY:` 注释；同时在 `pre_exec` 之前记录宿主 `ppid` 并在设置 `PR_SET_PDEATHSIG` 后复查 `getppid() != original_ppid` 防止竞态窗口。
4. **环境变量白名单（最小继承）**：不透传宿主的全部敏感环境变量（如数据库密码、管理员初始化口令等）；只保留基础系统变量（`PATH`、`HOME`、`TZ`、`LANG`、`LC_ALL`、`TMPDIR`、`SSL_CERT_FILE`、`SSL_CERT_DIR`、`HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY`）加上第 4.2 节定义的 `CM_*` 变量。

### 3.3 目录权限与数据隔离

- **插件私有状态目录 `CM_PLUGIN_DATA_DIR`**：位于 `<DATA_DIR>/plugin-data/<plugin_id>/`（权限 `0700`）。插件的账号凭据（如 115 Cookie、OAuth token）、目录缓存 SQLite、上传队列 DB 全部存放在此目录，不写入宿主 `app.db`。
- **Library 目录只读感知**：宿主通过 `CM_LIBRARY_ROOTS_JSON` 告知插件当前允许访问（已获 `library:read` 授权）的 Library 根路径列表；单文件上传场景下插件仅读取文件算哈希与分片上传，**绝不写入或删除 Library 内原有文件**。
- **批量写目录显式授权**：若插件声明了 `writable_dir_slots`（如 `strm_output`），管理员必须在插件授权界面显式绑定合法绝对路径后，宿主才将其注入 `CM_WRITABLE_DIRS_JSON`；未绑定时该槽位为空，插件禁止写宿主其他目录。

---

## 4. 子进程生命周期与 `.sock` 规范

### 4.1 Socket 路径硬规则

- 路径格式：`/tmp/cm-p-<sha256_prefix_8>.sock`（其中 `<sha256_prefix_8>` 为 `plugin_id` 的 SHA-256 前 8 位小写 hex）。
- **路径长度安全**：总长仅 24 字节，远低于 macOS `104` 字节与 Linux `108` 字节的 `sun_path` 上限。
- **文件系统要求**：必须位于本机/容器原生文件系统 `/tmp`（禁止放在 `<DATA_DIR>` 以防用户将其挂载在 NFS/SMB 或 macOS Docker Desktop bind mount 上导致 `bind` 失败或随机断连）。
- **权限**：子进程 `bind` 前设置文件权限为 `0600`（建议先 `umask` 或 `bind` 后立即 `chmod 0600`；推荐临时 `.sock` 先放 `0700` 的 `/tmp/cm-psock/` 目录内，既缩短路径又从父目录层彻底杜绝其他本机用户抢先 `connect` 或 symlink 劫持）。
  - 最终推荐路径：`/tmp/cm-psock/<sha256_prefix_8>.sock`（总长 26 字节，父目录 `/tmp/cm-psock` 由宿主启动时创建并校验属主为当前 UID、权限 `0700`）。

### 4.2 宿主注入的环境变量

| 变量名 | 示例 | 说明 |
|---|---|---|
| `CM_PLUGIN_ID` | `cm.pan115` | 插件 ID |
| `CM_PLUGIN_VERSION` | `1.0.0` | 当前启动版本 |
| `CM_PLUGIN_GENERATION` | `3` | 插件运行代际，供日志关联与升级切换核对 |
| `CM_PLUGIN_SOCK` | `/tmp/cm-psock/3a7f91c2.sock` | 子进程必须监听的 Unix Socket 路径 |
| `CM_PLUGIN_DATA_DIR` | `/data/plugin-data/cm.pan115` | 插件私有持久化目录（宿主预先 `create_dir_all` + `0700`） |
| `CM_LIBRARY_ROOTS_JSON` | `[{"library_id":"...","name":"Movies","roots":["/media/movies"]}]` | 获 `library:read` 授权的 Library 根路径映射（未授权时为 `[]`） |
| `CM_WRITABLE_DIRS_JSON` | `{"strm_output":["/media/strm"]}` | 管理员显式绑定并授权的可写目标目录（未授权时为 `{}`） |

> 子进程**不需要** `CM_HOST_URL` 或反向回调 Token，所有通讯均为宿主主动连接 `CM_PLUGIN_SOCK`。

### 4.3 状态机与生命周期

1. **启动（Starting）**：
   - 校验 `plugin_process_trust` 已授予当前 `(plugin_id, package_sha256, binary_sha256)`；
   - 再次校验二进制 SHA-256 与权限位（无 setuid/setgid）；
   - 确保 `/tmp/cm-psock` 为当前 UID 所有且权限 `0700`；删除可能残留的同名旧 `.sock` 文件（检查 `symlink_metadata` 为 socket 或普通残留文件时 unlink，若是意外目录则报错拒绝）；
   - 拉起子进程，按 100ms 间隔轮询 `GET <health_path>` over UDS，直到返回 HTTP `200` 且 `status == "ok"` 或超过 `startup_timeout_secs`；
   - 就绪后校验 `.sock` 实际存在且属主等于当前 UID。
2. **运行与保活（Running）**：
   - 后台监控子进程退出状态与周期性健康检查（如每 15s `GET <health_path>`，连续 3 次失败视为失活）；
   - 异常退出/失活时按指数退避自动重启（`1s -> 2s -> 4s -> 8s -> 16s`，上限 `max_restart_attempts`）；
   - 若连续重启超限，将运行状态标记为 `degraded` / 失败原因入账（`plugins.failure_reason`），停止无限重启风暴，等待管理员手动重启或修复配置。
   - 每次重启成功后立即触发一次 `GET /actions/pending` 对账，防止重启窗口丢失已完成动作。
3. **优雅停机与升级切换（Draining → Stopped）**：
   - 禁用、卸载、升级或主宿主收到 `SIGINT`/`SIGTERM` 时：
     1. 代理网关与事件投递立即关闭新准入（进行中的 302 请求与流式响应尽量完成或短超时退出）；
     2. 断开 SSE 连接并向子进程发送 `SIGTERM`；
     3. 在 `drain_timeout_secs` 窗口内等待子进程将进行中的上传任务持久化断点并退出；
     4. 超时仍未退出则发送 `SIGKILL` 并 `wait()` 回收僵尸进程；
     5. 确认进程已完全退出后删除 `.sock` 文件，**绝不在旧进程退出前释放槽位或拉起新版本**（防两个进程同时读写同一份 `DATA_DIR` SQLite 或并发旋转同一份 OAuth `refresh_token`）。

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

- `status`: `"ok"`（可接流量）| `"starting"`（初始化中）| `"draining"`（停止接收新任务）| `"degraded"`（内部部分功能异常，原因放入可选字段 `"detail"`）。

### 5.2 `POST /events`（宿主 Outbox 至少一次投递）

宿主沿用 `plugin_event_outbox` / `plugin_event_deliveries` 投递已授权事件。子进程**必须**按 `event_id` 幂等去重：只要已受理或已处理完毕，返回 `200 OK` / `202 Accepted`；暂时忙或内部错误返回 `5xx` 或 `429`，宿主按退避重试。

`transfer.completed` 请求体示例：

```json
{
  "event_id": "evt_01J...",
  "schema_version": 1,
  "event_kind": "transfer.completed",
  "occurred_at": 1766630400000,
  "library_id": "0194...",
  "media_id": "0194...",
  "relative_path": "Movies/Example (2024)/Example (2024).mkv",
  "local_path": "/media/movies/Example (2024)/Example (2024).mkv",
  "file_count": 1,
  "total_bytes": 18432910336,
  "is_strm": false
}
```

> 说明：
> - **不包含任何网盘 `fileId` 或宿主内部 `file_id`**，仅靠 `(library_id, relative_path)` 定位；
> - `local_path` 仅在插件持有 `library:read` 权限且对应 Library 处于授权范围时填充；
> - `is_strm = true` 表示已是 `.strm` 文件（如批量扫入或已替换），上传类插件通常直接忽略并返 `200` 避免循环触发。

### 5.3 动作回执机制（SSE + 启动对账 + 显式 Ack）

坚持**单向连接**：子进程只把待宿主执行的通用动作持久化在自己的 SQLite 队列里，由宿主通过 `.sock` 拉取并在宿主 SQLite 事务提交后显式 Ack。

1. **`GET /actions/stream`**（`Accept: text/event-stream`，支持 `Last-Event-ID`）：
   - 宿主为每个运行中的 `process` 插件维护一条独立长连接，断线后带退避重连；
   - 心跳注释 `: keepalive\n\n` 建议每 20s 一次；
   - 每条事件 `id: <action_id>`，`event: action`，`data: <Action JSON>`。
2. **`GET /actions/pending?limit=50`**（启动与重连后立即调用一次）：
   - 返回 `{ "items": [ <Action JSON>, ... ] }`，按生成顺序排列。
3. **`POST /actions/{action_id}/ack`**：
   - 宿主完成该动作（或判定永久拒绝/幂等已执行）并写入 `plugin_action_receipts` 后调用。
   - 请求体：`{ "outcome": "applied" | "duplicate" | "rejected", "detail": "optional reason" }`。
   - 子进程收到后将本地待确认动作标记为已交接，不再重复推送。

#### 允许的通用动作白名单（仅 2 种，均 0 网盘概念）

**① `replace_with_strm`**（需要 `command:library.replace-with-strm` 权限）

```json
{
  "action_id": "act_01J...",
  "kind": "replace_with_strm",
  "library_id": "0194...",
  "relative_path": "Movies/Example (2024)/Example (2024).mkv",
  "strm_url": "http://192.168.1.10:18765/api/v1/plugins/cm.pan115/public/play/a8f92k?sig=...",
  "delete_local": true,
  "expected_size_bytes": 18432910336
}
```

- `strm_url` 必须是合法的 `http://` 或 `https://` URL（≤ 8192 字节，无换行/控制字符），由插件完全控制域名前缀与参数。
- `expected_size_bytes` 可选；若提供，宿主在写入 `.strm` 前校验本地文件当前字节数是否一致（防上传期间文件被 **Wash-cut** 或手动替换）。

**② `library_refresh`**（需要 `command:library.refresh` 权限）

```json
{
  "action_id": "act_01J...",
  "kind": "library_refresh",
  "library_id": "0194...",
  "relative_paths": ["Movies/Example (2024)"]
}
```

- 用于插件在授权 `strm_output` 目录批量生成 `.strm` 后通知宿主增量刷新（避免每写一个文件刷一次，按目录或批次汇总）。

### 5.4 管理接口与公开接口路由约定

- 鉴权管理接口：宿主把外部 `/api/v1/plugins/{id}/endpoints/{*path}` 去除前缀后，转发为 UDS 请求 `/endpoints/{path}`（或直接保留 Manifest 声明的 `/{path}`——本规范统一约定**去除 `/api/v1/plugins/{id}/endpoints` 前缀后原样转发**，例如 `/api/v1/plugins/cm.pan115/endpoints/admin/files` → UDS `GET /admin/files`，与 `manifest.toml` 中 `path = "/admin/*"` 严格一一对应）。
- 公开播放接口：宿主把外部 `/api/v1/plugins/{id}/public/{*path}` 去除 `/api/v1/plugins/{id}/public` 前缀后原样转发（例如 `/api/v1/plugins/cm.pan115/public/play/a8f92k?sig=xxx` → UDS `GET /play/a8f92k?sig=xxx`，与 `manifest.toml` 中 `path = "/play/*"` 严格一一对应）。

---

## 6. 宿主统一流式 HTTP 反向代理网关

### 6.1 路由挂载与鉴权分层

| 外部路径 | 挂载位置（`crates/api/src/http/mod.rs`） | 鉴权 | 允许方法 | 外部 `Location` |
|---|---|---|---|---|
| `/api/v1/plugins/{id}/endpoints/{*endpoint_path}` | `admin_routes` / `member_routes`（既有登录态中间件内） | 必须登录；再按 Manifest `auth` 校验 `admin` 或 `user` | Manifest 声明的方法 | 默认禁止；仅当 `allow_external_redirect = true` 且已授权 `endpoints:external-redirect` 时放行 |
| `/api/v1/plugins/{id}/public/{*endpoint_path}` | `public_routes()`（与 `/images/proxy`、`/notifications/webhooks/wecom/{channel_id}` 并列） | 跳过宿主登录，但必须：① 插件为 `process` 且 `enabled`；② 路径匹配 Manifest 中 `auth = "public"` 条目；③ 插件持有 `endpoints:public` 授权；④ 仅允许 `GET`/`HEAD` | 仅 `GET`、`HEAD` | 仅当条目同时声明 `allow_external_redirect = true` 且已授权 `endpoints:external-redirect` 时放行 `302`/`307` |

> 既有 WASM 插件的 `endpoints.rs` 行为保持 100% 不变（仍强制登录、1 MiB 限制、禁止外部 `Location`）。

### 6.2 HTTP 头过滤策略

| 方向 | 规则 | 涉及头部 |
|---|---|---|
| **请求 → 子进程** | **强制剥离**（绝不透传） | `Cookie`、`Authorization`、`Proxy-Authorization`、`X-Api-Key`、`Host`、`Connection`、`Keep-Alive`、`Transfer-Encoding`、`Te`、`Trailer`、`Upgrade`、`X-CM-*`（防客户端伪造） |
| **请求 → 子进程** | **白名单透传** | `User-Agent`、`Range`、`If-Range`、`If-None-Match`、`If-Modified-Since`、`Accept`、`Accept-Encoding`（流式播放建议透传或置空以防压缩破坏 Range）、`Accept-Language`、`Content-Type`、`Content-Length`、`Last-Event-ID`、`Cache-Control` |
| **请求 → 子进程** | **宿主注入（仅鉴权路由）** | `X-CM-User-Id`、`X-CM-Role`、`X-CM-Request-Id`、`X-CM-Plugin-Generation` |
| **子进程 → 响应** | **强制拒绝/剥离** | `Set-Cookie`（遇到直接返 `502` 并记 `warn!`）、`Connection`、`Keep-Alive`、`Transfer-Encoding`、`Trailer`、`Upgrade`、`Proxy-Authenticate` |
| **子进程 → 响应** | **白名单回传** | `Content-Type`、`Content-Length`、`Content-Range`、`Accept-Ranges`、`ETag`、`Last-Modified`、`Cache-Control`、`Content-Disposition`、`Location`（按 6.1 校验）、`Vary`、`Retry-After` |
| **子进程 → 响应** | **安全加固默认头** | 对非 302 响应补充 `X-Content-Type-Options: nosniff` |

### 6.3 流式转发与容错规则

1. **零全包缓冲**：使用 `hyper` + `tokio::net::UnixStream` 建立 HTTP/1.1 Keep-Alive 连接池，请求体与响应体均以 `Body` Stream 方式边收边转，支持 GB 级代理视频流、`Range: bytes=...` `206 Partial Content` 与 `text/event-stream` SSE。
2. **超时策略**：
   - 连接超时 `3s`；
   - **首字节超时**（等待响应头）：管理接口 `30s`、公开播放/302 接口 `15s`；
   - **空闲读超时**（流式响应体两帧/两块之间）：`60s`（不使用固定总时长超时，以免长视频播放或长时间 SSE 被误杀）。
3. **瞬时重启容错**：对幂等的 `GET`/`HEAD` 请求，仅当遇到 `ECONNREFUSED` / `ENOENT`（子进程刚重启完成或切换中）且插件处于 `enabled` 状态时，等待 `200ms` 自动重试 `1` 次；其余错误直接返回 `502`/`503`/`504`。

---

## 7. 宿主通用原语 `replace_with_strm` 事务与并发不变量

此原语是保障“**先本地入库可播，上传完同一条媒体整理记录原地变成 `strm`**”的核心机制。

### 7.1 为什么能只留 1 条记录且不丢探测/进度

当前代码中：
- 媒体整理记录页面（`GET /api/v1/transfers`）直接查询 `library_files`（见 `crates/store/src/ledger/transfers_page.rs`），通过 `LOWER(f.display_path) LIKE '%.strm'` 判定 `is_strm`；
- 序列化单条记录时（`crates/api/src/http/library_admin/transfers.rs`），`is_strm == true` 会将 `transfer_mode` 呈现为 `"strm"`，并原样保留 `id`、`source_path`、`resolution`、`codec`、`hdr`、`duration_ms`。
- `file_details`（音字幕轨/章节/指纹/时长）、`library_file_units`、`playback_units` 均通过 `file_id` 关联。

因此，**原地更新 `library_files` 同一行的路径与版本（不删行、不新建行）**即可同时做到：
1. 媒体整理记录自始至终只有 **1 条**（`hardlink` → `strm`）；
2. 保留 `source_path`、已探测 `file_details`（免去远程 115 重新探测与限流消耗）；
3. 保留 `playback_units` 播放进度与收藏，不触发 0 文件孤儿 Media 清理；
4. 同 stem `.strm` 在删本地 `.mkv` 之前已落盘，触发 `crates/library/src/sidecar_cleanup.rs` 的同 stem 保护，**不误删** NFO / 海报 / 外挂字幕。

### 7.2 严格执行步骤（严禁持数据库锁做磁盘 IO）

1. **幂等预检（`app.db` 读）**：
   - 查 `plugin_action_receipts(plugin_id, action_id)`；若已存在 `applied`/`duplicate`/`rejected`，直接补发 Ack 退出。
2. **获取租约与路径校验（无 DB 锁）**：
   - 校验插件持有 `command:library.replace-with-strm` 且对目标 `library_id` 有范围授权；
   - 校验 `strm_url` 合法（`http`/`https`、≤ 8192 字节、无控制字符）且 `relative_path` 无穿越；
   - 调用 `state.acquire_library_work(&library_id)` 获取 `LibraryWorkLease`（遵守 ADR-0012：删库时立即取消）。
3. **查目标行与前置核验（`library.db` 读，立即释放 lease）**：
   - 通过 `(library_id, norm_path_key(full_path))` 查找 `library_files` 记录（若已是以 `.strm` 结尾且内容与 `strm_url` 等价，按幂等 `duplicate` 处理）；
   - 若行不存在或 `presence_state != 'present'` 或 `publication_state != 'published'`，返回 `rejected` 并记录原因；
   - 校验目标 `<stem>.strm` 未被其它 `file_id` 占用。
4. **磁盘观测与原子写 `.strm`（无 DB 锁）**：
   - 获取与 Transfer/Delete 一致的路径 claim（`file_delete::transfer_claim`）；
   - `observe_source` 读取旧本地文件身份（`size`、`dev`、`ino`、`mtime_ns`、`source_version`）；若传入 `expected_size_bytes` 且不一致，返回 `rejected`（文件已变更，如被 **Wash-cut** 替换）；
   - 写入同目录临时文件 `.<stem>.strm.<rand>.tmp` → `sync_all` → 原子 `rename` 为 `<stem>.strm`；
   - `observe_source` 读取新 `.strm` 的 `SourceObservation`（含内容指纹）。
5. **单事务原地更新 `library.db`（`store_write`，极小锁粒度）**：
   - 复查 `library_accepts_work(&library_id)`、Library `config_revision` 未变、`library_files.file_revision`/`source_version` 与第 3 步一致、目标 `path_key` 未被其他行占用、且无 `pending_file_deletions` 冲突；
   - **原地 `UPDATE library_files`**：
     - `path_key = norm_path_key(strm_path)`
     - `display_path = strm_path`
     - `file_revision = file_revision + 1`
     - `source_version = strm_obs.source_version`
     - `source_digest = strm_obs.content_digest`
     - `size_bytes = strm_obs.size_bytes`（注：`transfers_page.rs` 会按 `IS_STRM_EXPR` 将 STRM 的 `file_size` 输出为 `null`，不计入本地占用）
     - `mtime_ns = strm_obs.modified_ns`、`stat_known = 1`
     - **显式保留**：`file_id`、`media_id`、`root_id`、`source_path`、`transfer_mode`、`resolution`、`codec`、`hdr`、`hdr_observed`、`quality_source`、`confidence`、`filter_score`、`duration_ms`、`tracks_version`、所有海报/背板/剧照字段。
   - **同步重绑 `file_details`**（不清空、不重测）：
     - `UPDATE file_details SET source_revision = ?new_rev, source_version = ?new_src WHERE file_id = ?file_id`。
   - **保持 `library_file_units` / `library_units` / `playback_units` 不变**，调用 `reduce_library_media` 刷新视图统计（如 `strm_file_count`）。
   - 若 `delete_local = true` 且**存在活跃 `playback_sessions`** 引用该 `file_id`：同事务插入 `pending_file_deletions`（附旧 `.mkv` 的 `RequiredDeletionTarget` dev/ino/size/mtime 证据），待播放会话结束后由既有删除 worker 安全清理。
   - **失败回滚**：若 DB 事务失败，删除第 4 步新建的 `.strm` 临时结果，保留原 `.mkv` 不变。
6. **记录动作回执（`app.db` 写）**：
   - 写入 `plugin_action_receipts(plugin_id, action_id, outcome='applied', ...)`（不跨库宣称原子提交；若本步前崩溃，下次重放第 3 步会命中“已是等价 `.strm`”并安全幂等完成 `duplicate` 回执）。
7. **即时清理本地副本（无活跃播放会话且 `delete_local = true`，无 DB 锁）**：
   - 再次校验旧 `.mkv` 的 `dev/ino/size/mtime_ns` 与第 4 步观测完全一致后执行 `unlink`；
   - **硬链安全**：Transfer 默认 `hardlink` 模式，unlink Library 里的 `.mkv` 不会影响 Downloader 目录中的做种文件；
   - **Sidecar 安全**：同 stem `.strm` 已在磁盘且在 `library_files` 注册，sidecar（NFO/字幕/海报）不受影响。
8. **Ack 插件**：调用 `POST /actions/{action_id}/ack` over UDS。

> **关于 `fs_watcher` 竞态防抖**：第 4 步写 `.strm` 与第 7 步删 `.mkv` 时，`fs_watcher` 可能会收到文件事件。由于第 5 步已经把 `library_files` 原地改为 `.strm` 路径，且 `StrmGraceTracker` 追踪了当前 URL：
> - `.strm` 的 create 事件会被识别为“路径已存在且内容一致”，不会重复插入行；
> - `.mkv` 的 remove 事件在账本中已无对应 `path_key`，不会触发 `missing` 标记或 sidecar 误删。
