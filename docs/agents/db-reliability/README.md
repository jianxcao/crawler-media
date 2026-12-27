# 数据库修复移交方案

**接续关键词为 `fix/db-reliability`。** 两个仓库使用同名分支。本次移交停在编写回归测试阶段，尚未验证，不能作为发布版本。请先读[数据库审查报告](./database-review.md)，再按下方的修复顺序和验收条件推进。

## 1. 在另一台电脑接收

复用 `~/work/fun/crawler-media` 和 `~/work/fun/crawler-media-plugins`。先确认它们的 origin 分别是 GitHub 上的 `jianxcao/crawler-media` 和 `jianxcao/crawler-media-plugins`。下面的命令适用于两个仓库均已存在、尚未检出交接分支、目标目录尚未使用的情况。每个仓库从远程交接分支建立独立 worktree，保留原工作目录和已有改动。

```sh
cd "$HOME/work/fun" && mkdir -p db-reliability
for repo in crawler-media crawler-media-plugins; do
    git -C "$HOME/work/fun/$repo" fetch origin refs/heads/fix/db-reliability:refs/remotes/origin/fix/db-reliability || break
    git -C "$HOME/work/fun/$repo" worktree add --track -b fix/db-reliability "$HOME/work/fun/db-reliability/$repo" origin/fix/db-reliability || break
    git -C "$HOME/work/fun/db-reliability/$repo" status --short --branch || break
    git -C "$HOME/work/fun/db-reliability/$repo" log -2 --oneline || break
done
```

若本地分支已经存在，先用 `git worktree list` 检查它的位置。复用现有工作树并核对提交。只有在工作区干净且可快进时才更新到远端，分支有分叉时保留现场。若某个仓库尚不存在，可以用 `git clone --branch fix/db-reliability` 从对应 GitHub 地址直接克隆到 `~/work/fun/db-reliability/` 下的同名子目录。不要重置、清理或覆盖原项目。

