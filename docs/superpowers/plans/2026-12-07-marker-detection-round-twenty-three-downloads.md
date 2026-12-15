# 下载器任务删除、磁盘配额与配置退役修复方案

> 使用 Superpowers `executing-plans` 逐项实施。每项先通过公开接口写出失败测试，再修改实现，运行对应回归并独立提交。

**审查范围**　`feat/marker-detection` 的 `218be684`，相对 `origin/main` 的基点 `92eab65fba45ef0ff3a158dab955796bee93e4b0`。下文的 A、B 为两个独立的本地 Transmission 服务，K 为首次投递使用的 HTTP 幂等键。

**目标**　保留文件时继续计入刷流磁盘配额。删除任务时，把远端动作、本地归属和后续重放绑定到同一个下载器。退役前按实际待核实的操作读取记录。

**实现边界**　复用 Rust、axum、SQLite 以及已有的每下载器准入。HTTP/RPC 期间仅持有业务准入凭证，释放实际 SQLite writer 和 reader lease。用 `DynamicDownloader` 运行涉及默认路由的夹具，并通过 RPC 同步点控制顺序。测试放在 `download_service_remediation` 或 `boost_cleanup_safety` 已登记模块下。[磁盘预算与文件清理约定](../../adr/0013-wasm-plugin-runtime.md) · [仓库写入、读池和锁纪律](../../../AGENTS.md#关键位置)

## 1. 仅移除 Torrent 时保留刷流预算 · P1

**已复现**　占用 4,096 字节的做种任务经 `DELETE /api/v1/downloaders/tasks/{hash}?delete_files=false` 删除后，远端任务消失，夹具文件仍在，配额快照却返回 `used_bytes=0, retained_file_bytes=0`。另一个初态已是 `RetainedOnly`，远端已无任务且本地仍计 4,096 字节。重复 DELETE 同样把配额清零。`clean_boost_task_facts_for_hash` 无条件发布 `Cleaned`。

- [x] 在 `crates/api/tests/boost_cleanup_safety/` 加入上述两个 HTTP 用例。为做种任务准备真实的临时文件和可映射的下载器文件清单。操作后读 `get_boost_snapshot_facts`，同时断言文件的尺寸、远端任务数、`retained_file_bytes`、再次清理所需的文件清单。再覆盖已存在 `CleanupPlanned` 的重试，检查清理计划仍能执行。
- [x] 修改 `crates/api/src/http/subscriptions.rs` 的 `finalize_deleted_task_by_hash` 和 `clean_boost_task_facts_for_hash`。沿 `crates/api/src/http/downloaders/tasks.rs` 的调用链传递真实删除处置。对有刷流事实、只删任务的请求，在 RPC 前获取并持久化任务归属和文件清单，RPC 成功后按现有持久意图转为 `RetainedOnly`，把占用转入保留字节。已有 `RetainedOnly` 或 `CleanupPlanned` 的重试应保留原清单、预算和清理进度。可复用 `crates/api/src/download_service/plugin_command_delete.rs` 与 `crates/store/src/download_operations/boost_facts.rs`。
- [x] 检查按哈希删除、按 pending 移除以及订阅删除三个调用入口。调用者请求删除文件时，沿用已验证的宿主文件清理流程；下载器保护逻辑也可能保留文件。缺少文件已清除的证据时继续计费并保留恢复依据。验证 RPC 中途失败或完成后重启时可以重试。
- [x] 验收两次“只删任务”后都保留 4,096 字节。实际完成文件清理后，配额才降至零。普通无刷流事实的 Torrent 仍可删除。

## 2. 一次解析删除目标，贯穿 RPC 和本地记账 · P2

**已复现**　A、B 各有一个相同哈希的任务，默认下载器为 A。调用省略 `downloader_id` 的 DELETE，在 A 已收到 `torrent-remove` 时通过 PATCH 把默认值改成 B。DELETE 返回 200，远端任务数为 A=0、B=1，本地却记录 A=`Owned`、B=`Deleted`。省略 PATCH 的对照得到 A=`Deleted`、B=`Owned`。

- [x] 在 `crates/api/tests/download_service_remediation/` 的双 Transmission 夹具中加入上述用例。按每台下载器的 ID 和哈希读取归属。覆盖显式 A、默认 A 和稳定默认值，并核对两个操作后续各自的重放结果。
- [x] 修改 `crates/api/src/http/downloaders/tasks.rs` 的 `delete_task` 和 `run_downloader_action_then`。在远端调用前一次取得相互对应的下载器 ID 和具体客户端，让 owned worker 携带这两项执行 RPC 和 `finalize_deleted_task_by_hash`。参考 `crates/api/src/delivery.rs` 的冻结客户端路径，注意动态代理在下一次方法调用时可以重新选路。目标读取遇到 Store 错误时返回错误，保留配置确实为空时已有的运行时下载器语义。
- [x] 将同一做法用于 `remove_task` 中缺少 `pending.downloader_id` 的路径。身份查询、`remove_owned` 和最终记账都使用同一目标。验收时 B 的任务、归属和刷流配额都应保持调用前的值。

## 3. 远端任务删除与配置退役使用同一套准入 · P2

**已复现**　用 K 将任务投到 A。显式删除 A 上的任务，让 A 暂缓回复 `torrent-remove`，随后 DELETE A 的配置，再放行远端删除。两个 DELETE 均返回 200。此时 A、B 都没有任务，重放 K 也返回 200，B 仍然没有任务。现有退役流程在这次远端删除得到确认前写入 `downloader_retired_at`。

- [x] 在第 2 项夹具增加重叠与顺序执行两组测试。A 正在删除任务时，请求退役 A 应得到可重试响应。先完成任务删除，再退役 A、原样重放 K，应在 B 上出现一个任务。另设对照，仅退役配置且 A 的远端任务仍在时，重放 K 应读取原来的成功回执。
- [x] 在 `crates/api/src/management/state/download_ops.rs` 复用现有按 ID 的准入，让远端任务删除与普通投递一样排斥同一下载器的退役。第 2 项解析出的 ID 应与此凭证相同。凭证由执行远端删除和本地结算的 blocking worker 持有至结算结束。在取得凭证后复查目标配置。对称验证配置先进入退役时，任务删除不能向旧端点发出 RPC。
- [x] 让按哈希删除和按 pending 移除共享该保护，再核对订阅删除期间调用远端任务移除的路径。重复执行现有未决操作、显式撤销、复用操作退役测试。请求 A 等待远端期间，验证 B 上的操作能够完成。[锁纪律](../../../AGENTS.md#硬性规则)

## 4. 删除配置前只查询归属未决的历史操作 · P3

**已测量**　对同一下载器分别准备 1、64、1,024 条已成功 `Submitted` 的历史操作，三组均无 `Unproven` 归属。通过 DELETE 退役时，SQLite trace 分别记录到 1、64、1,024 次按标签查询归属。上述查询发生在该下载器独占退役准入期间。当前的 64 条分页只限制了单页操作数。

- [x] 在 `crates/api/tests/download_service_remediation/` 增加规模用例。固定未决数为零，改变成功历史量；再构造只有一条未决归属的场景。通过实际 DELETE 核对 SQL 执行次数和未决任务获得的处理结果。复用 `trace_v2`，并对目标查询检查 `vm_steps` 和查询计划。
- [x] 在 `crates/store/src/download_operations/` 增加按下载器分页的候选读取。用 `download_ownership` 与 `download_operations` 在 SQL 中关联下载器 ID、归属标签、操作 ID，仅返回 `Submitted`、尚未退役、归属为 `Unproven` 的操作。用稳定键分页，检查现有索引和执行计划，按实测需要增加针对未决归属的部分索引。
- [x] 把 `crates/api/src/download_service/reconcile_pre_delete.rs` 的 `settle_unproven_rollbacks_for_downloader` 接到候选读取。每批读取完释放 Subscribe reader，再查询远端并按现有 revision 检查结算。保留 Store 错误、远端不可证以及超过一页的真实未决操作的行为。
- [x] 验收零未决时，1,024 条已完成历史只需一次候选读取；加入真正未决的操作后，只有这些操作需要逐条核实。对另一下载器的大量成功历史重复测试。[统一读池约定](../../../AGENTS.md#关键位置)

## 验收命令

每项先以新增测试名运行单例，确认失败原因与上述观察一致。完成修复后运行对应套件。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 download_service_remediation -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_2 boost_cleanup_safety -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_1 downloader_remove_cancel -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p store --test download_operations -- --test-threads=4
```

四项均通过后运行一次 workspace 回归。

```sh
python3 scripts/with-build-lock.py --exclusive cargo nextest run --build-jobs 8 --test-threads 8 --workspace --no-fail-fast
```
