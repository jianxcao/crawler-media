# 分支代码审查 · feat/marker-detection

**建议先处理 8 个 P1 问题再合并。** 另有 8 个 P2 问题。风险最直接的是插件进入停用流程后仍会替换原件、并发动作卡死、整理期间丢失订阅评分，以及旧按钮触发错误订阅和下载。

审查范围是 `origin/main@92eab65fba45ef0ff3a158dab955796bee93e4b0` 到 `feat/marker-detection@efae7f5c41fa8c91b0eca6d0ffd5ff767e33784d` 的 35 个提交。远端 main 与合并基点一致。三点差异共 2,119 个文件，增加 559,849 行，删除 36,986 行。按实际调用链和用户可见行为重点检查下列五个模块。未逐行覆盖全部差异。

点击编号查看详细方案，点击文件名跳转到分支中相关代码。每项都有代码位置、触发条件、失败断言、实施顺序与回归命令。[复现附录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)提供本轮实际运行的测试补丁。仓库中仅新增这些审查文档，未应用补丁，未修改产品和测试代码，未暂存或提交。

## P1 · 建议合并前处理

| 方案 | 已验证的用户影响 | 修复要点 | 代码位置 |
|---|---|---|---|
| [D2](2026-12-27-marker-detection-review-efae7f5c-delivery.md) | 插件已离开 Enabled，旧批次仍将后续动作记为 Applied，本地 MKV 已删，STRM 已生成 | 每项动作复核当前进程实例、插件代际与启用状态，纳入停用排空 | [action_consumer.rs:227](../../../crates/api/src/plugins/process/action_consumer.rs#L227) |
| [D1](2026-12-27-marker-detection-review-efae7f5c-delivery.md) | SSE 正在等待确认时轮询同一动作，线程重入全局锁，后续动作可能一起卡住 | 集合插入成功后才构造守卫，重复动作直接返回 | [action_consumer.rs:102](../../../crates/api/src/plugins/process/action_consumer.rs#L102) |
| [S2](2026-12-27-marker-detection-review-efae7f5c-strm.md) | STRM 已切换且订阅路径待改写，此时整理导致评分 88 对应的整条记录丢失 | 待改写记录结算前，在同一 Library 写事务中阻止整理 | [rename_guard.rs:27](../../../crates/store/src/library_write/rename_guard.rs#L27) |
| [S1](2026-12-27-marker-detection-review-efae7f5c-strm.md) | 转换时正在播放的旧文件被扫描重新登记，停止播放后原件仍在，删除队列为空 | 规划和发布时都排除待删除路径，其他文件继续登记 | [watch_ledger.rs:75](../../../crates/api/src/watch_ledger.rs#L75) |
| [C1](2026-12-27-marker-detection-review-efae7f5c-interactive.md) | 旧按钮订阅了美国版《三体》，旧 2160p 按钮提交了新列表中的 1080p Torrent | 给搜片、选片、种子列表分别绑定标识，拒绝过期按钮 | [commands.rs:37](../../../crates/api/src/notifications/interactive/commands.rs#L37) |
| [R1](2026-12-27-marker-detection-review-efae7f5c-refresh.md) | 定时刷新把已有季海报覆盖为整剧海报 | 将真实视频路径与整剧海报写入目录分开 | [global.rs:193](../../../crates/api/src/catalog_refresh/global.rs#L193) |
| [N1](2026-12-27-marker-detection-review-efae7f5c-process.md) | 升级重置会删除整个进程插件私有目录，确认页却只显示 KV、Blob 各 0 项 | 显示后端给出的完整删除范围，保留目录时不误报 | [PluginGrantReview.tsx:119](../../../web/components/plugins/PluginGrantReview.tsx#L119) |
| [D3](2026-12-27-marker-detection-review-efae7f5c-delivery.md) | Library 已隐藏，插件仍收到入库完成事件，本例还含本地路径 | 派发前复查 Library 准入，并把事件纳入删库取消流程 | [event_delivery.rs:89](../../../crates/api/src/plugins/process/event_delivery.rs#L89) |

## P2 · 功能与恢复问题

| 方案 | 已验证的用户影响 | 修复要点 | 代码位置 |
|---|---|---|---|
| [D4](2026-12-27-marker-detection-review-efae7f5c-delivery.md) | 进程未就绪，尚未收到事件就耗尽 5 次投递机会，就绪后仍是死信 | 明确未发送时延后领用，保留真实失败次数 | [event_delivery.rs:167](../../../crates/api/src/plugins/process/event_delivery.rs#L167) |
| [N3](2026-12-27-marker-detection-review-efae7f5c-process.md) | 1 秒启动期限已过，4 秒后一直报告 starting 的进程仍在运行 | 仅 HTTP 200 且 ok 算健康，启动和运行阶段分别执行超时与连续失败规则 | [runner.rs:362](../../../crates/api/src/plugins/process/supervisor/runner.rs#L362) |
| [N4](2026-12-27-marker-detection-review-efae7f5c-process.md) | 崩溃重启后仍传入已隐藏的根，新增的根缺失 | 每次启动重新取得授权目录快照，读租约外处理文件路径 | [runner.rs:203](../../../crates/api/src/plugins/process/supervisor/runner.rs#L203) |
| [N2](2026-12-27-marker-detection-review-efae7f5c-process.md) | 安装和升级预检缺目标运行信息。升级成功但新版未授信时只提示启动失败 | 展示本机二进制摘要、目录槽位及公开路由，启动前核对新包信任 | [PluginUploadModal.tsx:151](../../../web/components/plugins/PluginUploadModal.tsx#L151) |
| [S3](2026-12-27-marker-detection-review-efae7f5c-strm.md) | STRM 切换后旧会话的 Stop 未带时长，播放历史已完成，该集或影片仍显示未看，播放次数为 0 | 按事务内验证过的目标版本继承时长 | [connection.rs:67](../../../crates/store/src/playback/event/connection.rs#L67) |
| [R2](2026-12-27-marker-detection-review-efae7f5c-refresh.md) | 停用 NFO 镜像后，刷新也不再把分集标题写入 SQLite | 采纳分集信息与写入 NFO 分离 | [global.rs:183](../../../crates/api/src/catalog_refresh/global.rs#L183) |
| [R3](2026-12-27-marker-detection-review-efae7f5c-refresh.md) | 正在播放的第 2 集已排入自动声纹任务，媒体信息仍排在第 1 集普通任务之后 | 只优先本次 Metadata 步骤，保留远程准入、退避和暂停 | [admission.rs:603](../../../crates/api/src/probe_manager/admission.rs#L603) |
| [C2](2026-12-27-marker-detection-review-efae7f5c-interactive.md) | 同一机器人不同聊天的同号消息被误去重，同一群不同话题共用作品选择 | 去重键包含聊天与消息类型，会话按发信人和话题隔离 | [mod.rs:237](../../../crates/api/src/notifications/interactive/mod.rs#L237) |

## 验证记录

- 在隔离副本执行 21 项新增检查，20 项按上述问题失败，1 项不删除私有目录的对照通过。多项测试可对应同一问题。D1 另做了单行修复对照，实际的 SSE 与轮询测试通过。其余为修复方案，尚未实施或验证修复后结果。
- **定向 Rust 测试 554 项全部通过。** 在移除复现补丁、恢复 SDK 夹具后，核对 4,154 个受控文件，均与审查提交一致。复验涵盖 `marker` 226 项、标记独立控制 94 项、媒体探测 117 项、其余 API 和 Store 用例 117 项，包含附录中的 233 项原有对照，未重复计数。Web 原有测试通过 1,607 项，包含新增测试的副本通过 TypeScript 类型检查。
- **Rust 全量测试结果未确认。** 仓库包装器以 `--exclusive` 独占两槽，Nextest 以 `--build-jobs 8 --test-threads 8` 编译完成，报告启动 7,430 项测试、跳过 27 项。进程退出时没有留下汇总，也没有可恢复的运行记录。按仓库约定只启动一次全量套件，随后用已有编译产物完成上述定向复验。
- `git diff --check origin/main...HEAD` 通过。附录补丁已从 Markdown 提取，经 `git apply --check --whitespace=error` 和临时副本逐文件比对验证。
- 没有向真实机器人或下载器发送消息，没有访问真实 115 资源。涉及慢速 NAS 的读池占用与持续 degraded 分支属于代码检查，已与运行记录区分。

复验原有 554 项测试时使用以下命令。请在未应用附录补丁的审查版本上执行。筛选范围之外及原先忽略的 6,903 项未纳入该结果。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -E 'package(=marker) | binary(=library_media_info_refresh) | test(/^(marker_standalone_control|process_plugin_proxy|process_plugin_supervisor|notification_interactive|catalog_refresh_unified|strm_transition)::/)'
```

## 实施与验收

1. 先在隔离副本应用[测试补丁](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)，按每份方案中的筛选命令确认红测。D1 与 D2 共用 ACK 夹具，N3 与 D4 共用健康状态夹具。先处理 D1，再验证 D2 的停用与重启。S1 和 S2 可分别实施。
2. 修复时按单项复跑，原有正常路径必须继续通过。清理误入库或已丢失的历史数据需要另行核对实际文件和备份。方案没有对现存媒体目录执行删除或修复。
3. 修复完成后，按仓库约定依次执行以下检查。最后一条独占两槽，整个实施批次只运行一次。各任务中给出的提交说明留给后续实施使用。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast --show-progress=none --status-level=slow --final-status-level=fail
```