| 仓库 | 已提交基线 | 需要包含的测试提交 | 保存内容 |
|---|---|---|---|
| [crawler-media](https://github.com/jianxcao/crawler-media/tree/fix/db-reliability) | `feat/marker-detection` 的 `0dae97c1` | [d1fa901b](https://github.com/jianxcao/crawler-media/commit/d1fa901bb758c05d52bae0c9f6c1214d4e88235a) | Jobs、扫描、默认 Filter、历史、分页、SDK 测试及 API 草案，共 16 个文件。移交文档在后续提交中 |
| [crawler-media-plugins](https://github.com/jianxcao/crawler-media-plugins/tree/fix/db-reliability) | `main` 的 `908b178` | [e158dea](https://github.com/jianxcao/crawler-media-plugins/commit/e158dea8516541a1c9dcae5781698768251ca29b) | pan115 生活事件存储与测试拆分、上传、删除、游标、SDK 回归，共 10 个文件 |

在对应工作树中用 `git show --stat d1fa901b` 或 `git show --stat e158dea` 核对移交内容。GitHub 上的分支只包含已提交历史。原工作目录未提交的更改、开发机的业务数据库、日志和本地依赖均不在本次交接范围。原宿主工作区有在途的 `pending_strm_transitions.root_id` 修改，未进入本次基线。日后若整合其他分支，应重新核对 Library 结构和版本，避免不同定义使用同一版本。

## 2. 给下一台电脑上的 Codex

在 `~/work/fun` 下打开 Codex，粘贴下方指令。若已经按上节准备好两个工作树，直接复用。

> 接续数据库修复 fix/db-reliability。项目在 ~/work/fun，仓库是 jianxcao/crawler-media 和 jianxcao/crawler-media-plugins。获取两个 origin/fix/db-reliability，保留原目录改动，在 ~/work/fun/db-reliability/ 下创建或复用两个相邻的同名工作树。先核对宿主包含 d1fa901b、插件包含 e158dea。读取两个 AGENTS.md、宿主 CONTEXT.md 相关部分及 docs/agents/db-reliability/README.md 和 database-review.md。当前只到测试草稿和少量结构整理，尚未验证。按交接顺序逐项先复现再修复，验证通过后分别本地提交。遵守构建锁和资源规则，使用临时数据库、可控替身和本地回环。不要操作真实 115、业务数据库或线上服务，不推送、不合并、不开 PR、不发布插件。汇报每一项验证证据、未决风险和部署影响。

## 3. 交接边界

两边已有测试均需实际运行。此前构建槽由另一会话独占，本次 14 个排队任务在开始前已取消，**没有可用的编译、红测、绿测、格式化或全量验收结果**。先区分编译或环境问题、夹具错误和预期业务失败。部分草稿会先碰到新接口或新结构缺失。现有 `docs/api-contracts/self.md` 新增段落描述拟实现的行为，当前接口尚未兑现。插件 `state_db/life.rs` 只是移入原逻辑，新增 `life_polling` 字段尚未启用。线上风险均应视为仍存在。

[原数据库审查报告](./database-review.md) 包含问题依据、触发条件、SQL 工作量对照和验收建议。它是修复前的记录，部分行号会因文件拆分偏移。工作量数字来自受控实验，不能作为本轮修复后的性能结果。

## 4. 实施顺序与通过条件

### 第一批，先控制误删和错误完成

1. **pan115 目录删除。** 看插件 `plugins/pan115/rust/src/store/catalog_db.rs`、`http/admin.rs`、`workers/life_events.rs`。按父子 ID 确认归属，路径检索用带斜杠边界的二进制范围，根目录单独处理。删除前后复核身份，移动、缓存缺失或归属不明时保留并触发重同步。验证下划线、百分号、大小写、同前缀、根目录、并发移动和缓存缺失时相邻缓存及 STRM 均保留。目录重命名、移动后同步处理已确认子树和缓存失效。
2. **Jobs 维护重试。** 看宿主 `crates/jobs/src/store.rs`、`store/lifecycle.rs`、`schedule.rs`。在领取事务内刷新绑定且启用的维护定义。运行中保留快照，未绑定任务与插件任务保留其语义。终态与下一轮排期同事务。覆盖失败、超时重启、手动提前、停用、最终失败和后续插入失败。用 90 天实删改为 365 天预演的情形验证中间年龄记录仍在。
3. **两个 SDK 与上传。** 先跑两份 `transfer_version.rs`。对齐宿主 `sdk/crawler-process-plugin-sdk` 和插件 `packages/crawler-process-plugin-sdk` 中的 `actions.rs`、`protocol.rs`、`lib.rs` 和测试。同步修正 pan115 的 `tests/plugin_end_to_end.rs` 事件构造及 `workers/mod.rs` 的 ActionStore 实现。宿主已有文件版本复核和持久回执，必须保留。文件 ID、修订号、源版本及 root ID 需从事件贯穿任务和动作，云端 ID 单独保存。手动上传缺少宿主文件身份时仅上传，禁止删本地或发起替换。

### 第二批，保证提交边界可恢复

4. **pan115 状态库、上传和动作。** 先设计状态库和目录库独立 application_id、user_version 与定义校验，只在空库事务建表，保留 `life::SCHEMA`。已有非空无版本或不匹配文件原样拒绝，禁止静默清空或加兼容垫片。状态库评估 WAL + FULL，目录缓存保留 NORMAL。将事件去重和唯一上传任务合并提交，规则跳过和重复投递可幂等，持久化失败返回可重试错误。上传结果和替换动作同事务，提交后广播。重启仅续跑已排队任务，对已发起上传先以目标父目录、名称、大小和内容摘要核对唯一云端结果，不确定就进入人工核对，避免重复上传。待回执、已替换、拒绝、仅上传、待核对要在 UI 分开显示。补启动恢复和回执写失败回滚测试。
5. **动作分页及维护。** 未确认动作建立 `(created_at,action_id) WHERE acked_at IS NULL` 部分索引，按复合游标读页长加一。按 ID 条件确认，和任务终态同一事务。相同结果重放成功，冲突及未知 ID 拒绝。重复 ID 不允许换载荷。保留未确认动作，结合重投窗口确定历史清理策略，观察积压量与最老待办年龄。页面查收和实时推送共用持久动作，避免事务提交前通知。
6. **生活事件。** 分离安全接收水位和应用进度。分页上限未覆盖旧水位时持久化未完成区间，跨轮继续，按事件 ID 去重。用非连续 ID、321 条事件、头部新增 80 条、重启和中断验证。文件操作前记录意图，锁外执行，持久化结果及刷新动作。首次初始化不批量改写，失败待办不被历史清理。见 `workers/life_events/tests/recovery.rs`。
7. **扫描恢复。** 宿主 `crates/store/src/scan_operations{.rs,/connection.rs}` 和 `crates/api/src/scan_operations.rs`。拟用 `claim_rev` 区分每次领取，按任务 ID 和领取版本条件回写。仅回收已确认无执行者的尝试，终态落库失败优先重试结果写入，保留 dirty_rev、断点和报告，取消及已隐藏 Library 不得重启。测量 queued 部分索引及 `(library_id,generation)` 索引的查询、插入、清理成本。变更生产定义时同步调整 Library 版本，当前基线为 8，拟升 9。
8. **默认 Filter 与搜索。** 在 `crates/store/src/schema.rs` 用一次 App 事务创建或选取真实 Filter，保留有效选择。搜索入口在 `crates/api/src/http/search/history.rs`，参考 `crates/store/src/search_history.rs` 的事务删除，将快照、历史读改写和清理合并提交，避免嵌套 writer。按用户和类型稳定保留最近 50 次，并保护仍由 20 个不同关键词引用的快照。验收相同时间、字面用户前缀、A 一次再 B 五十次、并发保存及设置损坏或写失败。
9. **播放历史。** 在 Store 用时间和 ID 复合游标，保留单时间行为，统一时间单位。首页统计筛选范围的隐藏总数，续页返回空值且逐页复核可见性。Web 禁止累计旧值，成员、范围或权限变化后重置。深页比较返回顺序、VM 步数和排序次数。

### 第三批，控制规模和并发写入

10. **Catalog。** 看 `crates/media` 缓存写入、`crates/store/src/catalog`、`crates/api/src/catalog_cache`、CLI 和 `web/components/catalog-cache-view.tsx`。按作品聚合后服务端分页，保留关联的所有键。覆盖同秒多来源、筛选总数、共享键删除、迟到响应和末页删除。若采用可重建摘要和关联表，计划 cache.db 1 升 2。规模测试 `storage_v1.rs` 当前使用旧的全量入口，落地时改为真实分页接口并记录首屏读取字节。
11. **Transfer 和 WASM 均未开始编写专门回归。** Transfer 在 `crates/api/src/worker/transfer/run.rs` 与 `crates/store/src/subscribes.rs` 批量结算，去重覆盖槽位、按路径复用本轮读取，事实差量、导入时间和待处理下载按原身份在 Subscribe 同事务内完成。旧身份失效需显式处理。Library 质量写入单独提交，跨库恢复按持久阶段重放。两个 WASM 插件 `site-statistic`、`subscribe-reminder` 的 wasm-api 和 wasm-task 冲突后重读最新值和版本、合并增量、有限重试并报告失败。用不同日期和提醒并发写入验收。
12. **收尾。** 同步生产 DDL、版本、重开及拒绝旧库测试、部署和备份说明。自动生成 `docs/database/` 结构清单并检查漂移，按实际实现核对接口草案。保留五库、每库单写者和独立读池。严禁手改运行库、跨库嵌套 writer、持锁等待文件或网络。部署前备份并使用新目录验收，旧数据处理需明确决策。没有发布授权，保持打包产物和插件市场索引不变。

## 5. 建议验证命令

先看两个仓库的 AGENTS.md。使用支持 Rust 2024 的工具链、Python 3、Node.js 22 以上和 pnpm。测试桩需要本地回环权限。以下按顺序选取对应范围，先看到预期业务失败再实现，修复后重跑。以下命令均从相应仓库根目录执行。

### 宿主

```sh
python3 scripts/with-build-lock.py pnpm --dir web install --frozen-lockfile
python3 scripts/with-build-lock.py cargo test -j4 --manifest-path sdk/Cargo.toml -p crawler-process-plugin-sdk --test transfer_version -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p jobs --test maintenance_attempts -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_3 -- --test-threads=4 seed_defaults_atomicity:: scan_operations::
python3 scripts/with-build-lock.py cargo test -j4 -p api --lib scan_operations::tests::recovery:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_3 retry_after_policy_change_keeps_history_inside_the_new_window -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 search_snapshot_retention:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test management -- --test-threads=4 webapi::search::search_history catalog_cache:: cli_catalog_reads_every_raw_page
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_4 playback_scope:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_1 -- --test-threads=4 storage_v1::catalog_first_page storage_v1::cache_v1_is_refused schema_version_guard::
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 playback_history_page:: -- --test-threads=4
python3 scripts/with-build-lock.py pnpm --dir web exec node --test test/review-slice4-regressions.test.mjs
```

### 插件库

```sh
python3 ../crawler-media/scripts/with-build-lock.py pnpm install --frozen-lockfile
python3 ../crawler-media/scripts/with-build-lock.py cargo test -j4 --manifest-path packages/crawler-process-plugin-sdk/Cargo.toml --test transfer_version -- --test-threads=4
python3 ../crawler-media/scripts/with-build-lock.py cargo test -j4 --manifest-path plugins/pan115/rust/Cargo.toml --test durable_upload -- --test-threads=4
python3 ../crawler-media/scripts/with-build-lock.py cargo test -j4 --manifest-path plugins/pan115/rust/Cargo.toml --lib -- --test-threads=4 catalog_prefix_is_literal cloud_delete_ workers::life_events::tests::recovery
```

### 完成后

两个仓库分别检查 `git diff --check`、格式、文件长度和每个改动 crate 的测试。插件按自身 AGENTS.md 检查各独立 manifest、WASM 目标、pnpm test 和各 UI 类型。宿主在本地回环可用时执行以下收尾命令，全量套件放在最后一次执行。正式性能测量独占构建槽并使用隔离夹具。记录真实失败和未测范围，完成后在各自分支提交。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build
python3 scripts/with-build-lock.py --exclusive cargo nextest run --show-progress=none --status-level=slow --final-status-level=fail --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
