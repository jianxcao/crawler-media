# 托管子进程插件与统一 115 参考插件实现计划

关联规范：[ADR-0014](../../adr/0014-process-plugin-runtime.md)、[托管子进程插件规范](../../plugins/process-plugins.md)。

本计划分为两大部分：
- **Part A（M1–M5）**：`crawler-media` 宿主改造（严格 TDD，100% 网盘无关）。
- **Part B**：基于 **纯 Rust**（以 `pan-302` 为 1:1 协议参考）实现合并 Cookie + Open API 双驱动的首个参考插件 `cm.pan115`（含独立数据库、115 每日签到与 115 生活事件）。

> **硬性执行约束（摘自 `AGENTS.md`）**：
> - 先写失败测试（red）再实现（green），优先跑定向测试（通过 `python3 scripts/with-build-lock.py` 包装）。
> - `crates/api` 与 `crates/store` 均为 `autotests = false`，新增顶层集成测试文件必须登记到 `api_suite_1..4.rs` 或 `store_suite_1..4.rs`（或单独写入 `[[test]]`）。
> - 生产 `.rs` 文件硬上限 800 行、函数硬上限 120 行；`unsafe` 必须附 `// SAFETY:` 注释。
> - 任何互斥锁、`LibraryWorkLease`、DB writer 锁与 reader lease 绝不跨 `.await`、磁盘 IO 或 UDS 网络调用持有。
> - 探测默认值（并发 1、间隔 500ms）保持不变。

---

## Part A：`crawler-media` 宿主实现（M1–M5）

### M1：`replace_with_strm` 原地转换原语与安全延迟删除（`crates/store` + `crates/api`）

目标：提供一个完全网盘无关的“本地文件原地切换为 `.strm`”原语，支持多根 Library `root_id` 消歧，保证媒体整理记录（`GET /api/v1/transfers`）始终只有 **1 条**，完整保留 `file_id`、`source_path`、已探测 `file_details` 以及 `playback_units` 续播位置与收藏，并支持在活跃本地播放结束后安全清理旧 `.mkv`。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/store/src/schema/v1/library.sql` | 为 `pending_file_deletions` 增加可选列 `wait_for_playback_file_id TEXT`（用于脱账本地副本等待指定 `file_id` 的活跃 `play_method='local'` 会话结束后删除） |
| `crates/store/src/pending_file_deletions.rs`（或对应模块） | 透传并持久化 `wait_for_playback_file_id` 字段 |
| `crates/store/src/library_write/strm_transition.rs` | 参考 `rename/connection.rs` 与 `source/connection.rs` 实现 `LibraryConnection::transition_file_to_strm`：单事务原地 `UPDATE library_files`、重绑 `file_details`、**重绑 `playback_units` 续播版本**、可选写入 `pending_file_deletions`（`file_id = NULL`, `wait_for_playback_file_id = ?file_id` + `RequiredDeletionTarget`）、触发 `reduce_library_media` |
| `crates/store/src/library_write/mod.rs` | 导出 `strm_transition` 相关类型与方法 |
| `crates/store/src/lib.rs` | 暴露 `Store::find_file_for_strm_transition`（读池，支持 `root_id` 消歧）、`Store::has_active_local_playback_session`（读池）、`Store::transition_file_to_strm`（`library_write`） |
| `crates/api/src/http/file_delete.rs` | 当 `entry.wait_for_playback_file_id` 非空时：先查询 `playback_sessions` 是否仍存在 `play_method = 'local'` 且 `file_id` 匹配的活跃会话；若仍活跃则延后重试（不放弃）；会话结束后再核对 `RequiredDeletionTarget`（`dev/ino/size/mtime_ns`）并 `unlink` |
| `crates/api/src/strm_transition.rs` | 编排完整无锁 IO 流程：`LibraryWorkLease` → `root_id` 消歧 → `transfer_claim` → 校验 `expected_size_bytes` → 临时文件原子写 `<stem>.strm` → 调用 `Store::transition_file_to_strm` → 失败清理 `.strm` → 无活跃会话时校验 `dev/ino/size/mtime_ns` 并 `unlink` 旧 `.mkv` |
| `crates/api/src/lib.rs` | 注册模块 `strm_transition` |

#### 核心 SQL 与数据语义

```sql
-- 1. 同一事务内前置校验（library_files，按 root_id 解析后的 full_path 查找）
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

-- 5. 同步重绑 playback_units 续播版本（防止续播位置与音字幕选择失效）
UPDATE playback_units
SET resume_file_revision = ?2, resume_source_version = ?3
WHERE resume_file_id = ?1
  AND resume_file_revision = ?4
  AND resume_source_version = ?5;
