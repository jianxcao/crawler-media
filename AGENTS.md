# AGENTS.md

本仓库 coding agent（Codex / Claude / Cursor 等）的首要指令。本地文档优先于训练数据。术语以 `CONTEXT.md` 为准（`_Avoid_` 的词不要用）。

## 项目概览

crawler-media：自托管媒体抓取/订阅/入库/播放服务。Rust workspace（edition 2024）+ React/Vite 前端。SQLite 为唯一事实来源（ADR-0008）。

### Crate map（`crates/`）
| crate | 职责 |
|---|---|
| `domain` | 纯类型，无 IO |
| `store` | SQLite system of record（ADR-0008），依赖 `domain`、`downloader`、`library`、`marker`、`media` |
| `indexer` | 站点索引/抓取（ADR-0006；CDP 浏览器 opt-in，ADR-0007） |
| `media` | TMDB 等 catalog 客户端与缓存 |
| `downloader` | qBittorrent 等下载器适配 |
| `library` | Library 账本、扫描、文件 → Media 识别（ADR-0001） |
| `subscribe` / `filter` / `release` | 订阅轮次、过滤原子、Release 解析 |
| `hooks` | 进程内 Hook 总线、策略预算与错误脱敏（ADR-0002 / ADR-0013） |
| `net-guard` | 插件与种子拉取的 SSRF / IP 绑定 / 重定向凭据剥离网络守卫 |
| `plugin-api` / `plugin-package` / `plugin-host` | WIT 插件 ABI、`.cmplugin` 包完整性校验、Wasmtime Component 沙箱运行时（ADR-0013；开发者 CLI 在独立包 `tools/plugin`） |
| `jobs` | 任务队列（ADR-0009） |
| `marker` | 媒体信息/标记读取；`marker::media_read` 远程读闸门 |
| `playback` / `media-server` | 播放会话；Jellyfin/Emby 兼容协议层（ADR-0005） |
| `cover-generator` | 库封面生成 |
| `api` | axum HTTP 服务，组装以上所有 crate |

依赖方向以各 crate 的 `Cargo.toml` 为准；禁止其他 crate 依赖 `api`。`domain` 是无 IO 的基础类型层；`store` 使用 `domain`、`downloader`、`library`、`marker`、`media`，`library` 使用 `domain`、`release`、`marker`，`subscribe` 组装 `domain`、`downloader`、`filter`、`hooks`、`library`、`plugin-api`、`release`；不能把现有依赖图简化为只依赖 `domain`/`store`。

### 前端（`web/`）
Vite + React + TS，pnpm。`web/src/main.tsx` 入口，`web/app/` 路由页面，`web/components/` 组件，`web/lib/` 逻辑，`web/lib/api/*` API 客户端，`web/test/` 测试（`node --test`）。dev server :3334，`vite.config.ts` 把 `/api`（及兼容保留的 `/posters`）代理到后端 :18765，并启用 Host 校验（局域网域名经 `CM_DEV_ALLOWED_HOSTS` 放行）—— 前端始终同源调用 `/api/v1`（含公开图片路径），不要写死后端地址。

