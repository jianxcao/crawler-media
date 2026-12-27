# feat/marker-detection 代码审查与修复计划

**结论**　建议先解决 7 项 P1 再合并。另有 5 项 P2。共 12 项，其中 11 项涉及产品行为，1 项涉及测试服务。最先处理 A1、R1 和 R2，这三项已在临时库中观察到用户文件被删除或改写。本文和关联的六份文件只用于审核和后续实施，未修改产品代码或仓库测试，未提交。

**范围**　`origin/main@92eab65fba45ef0ff3a158dab955796bee93e4b0` 是共同祖先，目标为 `feat/marker-detection@048a49e3eda96c99f0947b4696fe679d37e65771`。三点差异共 36 次提交、2,137 个文件、565,412 行新增和 37,382 行删除。本轮对分支做风险抽查，重点是插件生命周期和持久化、STRM 转换、扫描、目录刷新和图片发布。没有逐行覆盖所有差异。旧版 `efae7f5c` 审核文档已由分支收录，本轮独立列出当前提交仍可复现的问题，未将旧报告的 16 项重复计入。

## P1 · 建议合并前解决

| 方案 | 用户影响与复现条件 | 关键代码 | 验收结果 |
|---|---|---|---|
| [A1 插件停用与原片删除](2026-12-27-marker-detection-review-048a49e3-delivery.md) | 动作等待写入期间停用插件，停用成功后 MKV 消失、STRM 出现，动作没有回执 | [action_consumer.rs:451](../../../crates/api/src/plugins/process/action_consumer.rs#L451) · [strm_transition.rs:600](../../../crates/api/src/strm_transition.rs#L600) | 实际写入前取消保留原片，提交后能补回执 |
| [R1 越过媒体库根](2026-12-27-marker-detection-review-048a49e3-refresh.md) | 只把季目录设为根，刷新仍覆盖父目录的海报和背景，开启 NFO 时还创建整剧 NFO | [series.rs:55](../../../crates/api/src/poster_fetch/series.rs#L55) · [episodes.rs:314](../../../crates/api/src/scrape_metadata/series/episodes.rs#L314) | 每个实际目标都属于来源启用根，根外文件不变 |
| [R2 手动背景锁失效](2026-12-27-marker-detection-review-048a49e3-refresh.md) | 上传背景返回已锁定，定时刷新用网络图覆盖手工文件 | [writes.rs:110](../../../crates/api/src/http/library_artwork/writes.rs#L110) · [poster_fetch.rs:722](../../../crates/api/src/poster_fetch.rs#L722) | 海报和背景各自锁定，手动上传优先 |
| [S1 转换中被重复入库](2026-12-27-marker-detection-review-048a49e3-strm.md) | 转换已登记或已提交、尚未确认时触发扫描，多出一个文件 ID，恢复后两个文件都保留 | [connection.rs:113](../../../crates/store/src/scan_probe_obligations/connection.rs#L113) | 扫描跳过转换保留的两条路径，同批其他文件正常入库 |
| [A2 已移除的库堵住队首](2026-12-27-marker-detection-review-048a49e3-delivery.md) | 先排入库 A、B 的动作，再移除 A。连续三轮均无回执，B 的刷新也没有执行 | [admission.rs:152](../../../crates/api/src/plugins/process/action_consumer/admission.rs#L152) · [action_consumer.rs:162](../../../crates/api/src/plugins/process/action_consumer.rs#L162) | A 拒绝并确认，B 恰好执行一次 |
| [N1 不支持本机的升级导致停机](2026-12-27-marker-detection-review-048a49e3-process.md) | 本地包缺少本机二进制仍能通过准备，实际升级返回 400，旧进程被停用 | [preview.rs:25](../../../crates/api/src/plugins/process/preview.rs#L25) · [upgrade_switch.rs:106](../../../crates/api/src/plugins/upgrade_switch.rs#L106) | 预检拒绝无效目标，原版本和 PID 不变 |
| [N3 宿主退出后两个进程仍写同一目录](2026-12-27-marker-detection-review-048a49e3-process.md) | macOS 原宿主退出后接管，旧进程在新实例写入后仍能写入同一私有目录 | [runner.rs:71](../../../crates/api/src/plugins/process/supervisor/runner.rs#L71) · [directory_lease.rs:41](../../../crates/api/src/plugins/process/directory_lease.rs#L41) | 旧进程退出并回收后新实例才能接管 |

## P2 · 需安排修复

| 方案 | 用户影响与复现条件 | 关键代码 | 验收结果 |
|---|---|---|---|
| [S2 回滚后文件仍标记缺失](2026-12-27-marker-detection-review-048a49e3-strm.md) | STRM 被核实缺失后回滚到有效 MKV，路径恢复但状态仍为 Missing | [intent.rs:509](../../../crates/store/src/library_write/strm_transition/intent.rs#L509) | 原片 Present，清除缺失时间并同步探测和投影 |
| [A3 未发送的事件提前死信](2026-12-27-marker-detection-review-048a49e3-delivery.md) | 插件已启用但进程尚未登记，等待五次尝试后事件已死信，启动后也未收到 | [event_delivery.rs:238](../../../crates/api/src/plugins/process/event_delivery.rs#L238) | 等待不消耗次数，首次成功发送记一次 |
| [N2 运行中的插件未收到新根](2026-12-27-marker-detection-review-048a49e3-process.md) | 异步变更根已成功，插件仍未收到变更，同一进程要等到另一次改名才收到新路径 | [library_config.rs:275](../../../crates/api/src/http/library_config.rs#L275) · [driver.rs:81](../../../crates/api/src/storage_operations/driver.rs#L81) | 成功终态按当前授权补发根列表 |
| [R3 整剧海报被季海报遮住](2026-12-27-marker-detection-review-048a49e3-refresh.md) | 刷新后整剧海报已落盘，账本和文件图片接口仍选择季海报 | [poster_fetch.rs:765](../../../crates/api/src/poster_fetch.rs#L765) · [images.rs:83](../../../crates/api/src/http/library_artwork/images.rs#L83) | 整剧图片路径和实际响应一致，原季海报保留 |
| [T1 Transmission 测试服务提前响应](2026-12-27-marker-detection-review-048a49e3-tests.md) | 回环请求头和正文分段到达时，桩服务可能返回空结果，让标签能力断言误报 | [transmission.rs:669](../../../crates/downloader/tests/transmission.rs#L669) · [读取循环](../../../crates/downloader/tests/transmission.rs#L869) | 等完整正文再解析，分段输入仍读出版本 16 |

## 证据和验证范围

- [复现补丁与运行记录](2026-12-27-marker-detection-review-048a49e3-reproductions.md) 收录 5 个测试文件的 1,074 行差异。隔离执行 19 项新增检查，16 项失败，对应上面 12 项缺陷，3 项对照通过。一个缺陷可能由多个测试覆盖。修复方案尚未实施，因此没有宣称修复后已通过。
- 原有 `review_efae` 过滤组 24 项通过。Web 全量两组分别通过 1,327 项和 284 项，合计 1,611 项。定向结果和全量结果不可相加。
- **当前提交的 Rust 全量套件未全绿。** 以 `--exclusive --build-jobs 8 --test-threads 8` 独占两槽运行一次，Nextest 用时 969.108 秒，7,452 项通过，2 项失败，27 项跳过。应用复现补丁前的原有套件与新增用例分开计数。
- 单独复跑 `api::probe_source_races` 和 `downloader::transmission` 两个测试二进制，共 24 项通过。媒体探测超时用例再单独运行 32 次全部通过，原因未确定，不计入 12 项。Transmission 分段请求独立复现了空结果，临时调整接收连接后 3 项对照通过。详见[全量失败诊断和验证命令](2026-12-27-marker-detection-review-048a49e3-tests.md)。
- 从 Markdown 提取补丁，通过 `git apply --check --whitespace=error`，在临时副本应用后逐文件比对，五个文件与实际测试内容一致。
- `git diff --check origin/main...HEAD` 已通过。测试数据均为临时文件、离线元数据和本地插件夹具。A3 用逻辑时钟拉长缺少进程登记的窗口，未对实际开机耗时作判断。R1 验证了新建 NFO，未观察到改写既有手工 NFO。R2 的直接复现使用电影。未访问真实 115 文件或用户媒体库。

## 后续实施和验收

1. 在新副本中使用[附录命令](2026-12-27-marker-detection-review-048a49e3-reproductions.md)加测试。在 macOS 上先确认 16 个断言按预期失败，再按分项方案完成修复。A1 和 S1 同时涉及转换意图，先统一在 Library 中的登记、确认和恢复流程。A2 复用 A1 的终态回执逻辑。R1 先实现目标校验，再处理 R2、R3。
2. 每项均先运行列出的过滤命令再改代码。补齐对应方案列出的竞态、权限和错误对照。保留 SQLite 单写者和生产同步设置，禁止持锁跨 IO 或异步等待。不得用扩大超时或提高后台并发掩盖失败。
3. 19 项新增检查和新增对照都通过后，按下列命令验收整个实施批次。最后一条只执行一次。对既有误删或覆盖的文件需据备份恢复，对重复记录须单独核对归属，修复代码不能重建已经丢失的文件字节。本文未对历史数据执行清理。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py pnpm --dir web lint
python3 scripts/with-build-lock.py pnpm --dir web typecheck
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py pnpm --dir web build
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast --show-progress=none --status-level=slow --final-status-level=fail
```