```

> **提示**：本场景 `.strm` 与原 `.mkv` 指向同一视频内容，**不得**清空 `file_details` 音轨/字幕/章节或重入队远程 probe。

#### TDD 测试用例
1. `crates/store/tests/strm_transition.rs`（登记到 `store_suite_*.rs`）：
   - 电影与剧集原地转换后：`file_id` 不变、`source_path` 与 `file_details`（音轨/字幕/章节/时长）完整保留。
   - **`playback_units` 续播保留**：转换前写入带 `resume_file_id`/`resume_file_revision`/`resume_source_version`/`position_ms` 的续播记录；转换后断言版本号已同步更新，续播读取正常命中。
   - 调用 `store.transfer_page(...)` 断言总条目数仍为 `1`，`is_strm == true`，`summary.strm_count == 1`，`summary.local_size_bytes == 0`。
   - 多根 Library 指定 `root_id` 精确匹配；未指定 `root_id` 时返回 `ambiguous_root`。
   - 版本冲突与目标 `.strm` 被另一 `file_id` 占用时拒绝并回滚；存在 `library_removals` 时拒绝（ADR-0012）。
   - `playback_sessions` 活跃时插入 `pending_file_deletions`（`file_id = NULL`, `wait_for_playback_file_id = ?file_id`, 附 `RequiredDeletionTarget`）。
2. `crates/api/tests/strm_transition.rs`（登记到 `api_suite_*.rs`）：
   - 完整流程：写临时 `.mkv`（带同目录 NFO 与 `.ass` 字幕）→ Transfer 入库 → 调用 `replace_with_strm(..., delete_local = true)` → 验证 `.strm` 内容、`.mkv` 已删、NFO/字幕保留、hardlink 源保留、`GET /api/v1/transfers` 仍为 1 条 `strm`。
   - `expected_size_bytes` 不匹配（模拟 **Wash-cut** 并发替换）时拒绝且不写 `.strm`、不删新 `.mkv`。
   - 重复调用等价 `strm_url` 幂等返回 `Duplicate`。
   - **活跃播放延迟清理闭环**：播放会话活跃期间保留 `.mkv` 且 `retry_queued_deletions` 不删、不放弃；关闭播放会话后再次重试成功 `unlink` 旧 `.mkv`；若期间文件被替换导致 inode 不匹配则安全放弃。

---

### M2：包格式扩展、按平台分包、信任表与打包 CLI（`crates/plugin-package` + `crates/store` + `tools/plugin`）

目标：让 `.cmplugin` 支持 `runtime = "process"`、`[process]` 平台二进制清单、`[[components.events]]` 事件订阅、`auth = "public"` 与 `allow_external_redirect` / `streaming` 端点声明，支持按平台拆包与流式解包校验，并落库 `plugin_process_trust` 与 `plugin_action_receipts`。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/plugin-package/src/manifest.rs` | 为 `PluginManifest` 增加 `runtime: PluginRuntime`（默认 `Wasm`）、`process: Option<ProcessManifest>`；为 `ComponentManifest` 增加 `events: Vec<EventSubscriptionManifest>`；为 `EndpointManifest` 增加 `allow_external_redirect: bool`、`streaming: bool` |
| `crates/plugin-package/src/manifest_components.rs` | `EndpointManifest.auth` 支持 `"public"`（限 `GET`/`HEAD`，须含 `endpoints:public`）；`allow_external_redirect = true` 须含 `endpoints:external-redirect`；`wasm` 禁止上述两项；`process` 校验 `[[components.events]]` 对应单权限 `events:<kind>` |
| `crates/plugin-package/src/manifest_rules.rs` | 校验 `runtime = "process"` 必须带 `[process]`、平台键白名单（`linux-amd64`/`linux-arm64`/`darwin-arm64`）、路径穿越检查、超时范围、`world = "process-plugin"` |
| `crates/plugin-package/src/archive.rs` & `package.rs` | 对 `process` 包改为**流式落盘到临时文件并边写边算 SHA-256**（避免整包读入 `Vec<u8>` 造成内存尖峰）；校验各二进制 SHA-256；拒绝/剥离 setuid & setgid 位；安装目录二进制强制 `chmod 0700` |
| `crates/api/src/plugins/repositories_catalog.rs` | 扩展统一仓库索引 `registry/index.json` 的可选 `platforms` 映射，宿主按当前 OS/Arch 自动选择单平台包并无缝复用既有 `update_available` / 升级 / 回滚；对 `process` 包将 `MAX_PACKAGE_BYTES` 从 `16 MiB` 放宽至 `64 MiB`（`wasm` 包保持 `16 MiB`） |
| `crates/store/src/schema/v1/app.sql` | 新增 `plugin_process_trust` 与 `plugin_action_receipts` 表（见下方 DDL） |
| `crates/store/src/plugins/process_trust.rs` | `grant_process_trust`、`revoke_process_trust`、`get_process_trust`（镜像 `ui_trust.rs`） |
| `crates/store/src/plugins/action_receipts.rs` | `get_action_receipt`、`record_action_receipt`（幂等插入） |
| `crates/store/src/plugins/mod.rs` | 导出新模块与权限常量（`endpoints:public`、`endpoints:external-redirect`、`command:library.replace-with-strm`） |
| `sdk/crawler-process-plugin-sdk/` & `sdk/process-fixture/` | 新增配套原生 Rust SDK（与 `sdk/crawler-plugin-sdk` 并列；WASM fixtures 继续以 `--target wasm32-wasip2` 构建，原生 SDK 与 `process-fixture` 按宿主机/目标原生三元组构建），封装 `CM_PLUGIN_*`、`tokio::net::UnixListener::bind` 创建 `0600` `.sock`、`axum::serve`、`--listen 127.0.0.1:PORT` 独立运行调试回退、`SIGTERM` drain、`/health`、`/events`、SSE `/actions/stream` + `pending` + `ack` 与 `X-CM-*` 提取器 |
| `tools/plugin/src/{validate,pack,scaffold,scaffold_templates}.rs` | `crawler-media plugin validate / pack` 支持 `process` 插件二进制哈希校验、按平台拆包（`--platform linux-amd64` 等）与可选 fat 包打包；`scaffold` 支持可选 `--runtime process` 模板（基于 `crawler-process-plugin-sdk`） |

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
  root_id TEXT,
  relative_path TEXT,
  outcome TEXT NOT NULL CHECK(outcome IN ('applied','duplicate','rejected')),
  detail TEXT,
  created_at INTEGER NOT NULL CHECK(created_at>=0),
  PRIMARY KEY(plugin_id, action_id)
);
```

#### TDD 测试用例
- `crates/plugin-package/tests/process_manifest.rs`：合法/缺失 `[process]`、非法平台名、二进制路径穿越、SHA-256 不匹配、`[[components.events]]` 缺少 `events:*` 单权限（验证不要求 `hooks:*`）、`auth = "public"` 非 GET/HEAD、缺少 `endpoints:public` / `endpoints:external-redirect` 权限、`wasm` 插件误声明 `public` 端点、归档携带 setuid 位、流式大包校验。
- `crates/store/tests/plugin_process_trust.rs`（登记到 `store_suite_*.rs`）：信任授权/吊销/升级换摘要后失活、`plugin_action_receipts` 幂等重入。

---

### M3：子进程管理器、日志管线与 UDS 客户端（`crates/api/src/plugins/process/`）

目标：实现 `process` 插件的完整生命周期托管、同 UID/GID/umask 继承、Linux 内核收紧、多实例隔离的 `/tmp/cm-psock/<hash12>.sock` 管理、`stdout`/`stderr` 异步轮转日志（防 64KB 管道死锁）、只读实例禁启保护与动态配置更新。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/api/src/plugins/process/mod.rs` | `ProcessPluginManager` 对外接口：`start`、`stop`、`restart`、`status`、`read_logs`、`uds_client`、`notify_libraries_updated`、`shutdown_all` |
| `crates/api/src/plugins/process/env.rs` | 构造最小环境白名单（继承 `PATH`/`HOME`/`TZ`/`LANG`/`TMPDIR`/代理变量）与 `CM_*` 变量；计算多实例隔离的 `/tmp/cm-psock/<hash12(canonical_data_dir + "\0" + plugin_id)>.sock`；创建 `0700` `CM_PLUGIN_DATA_DIR` 与 `/tmp/cm-psock` |
| `crates/api/src/plugins/process/log_pipe.rs` | 异步排空子进程 `stdout`/`stderr`（单行上限 16 KiB 防 OOM），写入轮转日志 `<LOG_DIR>/plugins/<plugin_id>.log`（10 MiB × 3 备份），提供 `tail` 读取接口 |
| `crates/api/src/plugins/process/supervisor.rs` | 检查 `instance_writable == true`（只读实例严禁启动）→ 校验 `plugin_process_trust` 与磁盘二进制 SHA-256 → 清理残留 `.sock` → `Command` 启动（**禁止** `.uid()`/`.gid()`，继承宿主 UID/GID/附加组/umask）→ Linux `pre_exec` 设 `PR_SET_NO_NEW_PRIVS` + `PR_SET_PDEATHSIG(SIGTERM)` → 挂接 `log_pipe` → 健康探测 → 后台监控与指数退避重启 → `SIGTERM` → `drain_timeout_secs` → `SIGKILL` + `wait` + 删 `.sock` |
| `crates/api/src/plugins/process/uds_client.rs` | 基于 `tokio::net::UnixStream` + `hyper` / `hyper-util` 的 Keep-Alive HTTP/1.1 客户端（连接超时 3s、首字节超时按场景区分、流式 `Body` 无全包缓冲、幂等 `GET`/`HEAD` 遇 `ECONNREFUSED` 退避 200ms 重试 1 次） |
| `crates/api/src/plugins/process/health.rs` | 启动就绪轮询（100ms 间隔）与周期健康探测（15s，连续 3 次失败触发重启） |
| `crates/api/src/plugins/{service,lifecycle_ops,upgrade_switch,recovery,state_reset_ops}.rs` | 接入 `ProcessPluginManager`；升级必须先 drain 旧进程完全退出再启新进程；**`uninstall(purge_data=true)` / `state-reset` 必须先确认子进程已完全 `wait()` 回收再清理 `CM_PLUGIN_DATA_DIR`**；`writable_dir_slots` 授权变更自动触发优雅重启；Library 根变更推送 `host.libraries.updated` |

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
- `crates/api/tests/process_plugin_supervisor.rs`（使用编译的轻量 mock 子进程）：
  - 子进程 `uid`/`gid`/`umask` 与宿主测试进程完全一致。
  - 两个不同 `DATA_DIR` 的宿主实例加载同名插件，生成互不冲突的 `.sock` 路径。
  - `instance_writable == false` 时拒绝启动子进程。
  - 缺少 `plugin_process_trust` 或磁盘二进制被篡改（SHA-256 变更）时拒绝启动。
  - 子进程狂吐 > 1 MiB `stdout`/`stderr` 不发生 64KB 管道死锁，且日志正常落盘并支持 `tail` 读取。
  - 模拟子进程 `SIGKILL` 崩溃 → 自动退避重启并恢复 `/health`；超限后停机并写 `failure_reason`。
  - 优雅停机等待 `active_jobs` 完成后退出并清理 `.sock`；`uninstall`/`state-reset` 严格在进程回收后删数据目录。

