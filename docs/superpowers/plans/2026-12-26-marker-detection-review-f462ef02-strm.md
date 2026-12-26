# STRM 原地转换与在播会话保护 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 阻止过期上传结果或已冻结的 Library 删除原片，保证转换前已经开始的本地会话可以读完并提交停止事件。

**Architecture:** 准备文件时把同一个文件描述符上的来源证据与账本绑定。转换与删除意图在一个 Library 事务内落库，锁外复用现有清理流程。活跃会话通过精确的转换记录继续使用原文件，新会话使用 STRM。

**Tech Stack:** Rust 2024、Tokio、Axum、rusqlite、SQLite、Jellyfin HTTP Range。

**Spec:** [ADR-0014 的原地转换与取消约定](../../adr/0014-process-plugin-runtime.md#L45)、[ADR-0012 删除 Library](../../adr/0012-library-removal.md)、[ADR-0005 Jellyfin 播放](../../adr/0005-jellyfin-compatible-playback.md)、[插件动作时序](../../plugins/process-plugins.md#L49)。

## Global Constraints

- 基线为 `origin/main@92eab65f`，审查目标为 `feat/marker-detection@f462ef02`。本文只记录发现与后续实施步骤，不改变运行代码。项目尚未上线，直接调整当前模型和初始化 DDL，无升级、迁移、双读或兼容层。
- Rust 2024。SQLite 是唯一事实来源。读走目标库读池，写走该库唯一 writer。事务内复核版本，禁止嵌套 writer。锁不跨 `.await`、网络或文件 IO。跨库步骤按可重试方式设计。
- 在公开行为上先复现再改。生产 Rust 文件最多 800 行，单函数最多 120 行，测试文件最多 3000 行。复用已登记的测试模块。错误保留上下文并脱敏。
- 不引入插件签名、验签、密钥、信任库、配置 secrets 或端点委托密钥。保留包与资产 SHA-256、管理员鉴权、按包授权、权限检查和宿主管理的 Site 凭据隔离。
- 通过仓库构建锁运行命令，普通构建最多两组，每组 `-j4`，测试 `--test-threads=4`。在允许回环监听和子进程的本机执行，使用临时 Library、本机夹具和注入的服务，不连接真实网盘或下载器。
- 保留同一个 `file_id`、一条 Transfer 记录、`source_path`、媒体信息、收藏和续播。不得删除下载器硬链源、同名字幕或 NFO，不触发远程重测。
- 远程读取并发和媒体信息 worker 默认均为 1，范围 1–8，读取间隔默认 500 ms，范围 0–60000 ms。保留 Jellyfin 协议鉴权、用户可见性、设备与会话代次校验。

## Review Focus

1. 任务 1。即使省略上传大小或要求保留本地文件，也要拒绝源版本不符的转换。
2. 任务 1 和 5。准备文件与提交之间，源路径或目标路径被再次替换，保留后来者的内容。
3. 任务 2 和 4。提交后进程退出，重启后只在替代文件仍有效时清理获准的旧文件。
4. 任务 2。删库冻结或同路径被重新占用时，持久化待办也不能删除原片或新片。
5. 任务 3。两个设备在播时第一个停止不能中断第二个，未绑定会话和后续无关替换不能借旧版本取流。

---

## 文件职责和执行顺序

| 任务 | 修改范围 | 验收结果 |
| --- | --- | --- |
| 1 · P1 | `api/strm_transition` 的文件准备和条件提交 | 同大小替换仍识别冲突 |
| 2 · P1 | `store/library_write`、`pending_file_deletions` 和 `api/http/file_delete` | 所有实际删除都经过可撤销的删除意图 |
| 3 · P1 | Library 初始化结构、Store 播放事件、协议与 Web 取流 | 同一在播会话可继续，停止后正常回收 |
| 4 · P1 | 删除待办的目标身份与实体复查 | STRM 已消失或被替换时保留视频 |
| 5 · P1 | 磁盘暂存和提交失败回滚 | 同一路径的后来者不会被误删 |

任务 1 先确定原文件身份。任务 2 和任务 3 都消费这个身份，合并时复核同一个转换事务。任务 4 补充目标文件身份，任务 5 在回滚时复用。

## 复现准备

以下命令供实施时在干净的审查提交根目录运行一次。先核验再应用文末的测试补丁。若已应用，直接执行对应任务的测试命令。

```sh
plan="docs/superpowers/plans/2026-12-26-marker-detection-review-f462ef02-strm.md"
extract_review_tests() {
    sed -n '/^```diff$/,/^```$/p' "$plan" | sed '1d;$d'
}
extract_review_tests | git apply --check --whitespace=error -
extract_review_tests | git apply --whitespace=error -
```

测试补丁修改以下文件。

- [`crates/api/tests/strm_transition.rs:1`](../../../crates/api/tests/strm_transition.rs#L1)
- [`crates/api/tests/jellyfin/event_sources.rs:1`](../../../crates/api/tests/jellyfin/event_sources.rs#L1)

### Task 1 · P1 · 过期上传结果会删除同路径、同大小的新视频

**Files:**
- 修改 [`crates/api/src/strm_transition.rs:99`](../../../crates/api/src/strm_transition.rs#L99) 的身份采集、[磁盘准备](../../../crates/api/src/strm_transition.rs#L184)、[调用点](../../../crates/api/src/strm_transition.rs#L235) 和 [事务入口](../../../crates/api/src/strm_transition.rs#L345)。
- 复用 [`crates/library/src/source_observation.rs:117`](../../../crates/library/src/source_observation.rs#L117) 和 [同一文件描述符上的观察接口](../../../crates/library/src/source_observation.rs#L155)，保留 [`crates/store/src/library_write/strm_transition.rs:273`](../../../crates/store/src/library_write/strm_transition.rs#L273) 的账本校验。
- 测试 [`crates/api/tests/strm_transition.rs:16`](../../../crates/api/tests/strm_transition.rs#L16)。

**Interfaces:** 保持 `replace_with_strm(&ApiState, ReplaceWithStrmRequest) -> Result<ReplaceWithStrmOutcome, ReplaceWithStrmError>`。新增私有 `verified_local_source(path: &Path, expected: &domain::FileVersion, expected_size: Option<u64>) -> Result<LocalFileIdentity, ReplaceWithStrmError>`，从 `stage_strm_on_disk` 传入查询到的原版本。

**实测与原因**

A 已入库，上传期间同名文件由等长的 B 原子替换，尚未重扫。测试先确认 A 与账本版本相同、B 与之不同。旧请求仍返回 `Applied`，B 消失、STRM 出现、账本版本前进。准备阶段只比对长度，后面的删除校验却把 B 当成合法原片。Store 比较的两个版本都来自数据库，无法发现这次换片。

- [ ] 在附录用例 `review_f462_stale_upload_does_not_delete_new_bytes` 跑出失败，核对四项结果依次为冲突、保留 B、存在 STRM、版本未变。当前值 `(false, false, true, false)`，要求 `(true, true, false, true)`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_stale_upload --test-threads=4
```

- [ ] 增加 `stale_source_without_size_or_unlink_is_rejected`，遍历 `expected_size_bytes=None/Some(size)` 和 `delete_local=false/true`。每次使用新夹具，均断言冲突、B 内容未变、无 STRM、无待删除行。增加 `second_replacement_before_commit_is_preserved`，在准备后用已占用的 Library writer 同步阻塞提交，第二次交换源文件后放行，不能误删后来者。
- [ ] 在阻塞线程内先拒绝链接和非普通文件，打开源文件并从同一描述符取得 metadata。校验路径仍指向该对象，调用 `library::observe_open_source(path, &file, &metadata)`。在 `write_strm_atomic` 前按下列条件拒绝，文件系统错误按现有 NotFound、Io 区分处理。

```rust
if observed.source_version != expected.source_version
    || expected_size.is_some_and(|size| size != metadata.len())
{
    return Err(ReplaceWithStrmError::Conflict("local source changed".into()));
}
```

- [ ] 删除证据只从已核验的 metadata 构造。在排队进入写事务前再检查路径身份，事务内继续比较原 revision、来源和库配置。若排队期间再次换片，任务 2 的删除前身份复查必须保护 B。目标文件的回滚保护由任务 5 负责。
- [ ] 保留测试边界。若 B 已在动作到达前重新入库，仅凭路径和长度无法证明上传的是 A。需要覆盖这一情形时，给 [事件和动作](../../../crates/api/src/plugins/process/action_consumer.rs#L232) 同步传递宿主发布的文件 ID 与版本，按原值比较，另测 `rescanned_source_rejects_old_upload_version`。不能用 B 当前的版本倒填旧上传证据。
- [ ] 复跑下列用例，确认未换片时仍能完成原地转换、硬链源与附属文件保留。全绿后将本任务代码与测试归入 `fix(strm): verify the published source before replacement`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_stale_upload stale_source_without_size second_replacement_before_commit replace_with_strm_keeps_single replace_with_strm_rejects_size --test-threads=4
```

### Task 2 · P1 · 删库冻结后仍会执行闲置原片删除

**Files:**
- 修改 [`crates/store/src/library_write/strm_transition.rs:386`](../../../crates/store/src/library_write/strm_transition.rs#L386)、[`crates/store/src/pending_file_deletions/connection.rs:65`](../../../crates/store/src/pending_file_deletions/connection.rs#L65)、[`crates/api/src/strm_transition.rs:261`](../../../crates/api/src/strm_transition.rs#L261) 和 [直接删除分支](../../../crates/api/src/strm_transition.rs#L415)。
- 复用 [`crates/api/src/http/file_delete.rs:67`](../../../crates/api/src/http/file_delete.rs#L67)、[待办执行](../../../crates/api/src/http/file_delete.rs#L211)、[删除收口](../../../crates/api/src/http/file_delete.rs#L155) 及 [`crates/api/src/http/file_delete/claims.rs:11`](../../../crates/api/src/http/file_delete/claims.rs#L11)。冻结入口为 [`crates/api/src/library_lifecycle.rs:44`](../../../crates/api/src/library_lifecycle.rs#L44)。
- 测试 [`crates/api/tests/strm_transition.rs:1`](../../../crates/api/tests/strm_transition.rs#L1)。

**Interfaces:** `transition_file_to_strm` 继续接收 `Option<&DeferredLocalDeletion>`。将内部 `maybe_enqueue_deferred_deletion` 改名为 `record_local_deletion`，返回的 `Result<bool, StoreError>` 中布尔值仅表示当时是否存在在播会话。复用 `retry_queued_deletions_for(store: &Store, path: &str) -> Result<(), String>`。

**实测与原因**

在 Library 转换提交后用 Subscribe writer 门闩暂停路径重写，确认原片和 STRM 并存。调用删除入口，确认 `library_accepts_work=false` 后释放门闩。结果为 `Applied`，原片已消失。无活跃播放时数据库没有登记待办，API 等跨库步骤完成后直接删文件，绕过了已冻结检查。代码还存在提交后、删除前崩溃时无待办可恢复的窗口，这一项需再做故障测试。

- [ ] 运行 `review_f462_freeze_prevents_late_unlink`。预期先看到 `read(path).ok()` 为 `None`，要求为原始字节。门闩只在独立的测试线程内同步等待，有超时保护。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_freeze --test-threads=4
```

- [ ] 增加 `idle_strm_delete_survives_reopen`。通过 Store 公开转换入口提交后立即重开库，执行清理两次，断言原片只需首次清理，STRM 行和硬链源仍在。增加 `reopened_delete_respects_freeze_or_reuse`，重开前分别冻结或换入 B，清理后断言现有视频不变。
- [ ] 在转换事务里对每个 `delete_local=true` 请求登记一条 `exact_path` 意图。使用 `file_id=NULL`、原 `library_id`、`wait_for_playback_file_id`、原路径和任务 1 的大小、设备、inode、mtime。仅用 `active_local_playback_in_tx` 决定是否立即尝试处理。`delete_local=false` 不登记。
- [ ] 检查现有 `ON CONFLICT DO NOTHING` 的受影响行数。零行时复读同路径意图，只有同一库、同一旧文件和同一等待对象的等价意图可复用，否则回滚转换并返回冲突。禁止把其他任务的意图当作自己的删除许可。
- [ ] 去除 API 的直接 unlink 和失败后才补记的路径。事务提交后空闲文件在阻塞线程调用已有待办执行器，复用按路径的准入、当前意图核验、在播检测、冻结与路径归属检查和失败退避。已撤销或已处理的待办不可重新入队。重复请求遇到 `Duplicate` 时仍可由持久化队列恢复。保留既有 Subscribe 路径修正，不能嵌套两库 writer。
- [ ] 复跑下列命令，确认活跃播放时不消耗删除重试次数，冻结后原片保留，正常空闲时立即清理。全绿后将本任务归入 `fix(strm): persist and revalidate every local deletion`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_freeze idle_strm_delete reopened_delete active_local_playback replace_with_strm_rewrites --test-threads=4
```

### Task 3 · P1 · 已开始的 Jellyfin 会话在转换后取流 404，进度和停止事件失效

**Files:**
- 修改 [`crates/store/src/schema/v1/library.sql:348`](../../../crates/store/src/schema/v1/library.sql#L348)、[`crates/store/src/library_write/strm_transition.rs:232`](../../../crates/store/src/library_write/strm_transition.rs#L232)、[`crates/store/src/playback/event.rs:233`](../../../crates/store/src/playback/event.rs#L233) 和 [续播版本选择](../../../crates/store/src/playback/event.rs#L345)。检查 [`crates/store/src/playback/event/session.rs:314`](../../../crates/store/src/playback/event/session.rs#L314) 的会话替换逻辑。
- 在 [`crates/store/src/playback.rs:14`](../../../crates/store/src/playback.rs#L14) 登记新增的 `crates/store/src/playback/strm_session.rs`，集中解析有效转换。
- 修改 [`crates/api/src/media_server_provider/sync_operations.rs:186`](../../../crates/api/src/media_server_provider/sync_operations.rs#L186)、[`crates/api/src/media_server_provider/playback.rs:87`](../../../crates/api/src/media_server_provider/playback.rs#L87)、[`crates/api/src/http/playback/session.rs:386`](../../../crates/api/src/http/playback/session.rs#L386)。保留 [`crates/api/src/media_server_provider/items.rs:99`](../../../crates/api/src/media_server_provider/items.rs#L99) 的普通源匹配和 [`crates/media-server/src/routes/media/playback.rs:325`](../../../crates/media-server/src/routes/media/playback.rs#L325) 的拒绝路径。
- 测试 [`crates/api/tests/jellyfin/event_sources.rs:25`](../../../crates/api/tests/jellyfin/event_sources.rs#L25)、[`crates/api/tests/strm_transition.rs:1`](../../../crates/api/tests/strm_transition.rs#L1)。

**Interfaces:** 新增 `Store::active_strm_local_source(&self, user: domain::UserId, device: &str, session: &str) -> Result<Option<domain::LibraryFile>, StoreError>`。返回带原路径和旧版本、仅供验证该会话的文件视图。读池入口和事件写事务调用同一连接级判定，禁止 writer 内再开 reader。

**实测与原因**

Jellyfin 会话开始后，Range 请求返回 `206` 和 `0123`。转换明确返回 `deferred_local_deletion=true`，文件也仍在。用同一设备、MediaSourceId 与 PlaySessionId 再取流却得到 `404`。随后 3 秒和 5 秒的进度、停止事件都没更新续播，活动会话仍在，历史记录为零。协议层要求当前账本版本，拦住了已绑定的旧源。Store 允许任意更高 STRM 版本的宽松判断不能解决入口问题。Web 取流存在同类检查，这一侧需另做回归。

- [ ] 运行 `review_f462_playing_across_strm`，检查顺序为 HTTP 状态、进度毫秒数、会话是否结束、续播毫秒数、历史条数。当前 `(404, 1000, false, 1000, 0)`，应为 `(206, 3000, true, 5000, 1)`，响应仍为 `0123`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin -- review_f462_playing --test-threads=4
```

- [ ] 增加 `strm_two_devices_drain_last_local_session`。两个设备开始后转换，首个停止并驱动清理后另一个仍能 Range，最后一个停止后方可删。增加 `strm_bound_stream_rejects_unrelated_source`，覆盖伪造设备、未开始的会话、无会话、撤销设备、管理员结束、后续另一轮换片和同路径文件被替换，均不能读到旧文件或改写新进度。增加 `web_session_survives_strm_transition` 检查 Web 已绑定会话与新会话的取流目标。
- [ ] 在 `playback_sessions` 增加可空的 `strm_local_path`、`strm_target_revision`、`strm_target_source_version`，约束为同空或同有值。原会话的 `file_id/file_revision/source_version` 保留原身份。在转换事务内只为匹配原文件版本的活跃本地会话记录旧路径和本次目标版本，无论是否删除本地文件。新会话或代次替换清空三列，会话删除时自动清除。不要修改所有旧签发记录。
- [ ] 取流和事件先走正常路径。仅当旧版来源不匹配且存在确切的活动会话时，按用户、设备、会话 ID、代次、条目及覆盖单元、原来源与目标版本关联。复查 Library 可读、配置未变、文件已发布及设备未撤销。取流时对已打开文件按任务 1 校验原身份，失败即拒绝。无会话的新请求继续走 STRM。
- [ ] 事件写入和 `write_unit_facts` 共用事务内核实的目标版本，删除仅依据前缀和更大 revision 放行的分支。停止事件在移除会话前取得目标版本，按新版本更新进度，沿用序号去重，重复停止只记一次历史。任务 2 的队列等待所有本地会话结束。
- [ ] 复跑以下组，确认活跃会话读到原字节、普通换片仍拒绝过期来源。全绿后将本任务归入 `fix(playback): keep active local sessions bound across STRM replacement`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test jellyfin -- event_sources:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- strm_two_devices strm_bound_stream web_session_survives active_local_playback replace_with_strm_rewrites --test-threads=4
```

### Task 4 · P1 · 延迟清理时 STRM 已经消失，仍会删除仅存的本地视频

**Files:**
- 修改 [`crates/api/src/strm_transition.rs:244`](../../../crates/api/src/strm_transition.rs#L244) 和 [`crates/store/src/library_write/strm_transition.rs:33`](../../../crates/store/src/library_write/strm_transition.rs#L33)，把本次写出的目标证据传给 [`crates/store/src/pending_file_deletions/connection.rs:65`](../../../crates/store/src/pending_file_deletions/connection.rs#L65)。
- 复用 [`crates/store/src/pending_file_deletions.rs:68`](../../../crates/store/src/pending_file_deletions.rs#L68) 的 `RequiredDeletionTarget` 和 [`crates/api/src/http/file_delete.rs:37`](../../../crates/api/src/http/file_delete.rs#L37) 的目标核验，调整 [目标消失的处理](../../../crates/api/src/http/file_delete.rs#L257)。
- 测试 [`crates/api/tests/strm_transition.rs:250`](../../../crates/api/tests/strm_transition.rs#L250)，沿用真实 `Playing`、`Stopped` 的夹具。

**Interfaces:** 为 `DeferredLocalDeletion` 增加 `require_target: crate::RequiredDeletionTarget`。将 `enqueue_deferred_strm_local_deletion_in_tx` 接收的旧文件身份参数收拢为 `target: &DeferredLocalDeletion`。被删对象是旧 MKV，必须留存的对象是本次写出的 STRM。两者身份分开保存。

**实测与原因**

实测开始本地播放后转换，先确认有删除待办且 STRM 已生成。用公开事件提交真实停止，移除 STRM，再执行到期清理。原始 MKV 也被删除，两个本地路径均不存在。当前待办只带旧文件身份和等待会话 ID，没有填已有的 `require_target_*` 列。播放结束后，删除执行器因此没有核验替代文件。此复现未连接网盘，无法据此推断远端副本状态。

- [ ] 运行 `review_f462_missing_strm_keeps_deferred_movie`。当前读取 MKV 得到 `None`，目标是原始字节仍完整可读。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_missing_strm --test-threads=4
```

- [ ] 增加 `strm_target_replaced_before_drain_preserves_movie`，以同大小但不同身份的 STRM 替换目标，分别走闲置立即清理和活动会话结束后的清理。两者都应保留视频及新 STRM。增加 `strm_target_probe_error_retries_without_unlink`，临时读取失败保留待办，恢复原目标后可重试。
- [ ] 在锁外完成 STRM 写入和观察时，使用同一已打开的普通文件记录路径、长度、设备、inode 和纳秒 mtime。将证据与本次观察得到的 STRM 版本一同传入转换事务。禁止在清理时才从当前目标重新生成预期身份。
- [ ] 复用任务 2 的持久待办，填入 [`crates/store/src/schema/v1/library.sql:501`](../../../crates/store/src/schema/v1/library.sql#L501) 的五列 `require_target_*`。清理前复查替代文件仍属于本次转换，匹配目标文件 ID、路径、版本和实体。目标缺失、已被替换或账本改指其他来源时撤销原删除许可，保留视频并记录原因。临时 IO 失败保留待办走退避。对 STRM 使用普通撤销逻辑，保留附属文件去重原有的引用恢复行为。
- [ ] 复跑新旧对照，目标完整的正常停止仍清理旧片，目标失效时不会误删。全绿后归入 `fix(strm): require the replacement file before deleting a local copy`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_missing_strm strm_target_ active_local_playback replace_with_strm_rewrites --test-threads=4
```

### Task 5 · P1 · 写库失败时按路径回滚，误删其他写入者的新 STRM

**Files:**
- 修改 [`crates/api/src/strm_transition.rs:128`](../../../crates/api/src/strm_transition.rs#L128)、[观察失败清理](../../../crates/api/src/strm_transition.rs#L205) 和 [两条提交失败清理路径](../../../crates/api/src/strm_transition.rs#L372)。复用 [`crates/api/src/http/file_delete/claims.rs:11`](../../../crates/api/src/http/file_delete/claims.rs#L11) 的路径准入。
- 在新增的 `crates/api/src/strm_transition/staged_file.rs` 封装暂存文件的身份校验，测试 [`crates/api/tests/strm_transition.rs:1`](../../../crates/api/tests/strm_transition.rs#L1)。写入准入上限参照 [`crates/api/src/http/store_wait.rs:28`](../../../crates/api/src/http/store_wait.rs#L28)。

**Interfaces:** 复用任务 4 产生的目标身份。增加内部 `struct StagedStrm { identity: store::RequiredDeletionTarget, observation: library::SourceObservation }`，以及 `fn rollback_if_owned(staged: &StagedStrm) -> Result<bool, ReplaceWithStrmError>`。返回 true 仅表示本次创建的目标确实被清理。

**实测与原因**

先占用测试 Library 的 writer。确认本次 STRM 已写出且提交正在等锁，随后原子换入内容不同的 STRM。当前请求返回 `Busy`，账本版本和原视频未变，换入的 STRM 却消失了。两条错误路径都直接按路径删除，期间未确认文件是否仍属于当前请求。

- [ ] 运行 `review_f462_rollback_preserves_replaced_strm`。失败点为 `rollback deleted a different STRM`，要求后来写入的 URL 字节完整保留。使用现有 1 秒 writer 准入时限，不能放宽超时。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_rollback --test-threads=4
```

- [ ] 增加 `strm_rollback_removes_only_own_stage`，同样让提交失败但不替换目标，确认只清理本次新建的 STRM。再测等价 URL、不同 inode 的后来者也不得删除。增加 `strm_publish_never_clobbers_racing_destination`，在创建临时文件后让另一写入者先生成目标，断言其字节原样保留。
- [ ] 在临时文件仍打开时取得身份，保证同目录发布不会覆盖竞争者已创建的目标。可使用同目录暂存文件的独占硬链接发布后清理私有临时名，文件系统不支持时安全失败。不要使用先检查存在性再无条件覆盖的组合。若暂存身份无法建立，仅清理自己生成的临时名。
- [ ] 把三处回滚统一到同一个阻塞线程 helper。重新取得路径准入令牌，核对文件类型、设备、inode、长度、mtime 和内容来源，确认无其他提交认领目标后才能清理。名称缺失按幂等处理。身份变化、读失败、提交结果未明时先保留文件并记录可诊断信息，不能无条件 unlink。外部写入者不受进程内准入约束，对无法证明归属的路径采取保留策略。
- [ ] 复跑下列用例，验证只有本次创建的目标会被清理。全绿后归入 `fix(strm): limit rollback to the file created by this transition`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 -- review_f462_rollback strm_rollback strm_publish --test-threads=4
```


## 合并验收

- [ ] 先运行本方案的对照组。检查过滤结果中每个预期用例都出现，所有新增断言通过，旧场景没有回归。

```sh
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test api_suite_4 --test jellyfin -- strm_transition:: event_sources:: --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 --locked -p api --test library_media_info_refresh -- playback_deadline --test-threads=4
```

- [ ] 全部方案实施完后，从仓库根目录统一跑一次最终检查。当前分支的 [`docs/plugins/process-plugins.md:449`](../../../docs/plugins/process-plugins.md#L449) 有两个尾随空格用于 Markdown 换行，分支差异检查会报错。若需清零，单独换成显式 `<br>`，保留渲染效果，勿混入功能修改。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py cargo clippy -j4 --all-targets -- -D warnings
python3 scripts/with-build-lock.py --exclusive cargo test -j8 --workspace --no-fail-fast -- --test-threads=8
git diff --check
git diff --cached --check
```

- [ ] 只在实施获得授权且验证通过后，按任务拆分提交对应代码和回归测试。开发方案留在本地，不提交、不推送。

## 附录 · 已执行的复现测试

审查时从 `f462ef02` 导出隔离副本，使用该提交的 Cargo 产物和 `rustc --test` 编译测试模块。合并套件只加载相关模块。附录保留 5 个新增诊断用例，均在目标断言处失败。下文补丁只针对已登记的测试文件。正文另列的扩展场景留待实施时编写。

<details>
<summary>展开仅含测试的补丁</summary>

```diff
diff --git a/crates/api/tests/strm_transition.rs b/crates/api/tests/strm_transition.rs
--- a/crates/api/tests/strm_transition.rs
+++ b/crates/api/tests/strm_transition.rs
@@ -381,3 +381,293 @@
     assert!(!mkv_path.exists());
     assert!(store.list_pending_file_deletions().unwrap().is_empty());
 }
+
+#[test]
+fn review_f462_stale_upload_does_not_delete_new_bytes() {
+    let fix = PresenceFixture::new();
+    let rel = "Changed/Changed.mkv";
+    let (lib_id, file_id, path, _, size) = seed_local_movie(&fix, rel, false);
+    let before = fix
+        .state
+        .store()
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    assert_eq!(
+        before.file.version.source_version,
+        library::observe_source(&path).unwrap().source_version
+    );
+    let replacement = vec![0x51; size as usize];
+    let other = path.with_extension("new");
+    std::fs::write(&other, &replacement).unwrap();
+    std::fs::rename(&other, &path).unwrap();
+    assert_ne!(
+        before.file.version.source_version,
+        library::observe_source(&path).unwrap().source_version
+    );
+    let out = tokio::runtime::Runtime::new()
+        .unwrap()
+        .block_on(replace_with_strm(
+            &fix.state,
+            ReplaceWithStrmRequest {
+                library_id: lib_id,
+                root_id: None,
+                relative_path: rel.into(),
+                strm_url: STRM_URL.into(),
+                delete_local: true,
+                expected_size_bytes: Some(size),
+            },
+        ));
+    let current = fix
+        .state
+        .store()
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    assert_eq!(current.file.file_id, file_id);
+    assert_eq!(
+        (
+            matches!(out, Err(ReplaceWithStrmError::Conflict(_))),
+            std::fs::read(&path).ok().as_ref() == Some(&replacement),
+            path.with_extension("strm").exists(),
+            current.file.version == before.file.version
+        ),
+        (true, true, false, true),
+        "{out:?}"
+    );
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_f462_freeze_prevents_late_unlink() {
+    use std::time::Duration;
+    let fix = PresenceFixture::new();
+    let rel = "Freeze/Freeze.mkv";
+    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
+    let original = std::fs::read(&path).unwrap();
+    let store = fix.state.store();
+    let (held_tx, held_rx) = std::sync::mpsc::channel();
+    let (release_tx, release_rx) = std::sync::mpsc::channel();
+    let blocker = store.clone();
+    let worker = std::thread::spawn(move || {
+        blocker.with_writer(store::Db::Subscribe, |_| {
+            held_tx.send(()).unwrap();
+            let _ = release_rx.recv_timeout(Duration::from_secs(5));
+            Ok(())
+        })
+    });
+    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
+    let state = fix.state.clone();
+    let task = tokio::spawn(async move {
+        replace_with_strm(
+            &state,
+            ReplaceWithStrmRequest {
+                library_id: lib_id,
+                root_id: None,
+                relative_path: rel.into(),
+                strm_url: STRM_URL.into(),
+                delete_local: true,
+                expected_size_bytes: Some(size),
+            },
+        )
+        .await
+    });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while store.writer_waiters(store::Db::Subscribe) == 0 {
+            tokio::time::sleep(Duration::from_millis(5)).await;
+        }
+    })
+    .await
+    .expect("waiting for Subscribe");
+    assert!(path.is_file() && path.with_extension("strm").exists());
+    assert!(
+        store
+            .resolve_strm_transition_target(lib_id, None, rel)
+            .unwrap()
+            .is_strm
+    );
+    let removal =
+        api::library_lifecycle::start_library_removal(&fix.state, &lib_id.to_string()).unwrap();
+    assert!(!store.library_accepts_work(&lib_id.to_string()).unwrap());
+    release_tx.send(()).unwrap();
+    worker.join().unwrap().unwrap();
+    let out = task.await.unwrap();
+    assert_eq!(
+        std::fs::read(&path).ok(),
+        Some(original),
+        "frozen before unlink: {} {out:?}",
+        removal.operation_id
+    );
+}
+
+#[test]
+fn review_f462_missing_strm_keeps_deferred_movie() {
+    let fix = PresenceFixture::new();
+    let (lib_id, file_id, mkv_path, _dl_src, size) =
+        seed_local_movie(&fix, "SubMovie/SubMovie.mkv", false);
+    let store = fix.state.store();
+    let cov = store.file_coverage_by_id(file_id).unwrap().unwrap();
+    let user_id = UserId::new();
+    store
+        .insert_user(&domain::User {
+            id: user_id,
+            login: format!("sub-{user_id}"),
+            enabled: true,
+            role: domain::UserRole::Member,
+        })
+        .unwrap();
+
+    let session_id = store
+        .issue_play_session(
+            user_id,
+            "web-1",
+            file_id,
+            cov.file.media_id,
+            domain::UnitKey::WHOLE,
+            &cov.file.version,
+            1000,
+        )
+        .unwrap();
+    let playing = store::playback::BoundPlaybackEvent {
+        user_id,
+        device_id: "web-1".into(),
+        session_id,
+        generation: 1,
+        event_sequence: Some(1),
+        item: domain::TypedItemId::Work(cov.file.media_id),
+        source_id: domain::PhysicalSourceId {
+            file_id,
+            revision: cov.file.version.revision,
+        },
+        source_version: cov.file.version.source_version.clone(),
+        position_ms: Some(50_000),
+        duration_ms: Some(3_600_000),
+        audio_track: None,
+        subtitle_track: None,
+        paused: false,
+        playback_rate: 1.0,
+        rate_bps: 0,
+        client: Some("web".into()),
+        device_name: None,
+        client_version: None,
+        play_method: Some("DirectPlay".into()),
+        event_type: store::playback::PlaybackEventType::Playing,
+    };
+    assert_eq!(
+        store.commit_playback_event(&playing, 1_000_000).unwrap(),
+        store::playback::EventOutcome::Applied
+    );
+
+    let rt = tokio::runtime::Runtime::new().unwrap();
+    let outcome = rt
+        .block_on(replace_with_strm(
+            &fix.state,
+            ReplaceWithStrmRequest {
+                library_id: lib_id,
+                root_id: None,
+                relative_path: "SubMovie/SubMovie.mkv".into(),
+                strm_url: STRM_URL.into(),
+                delete_local: true,
+                expected_size_bytes: Some(size),
+            },
+        ))
+        .unwrap();
+    assert!(matches!(
+        outcome,
+        ReplaceWithStrmOutcome::Applied {
+            deferred_local_deletion: true,
+            ..
+        }
+    ));
+
+    let original = std::fs::read(&mkv_path).unwrap();
+    let strm = mkv_path.with_extension("strm");
+    assert!(strm.is_file());
+    assert!(
+        store
+            .file_deletion_pending(mkv_path.to_str().unwrap())
+            .unwrap()
+    );
+    let stopped = store::playback::BoundPlaybackEvent {
+        event_sequence: Some(2),
+        position_ms: Some(90_000),
+        paused: true,
+        event_type: store::playback::PlaybackEventType::Stopped,
+        ..playing
+    };
+    assert_eq!(
+        store.commit_playback_event(&stopped, 1_010_000).unwrap(),
+        store::playback::EventOutcome::Applied
+    );
+
+    std::fs::remove_file(&strm).unwrap();
+    assert!(!store.has_active_local_playback_session(file_id).unwrap());
+    api::strm_transition::retry_queued_deletions_for_test(&fix.state).unwrap();
+    assert_eq!(
+        std::fs::read(&mkv_path).ok(),
+        Some(original),
+        "missing STRM must not leave the library without the original movie"
+    );
+}
+
+#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
+async fn review_f462_rollback_preserves_replaced_strm() {
+    use std::time::Duration;
+    let fix = PresenceFixture::new();
+    let rel = "Replaced/Replaced.mkv";
+    let (lib_id, _, path, _, size) = seed_local_movie(&fix, rel, false);
+    let dest = path.with_extension("strm");
+    let other = path.with_extension("incoming");
+    let other_bytes = b"https://example.invalid/different-source";
+    std::fs::write(&other, other_bytes).unwrap();
+    let store = fix.state.store();
+    let before = store
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    let (held_tx, held_rx) = std::sync::mpsc::channel();
+    let (release_tx, release_rx) = std::sync::mpsc::channel();
+    let blocker = store.clone();
+    let worker = std::thread::spawn(move || {
+        blocker.with_writer(store::Db::Library, |_| {
+            held_tx.send(()).unwrap();
+            let _ = release_rx.recv_timeout(Duration::from_secs(6));
+            Ok(())
+        })
+    });
+    held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
+    let state = fix.state.clone();
+    let task = tokio::spawn(async move {
+        replace_with_strm(
+            &state,
+            ReplaceWithStrmRequest {
+                library_id: lib_id,
+                root_id: None,
+                relative_path: rel.into(),
+                strm_url: STRM_URL.into(),
+                delete_local: true,
+                expected_size_bytes: Some(size),
+            },
+        )
+        .await
+    });
+    tokio::time::timeout(Duration::from_secs(3), async {
+        while !dest.is_file() || store.writer_waiters(store::Db::Library) == 0 {
+            tokio::time::sleep(Duration::from_millis(5)).await;
+        }
+    })
+    .await
+    .expect("waiting for Library writer after staging STRM");
+    assert_eq!(std::fs::read_to_string(&dest).unwrap().trim(), STRM_URL);
+    std::fs::rename(&other, &dest).unwrap();
+    let out = task.await.unwrap();
+    release_tx.send(()).unwrap();
+    worker.join().unwrap().unwrap();
+    assert!(matches!(out, Err(ReplaceWithStrmError::Busy(_))), "{out:?}");
+    let after = store
+        .resolve_strm_transition_target(lib_id, None, rel)
+        .unwrap();
+    assert_eq!(after.file.version, before.file.version);
+    assert!(path.is_file());
+    assert_eq!(
+        std::fs::read(&dest).ok(),
+        Some(other_bytes.to_vec()),
+        "rollback deleted a different STRM"
+    );
+}
diff --git a/crates/api/tests/jellyfin/event_sources.rs b/crates/api/tests/jellyfin/event_sources.rs
--- a/crates/api/tests/jellyfin/event_sources.rs
+++ b/crates/api/tests/jellyfin/event_sources.rs
@@ -666,3 +666,108 @@
         );
     }
 }
+
+#[tokio::test]
+async fn review_f462_playing_across_strm() {
+    let f = Fixture::new();
+    let info = f.info("").await;
+    let source = info["MediaSources"][0]["Id"].as_str().unwrap();
+    let sid = info["PlaySessionId"].as_str().unwrap();
+    f.event("", "/Sessions/Playing", Some(source), Some(sid), 10_000_000)
+        .await;
+    assert_eq!(f.state().0.unwrap().position_ms, 1_000);
+    let range = || {
+        f.app.clone().oneshot(
+            Request::get(format!(
+                "/Videos/{}/stream?MediaSourceId={source}&PlaySessionId={sid}",
+                f.item
+            ))
+            .header("authorization", "Bearer admin-token")
+            .header("X-Emby-Device-Id", DEVICE)
+            .header("range", "bytes=0-3")
+            .body(Body::empty())
+            .unwrap(),
+        )
+    };
+    let before = range().await.unwrap();
+    assert_eq!(before.status(), StatusCode::PARTIAL_CONTENT);
+    assert_eq!(
+        to_bytes(before.into_body(), 1024).await.unwrap().as_ref(),
+        b"0123"
+    );
+    let path = f._tmp.path().join("matrix.mkv");
+    let entry = f
+        .store
+        .file_coverage_by_path(&path.display().to_string())
+        .unwrap()
+        .unwrap();
+    let state = ApiState::new(
+        Store::open(f._tmp.path().join("data")).unwrap(),
+        "admin-token".into(),
+        RegistrySnapshot::builtin().unwrap(),
+        Arc::new(NoFetch),
+        Arc::new(MemoryDownloader::new(f._tmp.path().join("stage"))),
+    )
+    .unwrap();
+    let outcome = api::strm_transition::replace_with_strm(
+        &state,
+        api::strm_transition::ReplaceWithStrmRequest {
+            library_id: entry.file.library_id,
+            root_id: Some(
+                f.store
+                    .list_library_roots()
+                    .unwrap()
+                    .into_iter()
+                    .find(|root| root.path == f._tmp.path())
+                    .unwrap()
+                    .id,
+            ),
+            relative_path: "matrix.mkv".into(),
+            strm_url: "https://example.invalid/play/review".into(),
+            delete_local: true,
+            expected_size_bytes: Some(16),
+        },
+    )
+    .await
+    .unwrap();
+    assert!(matches!(
+        outcome,
+        api::strm_transition::ReplaceWithStrmOutcome::Applied {
+            deferred_local_deletion: true,
+            ..
+        }
+    ));
+    assert!(path.exists());
+    let after = range().await.unwrap();
+    let status = after.status();
+    let bytes = to_bytes(after.into_body(), 65536).await.unwrap();
+    f.event(
+        "",
+        "/Sessions/Playing/Progress",
+        Some(source),
+        Some(sid),
+        30_000_000,
+    )
+    .await;
+    let progress = f.state().1.unwrap().position_ms;
+    f.event(
+        "",
+        "/Sessions/Playing/Stopped",
+        Some(source),
+        Some(sid),
+        50_000_000,
+    )
+    .await;
+    let (active, unit, logs) = f.state();
+    assert_eq!(
+        (
+            status,
+            progress,
+            active.is_none(),
+            unit.unwrap().position_ms,
+            logs.len()
+        ),
+        (StatusCode::PARTIAL_CONTENT, 3_000, true, 5_000, 1)
+    );
+    assert_eq!(bytes.as_ref(), b"0123");
+}
```

</details>
