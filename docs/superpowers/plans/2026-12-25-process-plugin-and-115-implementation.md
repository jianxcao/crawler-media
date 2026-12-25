# 托管子进程插件与统一 115 参考插件实现计划

关联规范：[ADR-0014](../../adr/0014-process-plugin-runtime.md)、[托管子进程插件规范](../../plugins/process-plugins.md)。

本计划分为两大部分：
- **Part A（M1–M5）**：`crawler-media` 宿主改造（严格 TDD，100% 网盘无关）。
- **Part B**：基于 `pan-302` 裁剪并合并 Cookie + Open API 双驱动的首个参考插件 `cm.pan115`。

> **硬性执行约束（摘自 `AGENTS.md`）**：
> - 先写失败测试（red）再实现（green），优先跑定向测试（通过 `python3 scripts/with-build-lock.py` 包装）。
> - `crates/api` 与 `crates/store` 均为 `autotests = false`，新增顶层集成测试文件必须登记到 `api_suite_1..4.rs` 或 `store_suite_1..4.rs`（或单独写入 `[[test]]`）。
> - 生产 `.rs` 文件硬上限 800 行、函数硬上限 120 行；`unsafe` 必须附 `// SAFETY:` 注释。
> - 任何互斥锁、`LibraryWorkLease`、DB writer 锁与 reader lease 绝不跨 `.await`、磁盘 IO 或 UDS 网络调用持有。
> - 探测默认值（并发 1、间隔 500ms）保持不变。

---

## Part A：`crawler-media` 宿主实现（M1–M5）

### M1：`replace_with_strm` 原地转换原语（`crates/store` + `crates/api`）

目标：提供一个完全网盘无关的“本地文件原地切换为 `.strm`”原语，保证媒体整理记录（`GET /api/v1/transfers`）始终只有 **1 条**，保留 `file_id`、`source_path`、已探测 `file_details`、`playback_units` 进度与收藏，并在安全条件下清理本地副本。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/store/src/library_write/strm_transition.rs` | 参考 `rename/connection.rs` 与 `source/connection.rs` 实现 `LibraryConnection::transition_file_to_strm`：单事务原地 `UPDATE library_files`、重绑 `file_details`、可选写入 `pending_file_deletions`、触发 `reduce_library_media` |
| `crates/store/src/library_write/mod.rs` | 导出 `strm_transition` 相关类型与方法 |
| `crates/store/src/lib.rs` | 暴露 `Store::find_file_for_strm_transition`（读池）、`Store::has_active_playback_session`（读池）、`Store::transition_file_to_strm`（`library_write`） |
| `crates/api/src/strm_transition.rs` | 编排完整无锁 IO 流程：`LibraryWorkLease` → `transfer_claim` → 校验 `expected_size_bytes` → 临时文件原子写 `<stem>.strm` → 调用 `Store::transition_file_to_strm` → 失败清理 `.strm` → 无活跃会话时校验 `dev/ino/size/mtime_ns` 并 `unlink` 旧 `.mkv` |
| `crates/api/src/lib.rs` | 注册模块 `strm_transition` |

#### 核心 SQL 与数据语义

```sql
-- 1. 同一事务内前置校验（library_files）
SELECT file_id, library_id, media_id, root_id, path_key, display_path,
       file_revision, source_version, presence_state, publication_state
FROM library_files
WHERE library_id = ?1 AND path_key = norm_path_key(?2);

-- 2. 冲突校验：目标 .strm 路径未被其他 file_id 占用，且未处于 pending_file_deletions
SELECT EXISTS(
    SELECT 1 FROM library_files
    WHERE path_key = norm_path_key(?1) AND file_id <> ?2
);

-- 3. 原地 UPDATE（保留 file_id / source_path / transfer_mode / resolution / codec / hdr / duration_ms / tracks_version / artwork）
UPDATE library_files
SET path_key = norm_path_key(?2),
    display_path = ?3,
    file_revision = file_revision + 1,
    source_version = ?4,
    source_digest = ?5,
    size_bytes = ?6,
    mtime_ns = ?7,
    stat_known = 1
WHERE file_id = ?1 AND file_revision = ?8 AND source_version = ?9;