---

### M4：统一流式 HTTP 反向代理、事件投递与动作消费（`crates/api`）

目标：修正路由挂载与静态 1 MiB Body 上限，挂载统一流式代理网关（管理接口鉴权 + 公开 302/流式接口免登录豁免），更新 Outbox fanout 支持 `[[components.events]]`，并通过 SSE + pending 对账 + Ack 消费 `replace_with_strm` 与 `library_refresh`。

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `crates/api/src/http/plugins/process_proxy.rs` | 流式 HTTP over UDS 反向代理实现：路径前缀匹配 Manifest、请求头剥离与白名单透传、注入 `X-CM-User-Id`/`X-CM-Role`（仅鉴权路由）、响应头安全校验（禁 `Set-Cookie`、按授权校验外部 `Location`）、流式透传 `Body`（支持 `Range` 206 与 SSE） |
| `crates/api/src/http/plugins/endpoints.rs` | 入口按 `plugin.runtime` 分流：`wasm` 分支在 handler 内继续强制 `1 MiB` 请求/响应上限及禁止外部 `Location`；`process` 分支转交 `process_proxy::proxy_authenticated`（按 Manifest `auth` 校验 `admin` 或 `user`） |
| `crates/api/src/http/plugins/mod.rs` | 将 `/plugins/{id}/endpoints/{*endpoint_path}` 拆为 `authenticated_plugin_endpoint_routes()`（**移除路由级静态 1 MiB `DefaultBodyLimit`**）；导出 `public_plugin_routes()`（`/plugins/{id}/public/{*endpoint_path}`）与管理端接口（`POST /plugins/{id}/process-trust`、`POST /plugins/{id}/process/restart`、`GET /plugins/{id}/process/status`、`GET /plugins/{id}/process/logs`） |
| `crates/api/src/http/routes/mod.rs` & `crates/api/src/http/mod.rs` | 在 `auth::authenticate` 之内、`require_admin` 之外挂载 `authenticated_plugin_endpoint_routes()`（确保 `auth="user"` 可达且 `auth="admin"` 在 handler 内拦截）；在 `public_routes()` 中 merge `plugins::public_plugin_routes()` |
| `crates/api/src/plugins/events.rs` & `events_delivery.rs` | 更新 fanout 订阅发现逻辑：扫描 `process` 插件的 `[[components.events]]`（仅要求 `events:<kind>` 单权限，不依赖 `HOOK_WORLD` / `hooks:<kind>`）；实现 `POST /events` over UDS 投递分支；持有 `library:read` 且授权范围内为 `transfer.completed` 补充 **`root_id`**、`local_path` 与 `is_strm` |
| `crates/api/src/plugins/process/action_consumer.rs` | 维护每插件单条 `GET /actions/stream` SSE 任务（断线退避重连 + 重连立即调 `GET /actions/pending`）；按 `kind` 分发给 `strm_transition::replace_with_strm`（传 `root_id`）或现有 `library_refresh` 入口；写 `plugin_action_receipts` 后调用 `POST /actions/{action_id}/ack` |