### 关键位置
- **每库单写者**：`Store` 共享 `Arc<Writers>`（`crates/store/src/writers.rs`），app/subscribe/library/cache 每库唯一 writer 连接和独立 Mutex。API 写入口是 `store_write`（`crates/api/src/http/store_wait.rs`，`STORE_WRITE_WAIT = 1s`），在实际目标库 writer 获取后复查写入准入。实际数据库 writer 不允许嵌套（debug/release 均检查）；跨库不承诺原子提交。Jobs reservation 是有界准入门，不占实际 writer。
- **统一读池**：`store::ReaderPool`（`crates/store/src/library_read/`），app/subscribe/library/cache 容量分别为 4/2/8/2（`crates/store/src/open.rs`）。API 读走 `store_read` / `store_read_handle`；`Store::with_read_snapshot`（`crates/store/src/read_scope.rs`）显式声明所读库，按 library → app → subscribe → cache 稳定顺序准入，同阶段每库复用一个 lease/快照，读不拿 writer 锁；各库快照不是跨库原子快照。
- **Jobs 连接**：`jobs::Queue` 持有 jobs.db 唯一 writer；API 的 `jobs_readers`（`crates/api/src/jobs_readers.rs`）使用独立容量 2 的严格只读 `ReaderPool`，通过 `jobs::QueueRead` 查询。
- **探测设置与远程读闸门**：`crates/api/src/probe_settings.rs` 保存完整的 `probe.settings`；`ProbeManager` 启动加载并通过 `marker::media_read::configure_remote_reads` 动态应用远程准入。
- **图片代理**：`crates/api/src/http/image_proxy.rs`（+`runtime.rs`，`IMAGE_CONCURRENCY = 8`）。
- **任务 SSE 流**：`crates/api/src/http/jobs.rs`（`Sse::new(ReceiverStream)`）。
- **路由表**：`crates/api/src/http/mod.rs`（`/api/v1`）+ `http/routes/{mod,member,admin}.rs`。API 约定：`docs/api-contracts/self.md`。
- 文档总索引：[docs/README.md](docs/README.md)；ADR：`docs/adr/`；E2E：`docs/testing/e2e-runbook.md`、`docs/testing/system-regression-cases.md`。

## 硬性规则

1. **TDD**：先写失败测试（red）再实现（green）。测试放在行为的 public seam，断言可观察行为，不测私有 helper / SQL 文本 / mock 调用次数。
2. **零向后兼容**：不写兼容层、迁移垫片、旧字段兜底；直接选最优设计。
3. **锁纪律**：
   - 读永不拿 writer 锁（走 `store_read`）。
   - 写锁粒度最小，只包住真正的写。
   - 任何锁都不得跨 `.await`、网络或文件 IO 持有。