-- 4. 同步重绑 file_details（避免重新远程探测）
UPDATE file_details
SET source_revision = ?2, source_version = ?3
WHERE file_id = ?1;
```

> **提示**：更新 `file_details` 后需复查 `store::library_write::source::connection` 中的派生指纹逻辑；本场景 `.strm` 与原 `.mkv` 指向同一视频内容，**不得**清空 `file_details` 音轨/字幕/章节或重入队远程 probe。

#### TDD 测试用例
1. `crates/store/tests/strm_transition.rs`（登记到 `store_suite_*.rs`）：
   - 电影与剧集原地转换后：`file_id` 不变、`source_path` 与 `file_details`（音轨/字幕/章节/时长）完整保留、`playback_units` 进度与收藏不变。
   - 调用 `store.transfer_page(...)` 断言总条目数仍为 `1`，`is_strm == true`，`summary.strm_count == 1`，`summary.local_size_bytes == 0`。
   - 版本冲突（`file_revision` / `source_version` 不匹配）与目标 `.strm` 被另一 `file_id` 占用时拒绝并回滚。
   - 存在 `library_removals` 记录时拒绝（ADR-0012）。
   - `playback_sessions` 活跃时只插入 `pending_file_deletions`（附 `RequiredDeletionTarget`），不丢证据。
2. `crates/api/tests/strm_transition.rs`（登记到 `api_suite_*.rs`）：
   - 完整流程：写临时 `.mkv`（带同目录 NFO 与 `.ass` 字幕）→ Transfer 入库 → 调用 `replace_with_strm(..., delete_local = true)` → 验证 `.strm` 内容、`.mkv` 已删、NFO/字幕保留、hardlink 源（模拟 Downloader 目录）保留、`GET /api/v1/transfers` 仍为 1 条 `strm`。
   - `expected_size_bytes` 不匹配（模拟 **Wash-cut** 并发替换）时拒绝且不写 `.strm`、不删新 `.mkv`。
   - 重复调用相同等价 `strm_url` 幂等返回 `Duplicate`。
   - 活跃 `playback_sessions` 存在时保留磁盘 `.mkv` 并入队延迟删除。

---

### M2：包格式扩展、信任表与打包 CLI（`crates/plugin-package` + `crates/store` + `tools/plugin`）

目标：让 `.cmplugin` 支持 `runtime = "process"`、`[process]` 平台二进制清单、`auth = "public"` 与 `allow_external_redirect` / `streaming` 端点声明，并落库 `plugin_process_trust` 与 `plugin_action_receipts`。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/plugin-package/src/manifest.rs` | 为 `PluginManifest` 增加 `runtime: PluginRuntime`（默认 `Wasm`）、`process: Option<ProcessManifest>`；为 `EndpointManifest` 增加 `allow_external_redirect: bool`、`streaming: bool` |
| `crates/plugin-package/src/manifest_components.rs` | `EndpointManifest.auth` 支持 `"public"`（限 `GET`/`HEAD`，须含 `endpoints:public`）；`allow_external_redirect = true` 须含 `endpoints:external-redirect`；`wasm` 禁止上述两项 |
| `crates/plugin-package/src/manifest_rules.rs` | 校验 `runtime = "process"` 必须带 `[process]`、平台键白名单（`linux-amd64`/`linux-arm64`/`darwin-arm64`）、路径穿越检查、超时范围、`world = "process-plugin"` |
| `crates/plugin-package/src/archive.rs` & `package.rs` | 解包校验各二进制 SHA-256；拒绝/剥离 setuid & setgid 位；安装目录二进制强制 `chmod 0700` |
| `crates/store/src/schema/v1/app.sql` | 新增 `plugin_process_trust` 与 `plugin_action_receipts` 表（见下方 DDL） |
| `crates/store/src/plugins/process_trust.rs` | `grant_process_trust`、`revoke_process_trust`、`get_process_trust`（镜像 `ui_trust.rs`） |
| `crates/store/src/plugins/action_receipts.rs` | `get_action_receipt`、`record_action_receipt`（幂等插入） |
| `crates/store/src/plugins/mod.rs` | 导出新模块与权限常量（`endpoints:public`、`endpoints:external-redirect`、`command:library.replace-with-strm`） |
| `tools/plugin/src/{validate,pack}.rs` | `crawler-media plugin validate / pack` 支持 `process` 插件二进制哈希校验与多平台打包 |

#### 新增 SQLite 表（`crates/store/src/schema/v1/app.sql`）

