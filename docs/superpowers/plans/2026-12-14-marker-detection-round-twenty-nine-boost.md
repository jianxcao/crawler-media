# 第 29 轮 · Boost 模拟运行的字段与决策修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　模拟结果不回显站点下载地址，并准确解释清理计划占用与预算不足后的候选选择。

**架构**　候选 ID 在构造预览对象时统一筛选。模拟和真实轮次共用清理资格判断，预算按当前真实轮次的停止规则推演。真实提交继续按校验后的种子大小执行原子预留。

**技术栈**　Rust 2024、serde_json、SQLite、现有 Boost HTTP 夹具和本地种子桩。

**依据**　静态审查 `92eab65f...fd7f5b8f`。[预览字段契约](../../plugins/ui-and-api.md#L252)、[上一轮方案](2026-12-14-marker-detection-round-twenty-eight-boost.md)、[预留检查](../../../crates/store/src/download_operations/boost.rs#L195-L229)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。模拟运行不添加任务、不生成清理令牌、不删除文件，不使用真实站点或下载器。保留 1 MiB 结果上限、truncated、候选顺序和估算标记。下列测试均在 `crates/api/tests/builtin_boost_cycle/round28.rs` 注册新子模块 `round28/round29.rs` 后写入子模块，以 `use super::*` 复用现有夹具。每项先执行对应过滤命令看到预期失败，实施后重跑。

## 复核重点

1. RSS guid 恰好与下载 URL 相同，结果中不包含 URL 和查询参数，见任务 1。
2. 本地拒绝、Hook 丢弃、入选三条路径均执行同一字段检查，见任务 1。
3. 清理计划到期秒等于当前秒，尚不能被自动清理接管，见任务 2。
4. 计划过期仍有 H&R 或 Library 引用，继续保护，见任务 2。
5. 大候选先超预算与先超磁盘下限，对后续小候选的影响不同，见任务 3。

## 任务 1　P2 防止预览的 torrent_id 包含下载地址

[RSS 解析](../../../crates/indexer/src/parse.rs#L140-L147)无法提取 id 时保留原文，[示例配置](../../../crates/indexer/src/profiles/demo.yaml#L49-L50)使用 guid。[预览](../../../crates/api/src/plugins/boost/cycle_preview.rs#L155-L251)三处直接复制 torrent.id。[结果编码](../../../crates/api/src/plugins/boost/cycle_preview.rs#L367-L399)只控制长度。如果 guid 是含临时票据的下载 URL，管理员操作结果里就会持久保留该地址。

- [ ] 写 `round29_preview_id`，用 `make_dry_run_torrent` 构造 ID 和 enclosure 均为 `https://tracker.invalid/download?ticket=fixture-29` 的候选，使用本地 Provider。分别走普通入选、HR 拒绝和 Hook 过滤。通过 `run_boost_cycle_cmd` 和重新读取 operation 验证完整响应，另保留普通 ID `ok-1` 对照。

```rust
let result = &op["result"];
assert!(!result.to_string().contains("fixture-29"));
assert!(!result.to_string().contains("tracker.invalid"));
assert!(result["preview"]["candidates"][0]["torrent_id"].is_null());
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round29_preview_id -- --test-threads=4`，预期响应仍含原始票据。
- [ ] 在 `crates/api/src/plugins/boost/cycle_preview.rs` 新增私有 `preview_torrent_id(t: &Torrent) -> Option<String>`。建议只保留 1–128 字节 ASCII 字母、数字、下划线和短横线组成且不等于 enclosure 的普通 ID。其余返回 None，不从地址截取或复制查询串。三类候选共用同一构造函数，保持内部去重键和下载来源不变。把该展示规则写入 `docs/plugins/ui-and-api.md`。
- [ ] 增加路径、编码 URL、空值、过长值、普通 ID 和截断结果测试。复跑并提交 `fix(boost): omit URL-shaped identifiers from run previews`。

## 任务 2　P2 尚在有效期的计划被显示为可自动清理

[模拟分类](../../../crates/api/src/plugins/boost/cycle_preview.rs#L290-L300)把 cleanup_planned 与 retained_only 等同。[真实轮次](../../../crates/api/src/plugins/boost/cycle_submit.rs#L198-L204)和 [Store](../../../crates/store/src/download_operations/boost_facts.rs#L537-L549)要求原计划严格过期。

- [ ] 写 `round29_cleanup_window`，通过 `seed_retained_task_with_file` 建立 HR=false 的保留任务，再调用 `prepare_boost_cleanup_plan` 创建 600 秒有效计划，开启自动清理。运行 dry_run，断言 `assert_eq!(task["decision"], "retained")`，标明原因 `cleanup_plan_active`。验证原计划和文件未改变。
- [ ] 用任务 1 命令过滤 `round29_cleanup_window`，预期返回 eligible_for_cleanup。
- [ ] 在 `crates/api/src/plugins/boost/cycle_submit.rs` 提取 `pub(super) fn cleanup_state_eligible(tf: &BoostTaskFactRecord, now: i64) -> bool`，复用原条件 `RetainedOnly || (CleanupPlanned && expires_at.is_some_and(|t| t < now))`。真实轮次直接调用。预览在保护项判断之后使用相同函数，缺少计划事实或截止时间时保守保留并给出原因。
- [ ] 通过固定时刻的公开 Store 计划准备接口验证截止秒相等、过期一秒两个边界。对比模拟与真实轮次，补测过期但受保护、自动清理关闭、普通可清理任务。复跑并提交 `fix(boost): respect active cleanup plans in dry runs`。

## 任务 3　P2 超预算后预览仍选中后续小候选

[预览循环](../../../crates/api/src/plugins/boost/cycle_preview.rs#L194-L227)跳过超预算项后继续选择。[真实预留](../../../crates/api/src/download_service/boost.rs#L366-L380)返回 quota 拒绝，[提交循环](../../../crates/api/src/plugins/boost/cycle_submit.rs#L419-L425)立即停止。即使候选大小与最终校验值完全相同，两边也会得出不同的入选数。

- [ ] 写 `round29_budget_stop`，用两个本地种子响应给出不同哈希和大小，Provider 顺序固定为 4096、1024 字节，保证与元信息一致。预算 2048 字节，磁盘和名额充足，关闭自动清理。相同初始条件下先 dry_run 再真实运行。断言 `assert_eq!(dry["result"]["preview"]["selected_count"], live["result"]["added"])` 且均为 0。
- [ ] 用任务 1 命令过滤 `round29_budget_stop`，预期模拟选中第二个、实际添加零个。
- [ ] 在 `crates/api/src/plugins/boost/cycle_preview.rs` 的 `preview_candidates` 中记录本轮是否已因预计字节预算不足停止。首个超额项保留 `estimated_budget_exceeded`，后续项标记 `skipped / round_stopped_by_budget`，不增加已选数和磁盘占用。保持磁盘不足时跳过单项、未知大小时注明估算的原规则。文档说明这是按当前候选顺序的预测。
- [ ] 加测小项在前、恰好等于预算、仅磁盘不足和名额耗尽。运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 builtin_boost_cycle -- --test-threads=4`。提交 `fix(boost): mirror quota stop decisions in candidate previews`。