#### TDD 测试用例
- `crates/api/tests/process_plugin_proxy.rs`（基于 mock `.sock` 子进程）：
  - 鉴权代理：未登录 401；普通成员调 `auth="admin"` 返回 403、调 `auth="user"` 返回 200；管理员通过且子进程收到 `X-CM-User-Id` 但未收到 `Cookie`/`Authorization`/伪造的 `X-CM-User-Id`；大请求体（> 2 MiB）可正常流式透传到 `process` 插件，而 `wasm` 插件仍拒绝 > 1 MiB。
  - 公开代理：无 Cookie 请求 `GET /api/v1/plugins/{id}/public/play/abc?sig=1` 透传 `User-Agent` 并原样返回外部 `302 Location`；`POST` 返回 `405`；未授予 `endpoints:public` 返回 `403`。
  - 流式代理：分块输出与 `Range: bytes=100-199` 返回 `206 Partial Content` 以及持续 SSE 流。
  - 安全拦截：子进程返回 `Set-Cookie` 被拦成 `502`；未获 `endpoints:external-redirect` 返回外部 `Location` 被拦成 `502`。
  - Outbox & 端到端闭环：验证 `[[components.events]]` 无需 `hooks:*` 即可收到 `transfer.completed`（含 `root_id` + `local_path`）→ 推送 `replace_with_strm` → 原地切换、重绑续播、写回执、发 Ack、删本地 `.mkv`、`GET /api/v1/transfers` 仅 1 条 `strm`；断线重连后通过 `/actions/pending` 幂等补消费。