```sql
CREATE TABLE plugin_process_trust(
  plugin_id TEXT NOT NULL CHECK(length(plugin_id)>0),
  package_sha256 TEXT NOT NULL CHECK(length(package_sha256)>0),
  binary_sha256 TEXT NOT NULL CHECK(length(binary_sha256)>0),
  platform TEXT NOT NULL CHECK(platform IN ('linux-amd64','linux-arm64','darwin-arm64')),
  granted_by_user_id TEXT NOT NULL CHECK(length(granted_by_user_id)>0),
  granted_at TEXT NOT NULL CHECK(length(granted_at)>0),
  revoked_at TEXT CHECK(revoked_at IS NULL OR length(revoked_at)>0),
  revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0),
  PRIMARY KEY(plugin_id, package_sha256)
);

CREATE TABLE plugin_action_receipts(
  plugin_id TEXT NOT NULL CHECK(length(plugin_id)>0),
  action_id TEXT NOT NULL CHECK(length(action_id)>0),
  action_kind TEXT NOT NULL CHECK(action_kind IN ('replace_with_strm','library_refresh')),
  library_id TEXT,
  relative_path TEXT,
  outcome TEXT NOT NULL CHECK(outcome IN ('applied','duplicate','rejected')),
  detail TEXT,
  created_at INTEGER NOT NULL CHECK(created_at>=0),
  PRIMARY KEY(plugin_id, action_id)
);
```

#### TDD 测试用例
- `crates/plugin-package/tests/process_manifest.rs`：合法/缺失 `[process]`、非法平台名、二进制路径穿越、SHA-256 不匹配、`auth = "public"` 非 GET/HEAD、缺少 `endpoints:public` / `endpoints:external-redirect` 权限、`wasm` 插件误声明 `public` 端点、归档携带 setuid 位。
- `crates/store/tests/plugin_process_trust.rs`（登记到 `store_suite_*.rs`）：信任授权/吊销/升级换摘要后失活、`plugin_action_receipts` 幂等重入。

---

### M3：子进程管理器与 UDS 客户端（`crates/api/src/plugins/process/`）

