# 第 34 轮 · 订阅完成判定与通知一致性修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　让同一轮的追踪状态、定时搜索、下一季创建和完成通知使用一致的入库事实，避免已知缺集却停搜，以及临时读取失败误清通知标记。

**架构**　completion 在锁外收集覆盖单元、Library 快照和文件状态，输出三态判定。只在通过当前性复核后写订阅和通知标记，锁外触发后续动作。保留已有的文件丢失事件恢复路径。

**技术栈**　Rust 2024、api、Store、Jobs、subscription_e2e。

**依据**　审查 `92eab65f...79a16d59`。[完成判定](../../../crates/api/src/completion.rs#L141-L191)、[状态发布](../../../crates/api/src/completion.rs#L207-L245)、[通知与清理](../../../crates/api/src/worker.rs#L288-L342)、[搜索定义](../../../crates/api/src/subscribe_job_sync.rs#L94-L109)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。每个任务先在公开行为边界复现失败，再实施并回归。仅提交该任务相关改动。不在 Subscribe guard 或 writer 内查外部目录、访问文件、发送通知或等待 Jobs。各数据库分别提交，复用现有任务同步与失败恢复。使用临时目录和注入的 Catalog。

## 复核重点

1. 开放区间剧集明确完结且全部入库后只通知一次。
2. 有新增缺集或 Library 事实失效时不能根据旧结果提前停搜、创建下一季或清理订阅。
3. 目录暂时不可用时保留已发通知标记，不重复通知。
4. 并发暂停、修改覆盖范围、删除和活动 Transfer 均保留既有保护。
5. wash_cut 达到覆盖时保留通知语义，持续追踪。普通订阅丢失文件后恢复搜索。

## 任务 1　P2 发布完成后第二次观察结果相反，状态与通知分离

静态审查。开放区间第一轮读到 Ended 和已入库的 E01、E02，mark_if_complete 写 completed、同步禁用搜索并尝试创建下一季。随后 worker 再次读取目录和文件。若此时目录新增缺少的 E03 或文件已丢，代码仅删除通知标记并返回。[current_is_unchanged](../../../crates/api/src/completion.rs#L196-L204)只检查 Subscribe，无法发现覆盖事实变化。[RSS](../../../crates/api/src/worker.rs#L244-L251)也跳过非活动订阅。没有额外恢复事件时，缺集可能一直不再搜索。临时读取失败也被布尔转换成相同的 false。

- [ ] 在 [fake_catalog.rs](../../../crates/api/tests/subscription_e2e/fake_catalog.rs#L49-L64) 增加可选的状态驱动响应，默认保持现状。用弱引用读取测试 Store 的追踪状态，活动时返回 Ended 和 E01、E02，观察到 completed 后返回 E01、E02、E03 或目录错误。读取前释放夹具锁。不要按调用次数切换或使用休眠。
- [ ] 在 [m4a_completed_state.rs](../../../crates/api/tests/subscription_e2e/m4a_completed_state.rs#L81-L110) 新增 `round34_completion_consistency`。先关闭自动删除，按既有流程完成前两集。轮次结束时断言 `assert_eq!(search_def_enabled(&h, id), Some(state_of(&h, id) == "active"))`，若已 completed 则 `assert_eq!(h.state.store().get_setting(&format!("subscribe.completed:{id}")).unwrap().as_deref(), Some("1"))`。下一轮显式复查已确认缺集时必须恢复 active 和启用搜索。另测既有通知标记遇到目录错误保持原值。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e m4a_completed_state -- --test-threads=4`，确认旧路径可留下 completed、禁用搜索且缺少通知标记的组合。用受控文件观察屏障增加一例，在观察结束前删除台账记录，断言不能发布过期完成结果。
- [ ] 在 `crates/api/src/completion.rs` 将普通轮次的判定收敛为一次 `CompletionCheck`，通过 [observe_subscribe_library_facts](../../../crates/api/src/subscribe_library_read.rs#L39-L91) 保留原始快照。文件检查区分不存在与 IO 失败。进入短决策段时复核 current_is_unchanged 及 `store.subscribe_snapshot_is_current(&obs.snapshot, &Default::default())`，过期时放弃本轮发布。任何必要的再次观察都必须在发布前完成。
- [ ] 让 `mark_if_complete` 返回已接受的 Subscribe 和本轮通知、同步标志。明确 Complete 才设置通知标记，普通 active 才切换到 completed。wash_cut 可以通知但保留 active。明确 Incomplete 时清除标记，已 completed 的订阅复用 [恢复逻辑](../../../crates/api/src/completion.rs#L396-L425)，避免递归获取 guard。Indeterminate 保留原追踪状态与标记。保持[确认丢失文件事件](../../../crates/api/src/completion.rs#L464-L475)的独立恢复策略。
- [ ] 删除 `crates/api/src/worker.rs` 在发布后的第二次 `units_on_disk` 调用。锁外使用接受结果同步 JobDef、创建下一季、发送通知。自动删除仍须通过 [活动 Transfer 和当前状态检查](../../../crates/api/src/completion.rs#L505-L529)，发现覆盖已变化或无法核实则禁止删除。
- [ ] 重跑定向命令，再执行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test subscription_e2e -- --test-threads=4`。在允许本地回环的环境验证上述五项，包含自动删除开关两种状态及通知幂等。
- [ ] 提交 `fix(api): publish subscription completion from one validated observation`。