---

### M5：前端信任/授权 UI 与收尾验证（`web/`）

#### 新增/修改文件
| 文件 | 职责 |
|---|---|
| `web/lib/api/plugins.ts` | 新增 `process` 运行时 DTO 字段、`grantProcessTrust`、`getProcessStatus`、`restartProcess`、`getProcessLogs` 及 `writable_dir_slots` 绑定接口 |
| `web/components/plugins/PluginManagerView.tsx` | 展示运行时标签（`WASM` / `子进程`）与子进程实时状态 |
| `web/components/plugins/PluginGrantReview.tsx` | 新增 `process` 插件信任确认区块（展示二进制 SHA-256、Reauth 确认、`endpoints:public` / `endpoints:external-redirect` / `command:library.replace-with-strm` / `command:library.refresh` 授权开关，以及 `strm_output` 等可写目录绑定，明确说明可绑专用目录或 Library 根路径） |
| `web/components/plugins/PluginDetailView.tsx` | 提供子进程状态面板、“重启插件进程”按钮与日志尾部查看器 |

#### 收尾验证命令
```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p plugin-package -p store -p api --show-progress=none --status-level=slow --final-status-level=fail

python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build

{ git ls-files 'crates/**/*.rs'; git ls-files --others --exclude-standard 'crates/**/*.rs'; } | sort -u | xargs wc -l | awk '$2=="total"{next} $2~/(\/tests\/|_tests\.rs$|\/tests\.rs$)/{if($1>3000) print "TEST>3000:",$0; next} $1>800{print "PROD>800:",$0}'
```

---

## Part B：首个参考插件 `cm.pan115`（纯 Rust 实现，以 `pan-302` 为协议参考）

在 `crawler-media` 宿主 M1–M5 与 `sdk/crawler-process-plugin-sdk` 就绪后，新建独立的纯 Rust 插件工程 `cm.pan115`（建议置于 `crawler-media-plugins/plugins/cm.pan115` 或独立 Rust 仓库，最终统一发布到同一个官方索引 `crawler-media-plugins/registry/index.json`，与 `cm.checkin` / `cm.boost` 共用同一插件市场，用户无需配置第二套仓库源），以 `~/work/fun/pan-302` 为 1:1 协议参考完成移植。

### B.1 115 统一驱动设计（单个驱动配置，含上传 / 302 / 目录 / 签到 / 生活事件）

沿用 `pan-302/drivers/115_mixed` 的成熟分工，收敛为**单一的 115 账号配置**（Cookie 与 Open API 凭据均为可选；同时配置时混合路由，单配时自动降级）：