目标：实现 `process` 插件的完整生命周期托管、同 UID/GID/umask 继承、Linux 内核收紧、短路径 `/tmp/cm-psock/<hash8>.sock` 管理及 UDS HTTP/1.1 Keep-Alive 客户端。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/api/src/plugins/process/mod.rs` | `ProcessPluginManager` 对外接口：`start`、`stop`、`restart`、`status`、`uds_client`、`shutdown_all` |
| `crates/api/src/plugins/process/env.rs` | 构造最小环境白名单（继承 `PATH`/`HOME`/`TZ`/`LANG`/`TMPDIR`/代理变量）与 `CM_*` 变量；创建 `0700` `CM_PLUGIN_DATA_DIR` 与 `/tmp/cm-psock` |
| `crates/api/src/plugins/process/supervisor.rs` | 校验 `plugin_process_trust` 与磁盘二进制 SHA-256 → 清理残留 `.sock` → `Command` 启动（**禁止** `.uid()`/`.gid()`，继承宿主 UID/GID/附加组/umask）→ Linux `pre_exec` 设 `PR_SET_NO_NEW_PRIVS` + `PR_SET_PDEATHSIG(SIGTERM)` → 健康探测 → 后台监控与指数退避重启（上限 `max_restart_attempts`）→ `SIGTERM` → `drain_timeout_secs` → `SIGKILL` + `wait` + 删 `.sock` |
| `crates/api/src/plugins/process/uds_client.rs` | 基于 `tokio::net::UnixStream` + `hyper` / `hyper-util` 的 Keep-Alive HTTP/1.1 客户端（连接超时 3s、首字节超时按场景区分、流式 `Body` 无全包缓冲、幂等 `GET`/`HEAD` 遇 `ECONNREFUSED` 退避 200ms 重试 1 次） |
| `crates/api/src/plugins/process/health.rs` | 启动就绪轮询（100ms 间隔）与周期健康探测（15s，连续 3 次失败触发重启） |
| `crates/api/src/plugins/{service,lifecycle_ops,upgrade_switch,recovery}.rs` | 在 enable / disable / upgrade / uninstall / startup recovery / process shutdown 中接入 `ProcessPluginManager`；升级时必须先 drain 旧进程完全退出后再拉起新进程 |

#### OS 安全实现要点（`supervisor.rs`）
```rust
#[cfg(target_os = "linux")]
{
    use std::os::unix::process::CommandExt;
    let parent_pid = unsafe { libc::getpid() };
    // SAFETY: pre_exec 仅调用 async-signal-safe 的 libc::prctl / getppid / _exit，
    // 不分配内存、不获取锁、不访问 Rust 全局状态。
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}
```
> 若当前平台未安装 `libc` 依赖，在 `crates/api/Cargo.toml` 的 `[target.'cfg(target_os = "linux")'.dependencies]` 下按 workspace 版本声明；若仓库已有 `libc` 则直接复用。

#### TDD 测试用例
- `crates/api/tests/process_plugin_supervisor.rs`（独立 `[[test]]` 或登记，使用 Rust 编译的轻量测试 mock 子进程可执行文件，不依赖外网）：
  - 子进程 `uid`/`gid`/`umask` 与宿主测试进程完全一致。
  - 缺少 `plugin_process_trust` 或磁盘二进制被篡改（SHA-256 变更）时拒绝启动。
  - 残留同名旧 `.sock` 文件时启动前自动清理并正常 bind。
  - 模拟子进程 `SIGKILL` 崩溃 → 自动退避重启并恢复 `/health`；超过 `max_restart_attempts` 后停机并写 `failure_reason`。
  - 优雅停机（`SIGTERM`）等待 `active_jobs` 完成后退出并清理 `.sock`；超时后强制 `SIGKILL`。

---

### M4：统一流式 HTTP 反向代理、事件投递与动作消费（`crates/api`）

目标：挂载统一流式代理网关（管理接口鉴权 + 公开 302/流式接口免登录豁免），将 `transfer.completed` 投递到 `.sock`，并通过 SSE + pending 对账 + Ack 消费 `replace_with_strm` 与 `library_refresh`。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/api/src/http/plugins/process_proxy.rs` | 流式 HTTP over UDS 反向代理实现：路径前缀匹配 Manifest、请求头剥离与白名单透传、注入 `X-CM-User-Id`/`X-CM-Role`（仅鉴权路由）、响应头安全校验（禁 `Set-Cookie`、按授权校验外部 `Location`）、流式透传 `Body`（支持 `Range` 206 与 SSE） |
| `crates/api/src/http/plugins/endpoints.rs` | 入口按 `plugin.runtime` 分流：`wasm` 走原有逻辑不变；`process` 转交 `process_proxy::proxy_authenticated` |
| `crates/api/src/http/plugins/mod.rs` | 导出 `public_plugin_routes()`（注册 `/plugins/{id}/public/{*endpoint_path}`）及管理端信任/重启接口（`POST /plugins/{id}/process-trust`、`POST /plugins/{id}/process/restart`、`GET /plugins/{id}/process/status`） |
| `crates/api/src/http/mod.rs` | 在 `public_routes()` 中 merge `plugins::public_plugin_routes()` |
| `crates/api/src/plugins/events_delivery.rs` | 为 `process` 插件实现 `POST /events` over UDS 投递分支；在持有 `library:read` 且授权范围内为 `transfer.completed` 补充 `local_path` 与 `is_strm` |
| `crates/api/src/plugins/process/action_consumer.rs` | 维护每插件单条 `GET /actions/stream` SSE 任务（断线退避重连 + 重连立即调 `GET /actions/pending`）；按 `kind` 分发给 `strm_transition::replace_with_strm` 或现有 `library_refresh` 入口；写 `plugin_action_receipts` 后调用 `POST /actions/{action_id}/ack` |

#### 权限与防伪造核对表
- `/plugins/{id}/public/*` 拒绝非 `GET`/`HEAD`（返回 `405`）。
- 外部请求携带的 `X-CM-*`、`Cookie`、`Authorization`、`Proxy-Authorization` 全部剥离。
- 响应包含 `Set-Cookie` 一律返回 `502` 并记录 `warn!`。
- `Location` 指向非相对外部 URL 时，仅当路由声明 `allow_external_redirect = true` 且插件持有 `endpoints:external-redirect` 才放行 `302`/`307`。
- `action_consumer` 收到 `replace_with_strm` 时复查 `library_id` 是否在授权范围、`strm_url` 是否为合法 `http(s)` URL、以及插件当前 `lifecycle == enabled`。