4. **探测默认值与配置**：媒体信息 worker 默认 1、远程读取并发默认 1、远程读取间隔默认 500ms。管理员可在界面配置；两个并发均为 1~8，间隔为 0~60000ms。保存即对后续任务生效，降低并发不打断活动读取，也不能让新任务超过新上限。默认值不能被无关改动提高。
5. **删除 Library（ADR-0012）**：先隐藏 → 立即取消该库所有任务 → 删除 → 清理孤儿 Media（含 favorites / playback 进度）。某 Media 最后一个文件被删时，其 favorites / 进度一并清除。
6. **Git**：只在当前分支提交；绝不 push `main`，绝不 force push，未经询问不开 PR。不要提交 `docs/test-reports/`、`.e2e/`，不要夹带无关改动。
7. **静态图片端点不鉴权**：`/api/v1` 下的 `/posters/*`、`/fanart/*`、`/stills/*`、`/chapters/*`、`/libraries/{id}/cover`、`/media/{id}/poster`、`/images/proxy` 必须留在 `public_routes`（`<img>` 不带 `Authorization`）。由于 `public_routes` 不挂载 `auth::authenticate` 中间件，需要可选用户上下文时需同时结合 `Option<axum::Extension<Option<domain::UserId>>>` 与 `HeaderMap` Bearer 解析（见 `http/library_artwork/images.rs`）。Jellyfin 视频流按 Jellyfin 协议鉴权。
8. **Issue**：除非用户明确要求，不创建/评论/关闭 GitHub issue。只做用户当前请求，不扩散。
9. **插件不使用密钥**（[ADR-0013](docs/adr/0013-wasm-plugin-runtime.md#插件不使用密钥)）：删除插件包和仓库的签名、验签、公私钥及信任库，删除插件配置 secrets 和端点委托密钥。残留实现、接口、存储、CLI、界面、示例和测试都要清理，不做兼容，不把缺少密钥功能列为缺陷。保留包与资产 SHA-256 校验、管理员鉴权、按包授权 UI、权限检查及宿主管理的 Site 凭据隔离。

## 资源规则（Mac mini，磁盘/CPU 紧张）

- 普通 cargo / test / build 最多同时运行**两组**，统一用 `python3 scripts/with-build-lock.py COMMAND [ARG ...]` 包装；它使用 `/tmp/cm-cargo.lock` 和 `/tmp/cm-cargo-2.lock`，并强制子命令 `TMPDIR=/tmp`。已占用第一个锁的旧任务也计入上限；旧任务退出前不要按全局 `-j8` 预算估算剩余容量。
- 每组普通 cargo 用 `-j4`，测试用 `-- --test-threads=4`（`cargo nextest run` 用 `--build-jobs 4 --test-threads 4`）。最终 workspace 套件和正式性能测量用包装器 `--exclusive` 独占两槽，cargo `-j8`、测试 `-- --test-threads=8`（`nextest` 用 `--build-jobs 8 --test-threads 8`）。
- subagent 可以并行改代码；build/test 必须经包装器受两槽上限约束。真实 115 验收沿用默认远程并发 1、间隔 500ms；未经用户明确授权不得为加速验收提高并发或降低间隔。
- 优先跑定向测试（`-p <crate>`、`--test <name>`、测试名过滤）；全量套件只在最后跑一次，带 `--no-fail-fast`。
- 临时文件放 `/tmp`，用完删除。

## 命令

```sh
# Rust
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
# 若未安装 nextest：brew install cargo-nextest 或 cargo install cargo-nextest --locked
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p <crate>       # 每个改动的 crate（推荐）
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 -p api -E 'test(<name>)' # 定向
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast # 收尾全量，仅一次（约 8.5m；Agent 伪终端加 --show-progress=none --status-level=slow --final-status-level=fail）
python3 scripts/with-build-lock.py cargo test -j4 -p <crate> -- --test-threads=4                     # cargo test 兼容命令
python3 scripts/with-build-lock.py cargo test -j4 -p <crate> --test <suite> <name> -- --test-threads=4 # 定向 cargo test（如 -p store --test store_suite_4 perf_baseline::）

# Web（仓库根目录）
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck     # tsc --noEmit
python3 scripts/with-build-lock.py pnpm --dir web test          # node --test
python3 scripts/with-build-lock.py pnpm --dir web build

# 本地/E2E 环境
./start-test.sh start|restart|restart-all|stop|status|logs   # 后端 :18765，前端 :3334
# 完整 E2E 流程、DATA_DIR 写法、压测脚本：docs/testing/e2e-runbook.md（脚本在 scripts/e2e/）
```

## 测试约定

- 每个 crate 必须可单独测试：`cargo test -p media` 不得依赖 qBittorrent、真实 TMDB 或 Chromium。
- 集成测试放 `crates/<name>/tests/`；单测放模块旁 `#[cfg(test)]`。
- HTTP / TMDB / qB / CDP 通过注入 trait（`Fetcher`、catalog client、`Downloader`、`MediaProbe`）替换为 fake；`cargo test` 不访问外网。
- 解析器用 golden fixtures（`crates/<name>/tests/fixtures/`）。测试中不启动 Chromium。
- **合并集成测试套件（`autotests = false`）**：`crates/api` 与 `crates/store` 均关闭自动发现，普通顶层测试文件必须登记到 `crates/api/tests/api_suite_1..4.rs` 或 `crates/store/tests/store_suite_1..4.rs`（仅延迟/调度敏感或独立进程测试单独写入各自 `Cargo.toml` 的 `[[test]]`），由 `every_top_level_{api,store}_test_file_is_registered` 强制守卫；合并模块内引用共享辅助目录（如 `support`）须写 `#[path = "support/mod.rs"] mod support;`。
- **Nextest 并发与时序敏感隔离（`.config/nextest.toml`）**：单线程 Tokio 调度响应（`<80~200ms`）与严格墙钟性能断言二进制在 `.config/nextest.toml` 中配置 `threads-required = "num-test-threads"` 独占槽位，新增同类时序敏感二进制需同步加入；Agent 伪终端运行 `nextest` 建议带 `--show-progress=none --status-level=slow --final-status-level=fail` 输出明文结果，切勿运行未加 `--no-pager` 的 `cargo nextest show-config`（会阻塞在分页器）。
- **编译优化共享与万级造数禁刷盘**：根 `Cargo.toml` 对第三方依赖启用 `opt-level = 2`、对 `store` 启用 `opt-level = 1`，并在 `dev`/`test` 间对齐以复用同一套 `target/debug/deps` 产物（勿改成不一致导致双倍占盘）。生产 `Store::open` 保持 `PRAGMA synchronous = FULL`；新增纯测只读查询复杂度/`vm_steps` 的多千/万行 `/tmp` 临时夹具时，调用测试专用的 `store.relax_sync_for_scale_seed()` 跳过无效 SSD `fsync`，严禁在持久化、崩溃恢复或连接 pragma 测试中使用。
- **本地回环端口测试**：全量 Rust `--workspace` 套件、`pnpm --dir web test`（含 `dev-proxy.test.mjs`）以及绑定 `127.0.0.1` 桩服务的测试（如 `marker/tests/redirect_cache`、`media-server/tests/user_isolation`、`api/tests/review_remediation_site_actions`、`api/tests/fixture_lifecycle`、`api/tests/n2_signal_shutdown`、`api/tests/relative_data_startup` 等）必须在允许本地回环监听的环境中直接执行；不要在禁用回环端口的受限沙盒里跑这些测试或全量套件，否则会报 `EPERM` / `Operation not permitted`，或卡死在本地 HTTP 桩测试。

## Rust 规范

- 文件/函数尺寸硬限制：生产 `.rs` 软 200 / 硬 800 行，生产函数软 60 / 硬 120；测试 `.rs`（`crates/*/tests/**/*.rs`、`*_tests.rs`、`*/tests.rs`、`*/tests/**/*.rs`）硬 3000 行，测试函数不强卡行数（建议抽取公共 fixture helper）；`lib.rs` 只放模块树与 re-export。按职责拆，不为凑行数拆。检查：
  `{ git ls-files 'crates/**/*.rs'; git ls-files --others --exclude-standard 'crates/**/*.rs'; } | sort -u | xargs wc -l | awk '$2=="total"{next} $2~/(\/tests\/|_tests\.rs$|\/tests\.rs$)/{if($1>3000) print "TEST>3000:",$0; next} $1>800{print "PROD>800:",$0}'`
- 一个模块一个变更理由；public API 最小化，parse/SQL/HTTP 映射保持私有。
- 错误用 `thiserror`；IO/parse 路径禁止 `unwrap`/`expect`（测试除外）；`unsafe` 必须附注释。
- 版本继承 `workspace.package` / `workspace.dependencies`。
- 类型命名用 `CONTEXT.md` 术语（`Subscribe`、`Torrent`、`Release`、`Library`、`wash_cut`），不要发明 `SearchResult`/`MetaInfo`/`MediaMeta`。
- 日志不能静默：`error!` 意外失败（带完整上下文）、`warn!` 可恢复降级、`info!` 业务生命周期（任务起止、订阅轮次结果、下载添加、转移/硬链、刮削、登录）、`debug!` 解析细节与耗时。

## 调试提示

- **卡住/超时先找根因**，不要加大超时或重试掩盖：查锁等待（writer 锁是否跨 await/IO 持有、`store_write` 1s writer 准入超时）、读池耗尽（目标库 reader 是否被长查询占满，library 容量为 8）、远程读闸门排队、任务未被取消。
- 本地测试数据：`~/Downloads/crawler-media/data/`；日志：`~/Downloads/crawler-media/log/backend.log`（可用 `TEST_ROOT` / `LOG_DIR` 覆盖）；`python3 scripts/e2e/logstats.py [日志路径]` 统计慢请求/5xx/探测阶段耗时。
- E2E 前 `touch crates/api/build.rs` 刷新版本戳（`GIT_HASH`），再确认 `/api/v1/health` 的 commit 等于 `git rev-parse --short HEAD`。

## 工作流程

1. 只读与请求相关的 `CONTEXT.md` 段落、相关 ADR、本文件。
2. 先测试后实现；跑改动 crate 的测试；收尾跑一次全量。
3. 全绿后在当前分支提交；总结改了什么、用户可见效果、验证结果。
4. 子 agent 用于并行调研或独立切片，但父 agent 负责提交与总结。