| 能力 | 优先通道 | 缺失回退 | 协议参考来源（`pan-302`） |
|---|---|---|---|
| `Put`（秒传 + OSS 分片上传） | **Open API** | Cookie | `drivers/115_open/put.go`（全量 SHA1 + 前 128KB `preHash` + status `6/7/8` 二次校验 + 4MB 分片）；`drivers/115/put.go` & `upload.go`（`ec115` ECDH 加解密、动态 `appVer` + `115Browser/<appVer>` UA、status `7` 二次校验、`oss.Sequential()` 串行分片、50 分钟刷新 STS token） |
| `Link` / `ResolveLink`（302 直链） | **Open API** | Cookie | `drivers/115_open/driver.go` & `drivers/115/driver.go`（**必须透传播放客户端真实 `User-Agent`** 给 `downurl`，否则 CDN `&k=` 签名 403） |
| `List` / `Mkdirs` / `Delete` / `Rename` / `FileInfo` / `ResolvePath` / `ListRecursive` | **Cookie** | Open API | `drivers/115/driver.go`（支持 `chrome/add_path` 一次建多级目录）；`drivers/115_open/driver.go`（逐层 `CreateFolder` 并处理 `20004` 已存在复用） |
| **每日积分签到（Check-in）** | **Cookie 专属**（需移动端/Android/TV Cookie） | 无（仅配 Open API 时明确降级提示补充移动端 Cookie） | `drivers/115/checkin.go`：`LoginCheck()` 确保获取 `UserID` → `sha1(<userID>-Points_Sign@#115-<unixSec>)` 调 `https://proapi.115.com/android/2.0/user/points_sign`；支持每日定时签到（可配小时 + 随机抖动）与手动立即签到，结果写入独立 DB |
| **生活事件（Life Events）** | **Cookie 专属** | 无（仅配 Open API 时明确降级提示补充 Cookie） | `drivers/115/life_events.go` & `life_event_store.go`：开启 `life.115.com`（`life.115.com/api/1.0/{app}/1.0/calendar/setoption`）+ 分页拉取 `webapi.115.com/behavior/detail` / `proapi.115.com/{app}/behavior/detail`；捕获上传(`2`)、移动(`6`)、转存(`14`)、复制目录/文件(`18`/`23`)、重命名目录/文件(`20`/`24`)、删除(`22`) 等变更，驱动目录缓存与授权目录 `.strm` 增量同步并向宿主发 `library_refresh` |
| OAuth Token 刷新 | **单锁串行** | — | `drivers/115_open/auth.go`：使用 `tokio::sync::Mutex` 串行化 `refresh_token` 轮换（提前 5 分钟刷新），旋转后立即原子持久化至 `CM_PLUGIN_DATA_DIR`（防并发旋转作废 1 年期 `refresh_token`） |

> 复用语义：保留 `drivers/115_mixed/capability.go` 的能力并集、`LinkResolutionProvider` 溯源淘汰机制（扫码换号/重载时同步清理旧直链缓存）以及 `WriteConsistencyDelay()`。

### B.2 纯 Rust 技术栈、模块布局与**完全独立的 SQLite 数据库**

核心依赖（Rust edition 2024，零 CGO / 零系统动态库依赖）：
- 宿主协议层：`crawler-process-plugin-sdk`（基于 `axum` + `tokio` `UnixListener`；无 `CM_PLUGIN_SOCK` 时支持 `--listen 127.0.0.1:PORT` 独立运行）
- 网络与流式传输：`reqwest`（`rustls-tls`、无 OpenSSL 依赖、支持流式上传与代理流式响应）
- 独立数据库：`rusqlite`（`bundled` 特性静态编译 SQLite，与宿主零共享表）
- 加密与协议解析：`sha1`、`md-5`、`hmac`、`aes`、`p224`（或按 `115driver/pkg/crypto/ec115` 源码核实的对应曲线与 KDF 参数）、`quick-xml`（OSS XML 初始化/合并分片响应）、`tokio-util`

```text
cm-pan115/
├── Cargo.toml
├── src/
│   ├── main.rs                 # 通过 crawler-process-plugin-sdk 启动 UDS(0600) 或 --listen 独立 TCP，支持优雅 drain
│   ├── config.rs               # CM_PLUGIN_DATA_DIR/config.yaml 原子读写与热重载
│   ├── store/
│   │   ├── catalog_db.rs       # pan115_catalog.db：独立 115 目录树缓存与快查
│   │   └── state_db.rs         # pan115_state.db：event 去重 / 上传队列与断点 / actions / 签到历史 / 生活事件游标与日志
│   ├── driver/
│   │   ├── unified.rs          # Cookie + Open API 混合路由、能力并集与单驱降级
│   │   ├── open_api.rs         # OAuth PKCE 扫码、Mutex 旋转锁、128KB preHash + 6/7/8 校验、downurl
│   │   ├── oss.rs              # 阿里云 OSS V1 HMAC-SHA1 签名、PutObject、4 MiB sequential Multipart、50min STS 刷新、x-oss-callback 解析
│   │   └── cookie/
│   │       ├── ec115.rs        # ec115 ECDH/AES 加解密与 token（附与 pan-302 对齐的 Golden 向量测试）
│   │       ├── appver.rs       # 动态 appVer 与 115Browser/<appVer> UA 校验/刷新
│   │       ├── upload.rs       # /4.0/initupload.php + status 7 二次校验
│   │       ├── dirs.rs         # chrome/add_path、分页 List、ExportDir UTF-16 目录树解析
│   │       ├── qrcode.rs       # Cookie 扫码登录
│   │       ├── checkin.rs      # points_sign 每日积分签到
│   │       └── life_events.rs  # calendar/setoption + behavior/detail 分页拉取与非标 JSON 容错解码
│   ├── workers/
│   │   ├── upload.rs           # 消费 transfer.completed（含 root_id）→ 读盘零拷贝上传 → 入队 replace_with_strm
│   │   ├── bulk_strm.rs        # tree/api/db 三模式批量生成 .strm + 字幕下载 + 防误删熔断 → 入队 library_refresh
│   │   ├── checkin.rs          # 定时签到（小时 + 随机抖动）与手动触发
│   │   └── life_events.rs      # 周期轮询 → 增量更新目录缓存与 .strm → 入队 library_refresh
│   └── http/
│       ├── admin.rs            # /admin/* 全量管理 API（扫码/目录/配置/上传 SSE/STRM/签到/生活事件）
│       └── play.rs             # /play/* 公开入口（HMAC sig 校验、LinkLeaseManager 缓存、UA 透传 302 或流式 200/206）
└── tests/fixtures/             # 从 pan-302 导出校验的 Golden 向量（ec115 / upload token / OSS 签名与 callback / points_sign / UTF-16 目录树 / 非标 JSON）
```