#### TDD 测试用例
- `crates/api/tests/process_plugin_proxy.rs`（基于 mock `.sock` 子进程）：
  - 鉴权代理：未登录 401；普通成员调 `auth="admin"` 返回 403；管理员通过且子进程收到 `X-CM-User-Id` 但**未收到** `Cookie`/`Authorization`/伪造的 `X-CM-User-Id`。
  - 公开代理：无 Cookie 请求 `GET /api/v1/plugins/{id}/public/play/abc?sig=1` 成功透传 `User-Agent` 并原样返回外部 `302 Location`；`POST` 返回 `405`；未授予 `endpoints:public` 返回 `403`。
  - 流式代理：模拟分块输出与 `Range: bytes=100-199` 返回 `206 Partial Content`，以及持续推送的 SSE 流。
  - 安全拦截：子进程返回 `Set-Cookie` 被拦成 `502`；未获 `endpoints:external-redirect` 返回外部 `Location` 被拦成 `502`。
  - 端到端闭环：模拟 `transfer.completed` → 子进程经 `POST /events` 收到 `local_path` → 子进程推送 `replace_with_strm` → 宿主执行原地切换、写回执、发 Ack、删本地 `.mkv`、`GET /api/v1/transfers` 仅 1 条 `strm`；断线重连后通过 `/actions/pending` 补消费且幂等不重复写。

---

### M5：前端信任/授权 UI 与收尾验证（`web/`）

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `web/lib/api/plugins.ts` | 新增 `process` 运行时 DTO 字段、`grantProcessTrust`、`getProcessStatus`、`restartProcess` 及 `writable_dir_slots` 绑定接口 |
| `web/components/plugins/PluginManagerView.tsx` | 展示运行时标签（`WASM` / `子进程`）与子进程实时状态（`running` / `starting` / `draining` / `degraded`） |
| `web/components/plugins/PluginGrantReview.tsx` | 新增 `process` 插件信任确认区块（展示平台二进制 SHA-256、Reauth 确认、`endpoints:public` / `endpoints:external-redirect` / `command:library.replace-with-strm` 授权开关、以及 `strm_output` 等可写目录绑定输入） |
| `web/components/plugins/PluginDetailView.tsx` | 提供子进程状态面板与“重启插件进程”操作按钮 |

#### 收尾验证命令
```sh
# 1. Rust 格式、Clippy 与定向测试
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p plugin-package -p store -p api --show-progress=none --status-level=slow --final-status-level=fail

# 2. Web 检查与构建
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build

# 3. 文件尺寸硬限制检查
{ git ls-files 'crates/**/*.rs'; git ls-files --others --exclude-standard 'crates/**/*.rs'; } | sort -u | xargs wc -l | awk '$2=="total"{next} $2~/(\/tests\/|_tests\.rs$|\/tests\.rs$)/{if($1>3000) print "TEST>3000:",$0; next} $1>800{print "PROD>800:",$0}'
```

---

## Part B：首个参考插件 `cm.pan115`（基于 `pan-302` 裁剪与双驱动合并）

在 `crawler-media` 宿主 M1–M5 就绪后，直接复用 `~/work/fun/pan-302` 的现有 Go 代码打包出首个生产级 `process` 插件 `cm.pan115`。

### B.1 115 双驱动合并设计（单个驱动配置，Cookie + Open API 自动路由）

直接复用 `pan-302/drivers/115_mixed` 的成熟分工，收敛为**单一的 115 账号配置**（Cookie 与 Open API 凭据均为可选；同时配置时混合路由，单配时自动降级）：

