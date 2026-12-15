# 标记诊断查询与采样报告修复方案

> 使用 Superpowers `executing-plans` 逐项实施。每项先在 `marker_standalone_control` 的真实 HTTP 入口增加失败测试，再实现并运行对应对照。

**目标**　让整季轮询只加载每个文件选中的探测记录，让任务报告准确反映实际测到的输入字节和实际采用的采样模式。

**审查版本**　`feat/marker-detection` 的 `2b4ee8bc`，比较基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。本地夹具使用 axum、SQLite 和可控制输出的声纹引擎。

## 1. 先按文件及版本选取有效记录，再加载完整载荷 · P2

**复现**　同一个 48 集 Library 请求，每集分别造 1、20、50、100 次探测历史。HTTP 都只返回 48 集，但 SQLite 向 Rust 交付的完整探测记录分别是 48、960、2,400、4,800 条。`load_latest_probe_units_chunk` 先读出每条历史的采样计划和检测结果 JSON，再在 Rust 中逐条筛选。诊断页重复轮询会重复这笔开销。

- [x] 扩展 `crates/api/tests/marker_standalone_control/diagnostics_scale.rs`。固定 48 个目标文件，改变这些文件自身的历史量。通过现有 HTTP GET 和 SQLite trace 统计数据库实际交付的完整探测行，排除其他诊断查询。断言两次请求输出相同的有效诊断、每个目标最多交付一份完整探测载荷。大量造数使用现有测试专用同步设置。
- [x] 在 `crates/store/src/probe_tasks/diagnostics_batch.rs` 保留每批 128 个目标和当前 Library 快照。用带 `(file_id, revision, source_version)` 的批量输入关联候选。按 `fingerprint_control.rs` 中 `latest_probe_unit_for_ledger_version` 的资格条件选记录，包括结果内嵌版本和普通媒体信息任务的排除条件。每个文件先选出一个 rowid，优先 `queued/running`，同优先级取最大 `u.rowid`，再按选定 rowid 读取完整列。没有合格记录的文件仍应出现在原 HTTP 响应中。[统一读池约定](../../../AGENTS.md#关键位置)
- [x] 使用现有 `EXPLAIN QUERY PLAN` 与 `vm_steps` 夹具比较修改前后，分别增加目标文件的历史和无关文件的历史。检查候选定位能用上索引，再按测得的扫描情况决定是否调整索引。覆盖活动记录早于已结束记录、job ID 乱序、旧文件版本、无效 JSON、多文件单元以及超过 128 个目标的情况。验收以返回行数、选中记录、查询次数与执行步数为准。

## 2. 输入字节完整性按实际采集计算 · P2

**复现**　三集共六次采集。六次均返回未知字节且 `measurement_complete=false` 时，任务诊断却报告 `input_bytes=null, measurement_complete=true`。三次各 64 字节完整、三次未知时，接口报告 `192, true`。六次均为 64 字节且完整时，接口正确报告 `384, true`。现有聚合累加任意已知字节，完整性标志却只取决于持久化尝试日志能否读取。[输入流量字段约定](../../testing/marker-accuracy-runbook.md)

- [x] 在 `crates/api/tests/marker_standalone_control.rs` 所属模块复用三集检测夹具。通过 `/markers/detect` 发起任务，等它结束，读取同一任务的诊断。按上述三组输入分别断言 `(null, false)`、`(null, false)`、`(384, true)`。额外覆盖已知零字节且完整，以及有部分字节数但该次标为不完整。
- [x] 修改 `crates/api/src/http/marker_control/render.rs` 的 `probe_job_json_enriched`，让 `input_bytes` 和 `measurement_complete` 共用一次判定。只有已收齐尝试记录且每次都有已知输入字节、明确标为完整时，才发布完整总量。`probe_manager/timings.rs` 的 `persisted_attempts_complete` 仅参与判断记录是否齐全。复用 `CaptureMetrics` 对输入字节的定义，避免混入解码后的输出字节。
- [x] 对无 timing 快照、日志读取失败、仍在采集和仅缓存命中分别建立用例。活动任务避免提前宣告最终总量，空尝试列表本身不能证明流量为零。只有另有证据确认本次无输入读取时才允许发布准确的零。与 `docs/testing/marker-accuracy-runbook.md` 的未知值约定核对。

## 3. 已结束任务的采样模式取自任务记录 · P3

**复现**　让两集检测保持排队，随后通过 `/probe/fingerprint/cancel` 取消。读取这个已结束的任务得到 `sampling_mode=adaptive`。把全局设置改为 `full_window` 后再次 GET，相同任务 ID、相同取消状态却显示 `full_window`。该任务没有采样计划，`render.rs` 每次渲染都改从当前设置取值。

- [x] 在现有 `crates/api/tests/marker_standalone_control` 测试模块增加“排队、取消、两次 GET”的用例，两次读取之间修改设置。对于从未采样的终态，两次均应返回 `sampling_mode=null`。另让一项任务实际开始采样，再改设置，诊断应继续显示持久化计划的模式。
- [x] 在 `probe_job_json_enriched` 先读任务单元的采样计划。终态任务没有持久化计划时使用现有可空字段。将对全局配置的读取限制在确有需要展示预计模式的活动任务。验证当前 UI 可正常省略空模式，并用实际有计划的任务覆盖标签渲染。

## 验收命令

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 diagnostics_scale -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 marker_standalone_control -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store -- --test-threads=4
```

两份方案均实施完成后按仓库约定执行一次最终回归。

```sh
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