**完全独立的数据库与配置文件（全部位于 `CM_PLUGIN_DATA_DIR`）**：
- `config.yaml`：115 合并账号配置（Cookie / Open API）、STRM 域名前缀、默认普通 302 / 代理 302 模式、按 Library 的上传规则、签到时间配置、生活事件开关与间隔、目标云端目录、上传后是否删本地；
- `pan115_catalog.db`：独立的 115 云端目录缓存 SQLite 库（支持万级目录快查与 `syncType=3` 秒级生成 `.strm`）；
- `pan115_state.db`：独立的插件业务状态 SQLite 库（`event_id` 去重表、上传任务队列与断点表、待宿主 Ack 的 `actions` 表、**签到执行历史表**、**生活事件游标与事件明细表**）。

> `pan115_catalog.db` 与 `pan115_state.db` 均完全由 `cm.pan115` 自身拥有和迁移，`crawler-media` 宿主不读取、不建表、不感知其 schema。

### B.3 `pan-302` 全部能力到插件接口的映射

| 能力 | 插件侧路径（经宿主代理后） | 说明 |
|---|---|---|
| 健康与 Drain 状态 | `GET /health` | 返回 `status`、`version`、`active_jobs`、`drainable` |
| 115 扫码登录（Cookie & Open 二合一） | `/admin/auth/*` | 二维码生成、轮询、手动填 Cookie（含移动端 Cookie 提示）、token 状态与立即刷新 |
| 浏览云盘目录 & 文件操作 | `/admin/cloud/*` | 列目录、建目录、重命名、删除、查目录缓存状态 |
| **115 每日签到** | `/admin/checkin/*` | 查询今日状态、配置定时小时/开关、手动立即签到、查询签到历史 |
| **115 生活事件** | `/admin/life-events/*` | 开关（调用 `setoption`）、配置轮询间隔、手动立即拉取、查看游标/事件明细与增量同步统计；变更落盘 `.strm` 后向宿主发 `library_refresh` |
| STRM 配置（域名前缀 / 302 模式 / 规则） | `/admin/config/*` | **100% 插件内部维护**，宿主不感知 |
| 上传任务队列与手动补传 | `/admin/uploads/*` + SSE 进度 | 查看排队/上传中/秒传/失败、暂停/重试/取消 |
| 云盘目录批量生成 `.strm` | `/admin/strm/tasks/*` | 复刻 `pan-302` 的 `tree` / `api` / `db` 模式 + 字幕下载 + 防误删熔断；写完向宿主发 `library_refresh` 动作 |
| 自动单文件上传 | 宿主推送 `POST /events`（`transfer.completed` / `host.libraries.updated`） | 忽略 `is_strm = true`；匹配规则后读 `local_path` 上传；完成后向宿主发 `replace_with_strm` 动作（带 `root_id`） |
| 播放入口（唯一公开路由） | `GET /play/{locator}?sig=...`（经宿主 `/public/play/...`） | 验签防盗链 → 透传客户端 `User-Agent` / `Range` → 按插件配置返回外部 `302 Location` 或代理流式 `200`/`206` |

> **安全性**：所有 `/admin/*` 均经宿主 `auth = "admin"` 鉴权；只有 `/play/*` 为 `auth = "public"`，且由插件使用独立 HMAC 签名/短码校验 `sig`。

### B.4 前端 React UI 与纯 Rust 静态交叉编译打包

1. **前端 UI**（独立 React 19 / Vite Module Federation 项目，复用 `sdk/plugin-ui` 与 `sdk/plugin-ui-kit`）：
   - 概览 & 115 账号扫码页（Cookie + Open API 合并卡片，各自状态独立显示，单配也能跑）；
   - 上传规则 & STRM 设置页（STRM 域名前缀、普通 302 vs 代理 302、按 Library 开启自动上传、最小体积、延迟上传窗口、上传后是否删本地）；
   - 上传队列页（通过 `/admin/uploads/stream` SSE 实时显示秒传/OSS 分片进度）；
   - 云盘目录浏览与批量 `.strm` 任务页（支持选专用输出目录或已授权的 Library 根路径）；
   - **签到与生活事件页**（每日签到开关/时间/手动签到/历史记录；生活事件开关/轮询间隔/事件流水/手动触发增量同步；仅配 Open API 时清晰展示能力降级提示）。