| 操作 | 优先通道 | 缺失回退 | 关键实现来源（`pan-302`） |
|---|---|---|---|
| `Put`（秒传 + OSS 分片上传） | **Open API** | Cookie | `drivers/115_open/put.go`（全量 SHA1 + 前 128KB `preHash` + status `6/7/8` 二次校验 + 4MB 分片）；`drivers/115/put.go` & `upload.go`（`ec115` ECDH 加解密、动态 `appVer` + `115Browser/<appVer>` UA、status `7` 二次校验、`oss.Sequential()` 串行分片、50 分钟刷新 STS token） |
| `Link` / `ResolveLink`（302 直链） | **Open API** | Cookie | `drivers/115_open/driver.go` & `drivers/115/driver.go`（**必须透传播放客户端真实 `User-Agent`** 给 `downurl`，否则 CDN `&k=` 签名 403） |
| `List` / `Mkdirs` / `Delete` / `Rename` / `FileInfo` / `ResolvePath` / `ListRecursive` | **Cookie** | Open API | `drivers/115/driver.go`（支持 `chrome/add_path` 一次建多级目录）；`drivers/115_open/driver.go`（逐层 `CreateFolder` 并处理 `20004` 已存在复用） |
| OAuth Token 刷新 | **单锁串行** | — | `drivers/115_open/auth.go`：`refreshMu` 串行化 `NewToken()`（提前 5 分钟刷新），每次旋转新 `(access_token, refresh_token)` 后立即原子写入 `CM_PLUGIN_DATA_DIR`（防并发旋转导致 1 年期 `refresh_token` 提前作废） |

> 复用要点：`drivers/115_mixed/capability.go` 的能力并集逻辑、`LinkResolutionProvider` 溯源淘汰机制（扫码换号/重载时同步清理旧直链缓存）以及 `WriteConsistencyDelay()` 全部原样保留。

### B.2 插件守护进程目录布局（Go 单二进制 `CGO_ENABLED=0`）

在插件工程（可作为 `pan-302` 内的 `cmd/cm-pan115` 或独立仓库复用 `pan-302` 包）中新增薄适配层：

```text
cmd/cm-pan115/
├── main.go              # 读取 CM_PLUGIN_* 环境变量，创建 0600 Unix Socket 并优雅处理 SIGTERM drain
├── server.go            # 注册 /health、/events、/actions/*、/admin/*、/play/* 路由
├── action_queue.go      # SQLite 持久化动作队列（actions 表）+ SSE 广播器 + ack 清理
├── upload_worker.go     # 消费 transfer.completed：过滤规则 → 排队上传 → 入队 replace_with_strm 动作
├── bulk_strm.go         # 批量生成 STRM（复用 internal/strm）→ 写入授权 strm_output → 入队 library_refresh 动作
└── play_handler.go      # 校验短码/签名 → 查 LinkLeaseManager → 透传 User-Agent 签发 302 或代理流式 200/206
```

数据全部隔离在 `CM_PLUGIN_DATA_DIR` 下：
- `config.yaml`：插件自身配置（115 合并账号、STRM 域名前缀、默认普通 302 / 代理 302 模式、按 Library 的上传规则、目标云端目录、上传后是否删本地）
- `cache.db`：115 目录缓存（复用 `pan-302` 的 SQLite `spaceId` 共享结构）
- `tasks.db`：已收到的 `event_id` 去重表、上传任务队列表（支持重启断点恢复）、待宿主确认的 `actions` 表

### B.3 `pan-302` 全部能力到插件接口的映射

| 能力 | 插件侧路径（经宿主代理后） | 说明 |
|---|---|---|
| 健康与 Drain 状态 | `GET /health` | 返回 `status`、`version`、`active_jobs`、`drainable` |
| 115 扫码登录（Cookie & Open 二合一） | `/admin/auth/*`（经宿主 `/endpoints/admin/auth/*`） | 二维码生成、轮询、手动填 Cookie、token 状态与立即刷新 |
| 浏览云盘目录 & 文件操作 | `/admin/cloud/*` | 列目录、建目录、重命名、删除、查缓存状态 |
| STRM 配置（域名前缀 / 302 模式 / 规则） | `/admin/config/*` | **100% 插件内部维护**，宿主不感知 |
| 上传任务队列与手动补传 | `/admin/uploads/*` + SSE 进度 | 查看排队/上传中/秒传/失败、暂停/重试/取消 |
| 云盘目录批量生成 `.strm` | `/admin/strm/tasks/*` | 复用 `pan-302` 的 `tree`（导出目录树）/ `api`（递归）/ `db`（共用目录缓存）模式 + 字幕下载 + 防误删熔断；写完向宿主发 `library_refresh` 动作 |
| 自动单文件上传 | 宿主推送 `POST /events`（`transfer.completed`） | 忽略 `is_strm = true`；匹配规则后读 `local_path` 上传；完成后向宿主发 `replace_with_strm` 动作 |
| 播放入口（唯一公开路由） | `GET /play/{locator}?sig=...`（经宿主 `/public/play/...`） | 验签防盗链 → 透传客户端 `User-Agent` / `Range` → 按插件配置返回外部 `302 Location` 或代理流式 `200`/`206` |