2. **纯 Rust 静态交叉编译与按平台分包**（`opt-level = "s"`、`lto = true`、`strip = true`，Linux `musl` 零 glibc/libsqlite3 依赖，每包压缩后约 `3~5 MiB`）：
   ```sh
   cargo build --release --target x86_64-unknown-linux-musl
   cargo build --release --target aarch64-unknown-linux-musl
   cargo build --release --target aarch64-apple-darwin

   # 分别拷贝到 dist-<platform>/bin/ 并写入 SHA-256 到各目录 manifest.toml
   crawler-media plugin validate ./dist-linux-amd64  && crawler-media plugin pack ./dist-linux-amd64  --output cm.pan115-1.0.0-linux-amd64.cmplugin
   crawler-media plugin validate ./dist-linux-arm64  && crawler-media plugin pack ./dist-linux-arm64  --output cm.pan115-1.0.0-linux-arm64.cmplugin
   crawler-media plugin validate ./dist-darwin-arm64 && crawler-media plugin pack ./dist-darwin-arm64 --output cm.pan115-1.0.0-darwin-arm64.cmplugin
   ```
   - 打包产物发布至 GitHub Release 后，在同一个官方仓库 `crawler-media-plugins/registry/index.json` 的 `platforms` 字段中登记各架构下载 URL 与 SHA-256，即刻支持市场发现、安装、更新检测、一键升级与回滚。
   - 也可把三个二进制合并打包为本地离线安装用 fat 包（≤ 64 MiB）。

### B.5 `cm.pan115` 端到端验收清单

1. **静态产物与协议一致性单测**：Linux 产物经 `ldd` / `file` 确认静态链接（无外部 glibc / libsqlite3 依赖）；`ec115` 加解密/token、`generateUploadToken`、OSS V1 签名与 `x-oss-callback`、`points_sign` 令牌、UTF-16 目录树与非标 JSON 解码 Golden 测试全绿；支持 `--listen 127.0.0.1:PORT` 脱离宿主独立启动验收。
2. **安装、隔离与独立库**：空库经统一市场安装对应平台单包 → 默认禁用 → 管理员 Reauth 确认二进制 SHA-256 信任 + 授予所需权限 → 启用后验证子进程 `UID:GID` 与宿主一致、`.sock` 位于 `/tmp/cm-psock/<hash12>.sock` 权限 `0600`、无额外 TCP 监听端口、`pan115_catalog.db` 与 `pan115_state.db` 独立落在 `CM_PLUGIN_DATA_DIR` 且宿主五库无任何 115 表。
3. **双驱动与单驱动降级**：仅配 Cookie、仅配 Open API、同时配两者三种模式分别验证目录浏览、建目录、秒传、非秒传 4 MiB 串行分片上传、302 播放（透传 UA 无 403）。
4. **单记录闭环验收**：Transfer 一部电影到本地库 → 确认 `GET /api/v1/transfers` 存在 1 条 `hardlink` 且立即可播本地文件 → 写入续播进度 → 触发上传完成 → 确认 `GET /api/v1/transfers` **仍为 1 条**且已变为 `strm`、原 `source_path`/分辨率/编码/HDR/时长/音字幕轨/**续播位置**/收藏完整保留、未触发远程重新探测、本地 `.mkv` 清理后 NFO/字幕/海报与 Downloader 做种源完好。
5. **活跃播放延迟清理**：本地播放期间完成上传 → `.mkv` 不被立即删除，入队 `pending_file_deletions(wait_for_playback_file_id=...)`；播放结束后安全删除旧 `.mkv`。
6. **批量 `.strm` + 115 签到 + 115 生活事件**：
   - 验证手动与定时每日积分签到，记录写入 `pan115_state.db`；仅配 Open API 时明确降级提示需移动端 Cookie。
   - 验证开启并轮询 115 生活事件，在云端新增/重命名/移动/删除文件后捕获事件、更新 `pan115_catalog.db`、增量更新授权目录 `.strm` 并触发宿主 `library_refresh`。
7. **停机、日志与多实例隔离**：验证 `stdout`/`stderr` 日志落盘 `<LOG_DIR>/plugins/cm.pan115.log` 且可在 UI 查看；验证同机第二实例 `.sock` 不冲突、只读实例不拉起子进程；禁用/卸载/宿主 `SIGTERM` 退出后子进程在 `drain_timeout_secs` 内退出、`.sock` 清理、无孤儿进程。