> **安全性**：所有 `/admin/*` 均经宿主 `auth = "admin"` 鉴权；只有 `/play/*` 为 `auth = "public"`，且由插件使用独立 HMAC 签名/短码校验 `sig`（密钥存在插件自身 `CM_PLUGIN_DATA_DIR`）。

### B.4 前端 React UI 与跨平台打包

1. **前端 UI**（独立 React 19 / Vite Module Federation 项目，复用 `sdk/plugin-ui` 与 `sdk/plugin-ui-kit`）：
   - 概览 & 115 账号扫码页（Cookie + Open API 合并卡片，各自状态独立显示，配一个也能跑）；
   - 上传规则与 STRM 设置页（STRM 域名前缀、普通 302 vs 代理 302、按 Library 开启自动上传、最小文件大小、延迟上传窗口、上传后是否删除本地副本）；
   - 上传队列页（通过插件 `/admin/uploads/stream` SSE 实时显示秒传/OSS 分片进度）；
   - 云盘目录浏览与批量 STRM 任务页（选择云端目录 + 绑定的授权 `strm_output` 目标目录，一键触发并查看统计）。
2. **交叉编译与打包**：
   ```sh
   CGO_ENABLED=0 GOOS=linux  GOARCH=amd64 go build -trimpath -ldflags="-s -w" -o dist/bin/cm-pan115-linux-amd64  ./cmd/cm-pan115
   CGO_ENABLED=0 GOOS=linux  GOARCH=arm64 go build -trimpath -ldflags="-s -w" -o dist/bin/cm-pan115-linux-arm64  ./cmd/cm-pan115
   CGO_ENABLED=0 GOOS=darwin GOARCH=arm64 go build -trimpath -ldflags="-s -w" -o dist/bin/cm-pan115-darwin-arm64 ./cmd/cm-pan115
   # 写入三个二进制的 SHA-256 到 manifest.toml 后打包
   crawler-media plugin validate ./dist
   crawler-media plugin pack ./dist --output cm.pan115-1.0.0.cmplugin
   ```
   > 备注：若 `pan-302` 的 SQLite 驱动使用了 CGO（如 `go-sqlite3`），编译 `cm-pan115` 时需替换为纯 Go 驱动（如 `modernc.org/sqlite`）以实现真正的 `CGO_ENABLED=0` 零依赖静态二进制，确保 Linux musl / glibc 容器通用。

### B.5 `cm.pan115` 端到端验收清单

1. 空库安装 `cm.pan115-1.0.0.cmplugin` → 默认禁用 → 管理员 Reauth 确认二进制 SHA-256 信任 + 授予 `endpoints:public`、`endpoints:external-redirect`、`library:read`、`command:library.replace-with-strm`、`command:library.refresh` → 启用后验证子进程 `UID:GID` 与宿主一致、`/tmp/cm-psock/*.sock` 权限为 `0600`、无额外监听 TCP 端口。
2. 仅配 Cookie、仅配 Open API、同时配两者（混合路由）三种模式分别验证：目录浏览、建目录、秒传、非秒传分片上传、302 播放（核对播放客户端 UA 透传，无 403）。
3. **单记录闭环验收**：添加订阅/手动 Transfer 一部电影到本地库 → 确认 `GET /api/v1/transfers` 存在 1 条 `hardlink` 且立即可播本地文件 → 触发上传完成 → 确认 `GET /api/v1/transfers` **仍为 1 条**且已变为 `strm`、原 `source_path`/分辨率/编码/HDR/时长/音字幕轨/进度/收藏完整保留、未触发远程重新探测、本地 `.mkv` 清理后 NFO/字幕/海报与 Downloader 做种源完好。
4. 活跃本地播放期间完成上传 → 本地 `.mkv` 不会被立即删除，进入 `pending_file_deletions`，播放结束后再自动安全清理。
5. 对已有 115 云端目录执行批量生成 `.strm` → 目标目录产出 `.strm` 并通过 `library_refresh` 增量入库。
6. 禁用/卸载/宿主 `SIGTERM` 退出 → 子进程在 `drain_timeout_secs` 内退出、`.sock` 自动清理、无孤儿进程。
