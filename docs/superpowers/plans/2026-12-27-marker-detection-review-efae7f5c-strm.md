# STRM 转换期间的扫描、整理与播放进度 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 原地切换后保留唯一文件身份、Subscribe 的路径与评分，并让旧本地会话的进度和播放历史一致。

**Architecture:** 把待删除路径和待改写事实视为 Library 中已存在的持久操作。普通扫描和整理分别检查它们的所有权，播放事件复用事务内已核实的 STRM 目标版本。

**Tech Stack:** Rust 2024、SQLite、API 集成测试、Store 集成测试。

**Spec:** [AGENTS.md](../../../AGENTS.md)、[docs/adr/0008-sqlite-system-of-record.md](../../../docs/adr/0008-sqlite-system-of-record.md)、[docs/adr/0014-process-plugin-runtime.md](../../../docs/adr/0014-process-plugin-runtime.md)、[docs/adr/0005-jellyfin-compatible-playback.md](../../../docs/adr/0005-jellyfin-compatible-playback.md)。

## Global Constraints

- 审查范围为 `origin/main@92eab65f...feat/marker-detection@efae7f5c`。以下均为待实施步骤，当前只交付方案，不改产品代码、不提交。
- 从仓库根目录执行命令。先用公开接口重现，再做最小修复，最后复跑新用例与原有对照。每条过滤命令必须命中目标用例，0 项不算通过。
- SQLite 是唯一事实来源。读走读池，每库一个 writer，写事务内复核准入。禁止嵌套 writer 或持锁跨 `.await`、网络或文件 IO。跨库操作必须可恢复。
- 不加兼容层或迁移垫片。生产 Rust 文件最多 800 行，函数最多 120 行，测试文件最多 3000 行。普通构建和测试一律用仓库包装器，最多并发两组，临时文件放在 `/tmp`。
- 不降低实际删除前对原件、替代文件、来源版本和活动会话的校验。保留硬链做种源、同名 NFO 和字幕。工作线程与远程读取默认并发各 1，远程间隔 500 ms。

---

## Review Focus

[审查总览](2026-12-27-marker-detection-review-efae7f5c-index.md) · [复现补丁和运行记录](2026-12-27-marker-detection-review-efae7f5c-reproductions.md)

| 编号 | 优先级 | 触发时机 | 预期不变量 |
|---|---|---|---|
| S1 | P1 | 本地播放未结束，转为 STRM 后手动扫描 | MKV 只用于已有会话，不产生第二个文件身份 |
| S2 | P1 | 目标已确认，Subscribe 路径改写尚未完成就整理 | 不能丢失原路径对应的订阅事实和评分 |
| S3 | P2 | 老会话 Stop 未携带时长 | 续播时长、已看状态、播放次数和历史一致 |

### Task S1 · P1 · 手动扫描把在播的旧文件重新入库

**证据**　[转换确认](../../../crates/store/src/library_write/strm_transition/intent.rs#L447)将同一 file_id 绑定到 STRM。旧路径的[延迟删除记录](../../../crates/store/src/pending_file_deletions/connection.rs#L74)用 `file_id = NULL` 与 `wait_for_playback_file_id` 保留仍在读取的 MKV。[扫描规划](../../../crates/api/src/watch_ledger.rs#L75)只排除整理路径。旧 MKV 已无行可复用，规划会分配新 ID。[批量发布](../../../crates/store/src/scan_probe_obligations/connection.rs#L72)继续写入覆盖、探测义务和出站事件。[删除重试](../../../crates/api/src/http/file_delete.rs#L145)见到 `(None, Some(_))` 后按路径换主放弃删除。这会让旧副本和新 STRM 同时存在。

**实测**　`SubMovie/SubMovie.mkv` 识别置信度过低，会被[扫描器](../../../crates/library/src/watch/walker.rs#L177)直接跳过。用 `SubMovie (2024)/SubMovie (2024).mkv` 复测，在同一批中另放一部可识别的电影。扫描完成后另一部电影正常登记，STRM 保留原 ID，MKV 得到第二个 ID。Stop 并触发删除重试后，结果为 `(Some(新 ID), 文件仍在, 待删除 0 条)`。

**Files**　改 `crates/api/src/watch_ledger.rs`、`crates/store/src/scan_probe_obligations.rs` 和 `crates/store/src/scan_probe_obligations/{connection,watch}.rs`。复用 [file_deletion_pending](../../../crates/store/src/pending_file_deletions.rs#L131) 和 [ensure_path_not_pending_deletion](../../../crates/store/src/pending_file_deletions.rs#L12)。测试扩展 `crates/api/tests/strm_transition.rs` 和 `crates/store/tests/strm_transition.rs`。

- [ ] 将 [已有真实 Stop 用例](../../../crates/api/tests/strm_transition.rs#L282) 的夹具提取成 `check_deferred_with_scan(scan: bool)`，保留原用例调用 false，新增 `review_efae_scan_during_deferred_delete` 调用 true。新增分支用带年份的相对路径，`seed_local_movie` 和 `current_req` 传入完全相同的值。在第二个 `drop(sub_db)` 后、发送 Stop 前记录扫描结果。保留 Stop 后触发到期删除的原有步骤。

```rust
let mut duplicate = None;
if scan {
    let other = fix.root.join("Other (2025)/Other (2025).mkv");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"fake-video-bytes-for-strm-transition").unwrap();
    rt.block_on(fix.scan_and_wait_completed(&fix.library_id));
    assert!(store.file_coverage_by_path(other.to_str().unwrap()).unwrap().is_some());
    let shadow = store.file_coverage_by_path(mkv_path.to_str().unwrap()).unwrap();
    duplicate = shadow.map(|c| c.file.file_id);
    let current = store.file_coverage_by_path(&expected_strm).unwrap().unwrap();
    assert_eq!(current.file.file_id, file_id);
    assert!(mkv_path.is_file());
}
```

- [ ] 跑红。检查拒绝原因是旧路径出现新行或 Stop 后仍残留 MKV。在 `retry_queued_deletions_for_test` 后断言 `assert_eq!((duplicate, mkv_path.exists(), store.list_pending_file_deletions().unwrap().len()), (None, false, 0))`。同批的另一部电影必须正常登记且不产生 partial。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_scan_during_deferred_delete -- --test-threads=4
```

- [ ] 在 `plan_paths_with_intake_pins` 和 `plan_video_paths` 的复用、识别、创建 Media 之前，以规范路径检查待删除记录。普通扫描跳过，显式带 Watch 所有权凭据的发布按既有冲突语义拒绝，不把未发布的目标报告为成功。不要仅查询到期删除，正在播放时未到期的意图同样持有路径。

```rust
// 普通扫描分支，path 是当前视频路径
if store.file_deletion_pending(&path.to_string_lossy()).map_err(|e| e.to_string())? {
    tracing::debug!(path = %path.display(), "跳过等待清理的扫描路径");
    continue;
}
```

- [ ] 在 `record_scanned_files` 的 Library 写事务内重新检查同一路径。将 `file_deletion_pending` 中的 SQL 判断下沉为接受 `&rusqlite::Connection` 的共享查询，读路径与写事务均调用它，不在 writer 中另借读连接。待删除且有显式 Watch proof 的行返回 Protected。普通扫描跳过后再执行 `media_kind`、文件插入、观测、覆盖和探测义务。
- [ ] 让批量发布返回实际成功的 `Vec<domain::LedgerId>`。让调用方构造按 file_id 关联的可选出站事件，在写事务里只发布已登记行的事件。现有 [filter_map](../../../crates/api/src/watch_ledger.rs#L406) 可能省略部分事件，禁止靠压缩后数组下标配对。在 `ObservedScanFiles::record` 中仅把已发布行的路径附加到返回值，保留原本复用的行。同步更新两个入口和所有调用方。

```rust
// 每个批次内，将 Store 返回的成功集合用于过滤本次新增路径
let accepted: std::collections::HashSet<_> = published_ids.into_iter().collect();
inserted.extend(batch.iter().filter(|r| accepted.contains(&r.file_id))
    .map(|r| std::path::PathBuf::from(&r.path)));
```

- [ ] 复跑命令并覆盖扫描观察后才登记删除、多个根、硬链、同名替换、`delete_local=false`。原文件真实换主时仍要保留新文件，撤销旧意图后的下一轮扫描可以正常登记。禁止删除 `queued_path_was_reused` 的保护。后续实施可单独提交 `fix(store): exclude deletion-owned paths from scan publication`。

### Task S2 · P1 · 订阅事实改写完成前整理 STRM 会丢失原评分

**证据**　[确认事务](../../../crates/store/src/library_write/strm_transition/intent.rs#L469)记入 `pending_strm_fact_rewrites` 并移除 `pending_strm_transitions`。此时 Subscribe 写入可能因忙或重启而滞后。[整理准入](../../../crates/store/src/library_write/rename_guard.rs#L27)只看后者。若此时把 A.strm 改成 B.strm，[整理改写](../../../crates/store/src/library_write/rename_durable.rs#L249)只匹配 A.strm，订阅事实却仍指向 A.mkv。随后[恢复流程](../../../crates/api/src/strm_transition/recovery.rs#L339)发现当前路径与记录的 A.strm 不符，进入[撤销删除并清理旧事实](../../../crates/api/src/strm_transition/recovery.rs#L391)的分支。

**实测**　确认后仍有 1 条待改写记录，`begin_file_rename` 接受了整理。恢复后再读取电影订阅事实，原评分 88 对应的整条记录缺失。

**Files**　改 `crates/store/src/library_write/rename_guard.rs` 和 `crates/store/src/schema/v1/library.sql`。核对三个现有调用点 `rename/connection.rs:18`、`rename_intent/connection.rs:96` 和 `rename_durable/connection.rs:35`。测试放在 `crates/api/tests/strm_transition/f7_controls.rs`，该模块已有 [订阅夹具](../../../crates/api/tests/strm_transition/f7_controls.rs#L23) 与 [历史整理对照](../../../crates/api/tests/strm_transition/f7_controls.rs#L706)。

- [ ] 新增 `review_efae_rename_during_fact_rewrite`。下面用例在旧实现允许整理时继续执行到用户可见的最终事实，避免仅断言中间状态。新实现应先拒绝、恢复完成后再允许同一整理。

```rust
#[test]
fn review_efae_rename_during_fact_rewrite() {
    let fix = PresenceFixture::new();
    let (fid, old, target) = committed_for_review(&fix);
    let s = fix.state.store();
    let file = s.file_coverage_by_id(fid).unwrap().unwrap().file;
    let sid = "a227ac29-97e2-4ab1-9855-735b9d587335";
    insert_movie_subscribe(&s, file.library_id, file.media_id, sid, "active", &old, 88);
    s.confirm_committed_strm_transition("tx-staged-ctrl", true, false).unwrap();
    assert_eq!(s.list_pending_strm_fact_rewrites(10).unwrap().len(), 1);
    let dest = target.with_file_name("Moved.strm");
    let result = s.begin_file_rename(fid, &file.version, &target, &dest, 2000);
    let blocked = matches!(&result, Err(store::StoreError::Protected(_)));
    if let Ok(request) = result { let _ = s.apply_file_rename(&request, 2001).unwrap(); }
    api::strm_transition::drain_strm_fact_rewrites(&fix.state).unwrap();
    if blocked {
        let request = s.begin_file_rename(fid, &file.version, &target, &dest, 2002).unwrap();
        let _ = s.apply_file_rename(&request, 2003).unwrap();
    }
    let facts = s.load_subscribe_facts(sid.parse().unwrap()).unwrap();
    let fact = facts.get(None, None).expect("lost movie fact after rename");
    assert_eq!(fact.path.as_deref(), dest.to_str());
    assert_eq!(fact.score, 88);
    assert!(blocked);
}
```

- [ ] 执行下列命令。预期整理在事实改写前即被允许，最终事实缺失或路径错误。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 review_efae_rename_during_fact_rewrite -- --test-threads=4
```

- [ ] 在现有 Library 事务中，将 `ensure_no_pending_strm_transition` 的持有条件扩展为以下两张表。返回可识别的 Protected，提示稍后重新整理。保留对目标已被其他文件真实占用的恢复逻辑，不放宽版本校验。无需在此处持有 Subscribe writer。

```sql
SELECT EXISTS(SELECT 1 FROM pending_strm_transitions WHERE file_id = ?1)
    OR EXISTS(SELECT 1 FROM pending_strm_fact_rewrites WHERE file_id = ?1)
```

- [ ] [初始定义](../../../crates/store/src/schema/v1/library.sql#L567) 的 `pending_strm_fact_rewrites_file` 只覆盖 `next_retry_at_ms > 0`。把该索引直接改为覆盖全部 `file_id` 的索引，保证刚创建、尚未退避的记录也能按文件定位。复查按到期时间调度的独立索引不变。
- [ ] 复跑上述测试、`review_0da_rename_guards` 与 `review_0da_merge_pending_rewrite`。增加跨 Library、同根快速整理、Subscribe 暂忙后恢复和其他文件可正常整理的用例。事实处理完成后仍有旧文件待删除时，必须继续核验替代文件路径与身份；若目标已移动，按既有规则保护原件。后续实施可独立提交 `fix(store): guard renames through STRM fact settlement`。

### Task S3 · P2 · 旧会话缺省时长导致已看状态与播放日志矛盾

**证据**　[切换事务](../../../crates/store/src/library_write/strm_transition.rs#L408)已将续播记录重绑到目标版本。[旧会话校验](../../../crates/store/src/playback/event.rs#L240)确认源和目标的完整对应关系，返回 `strm_target`。但[时长判断](../../../crates/store/src/playback/event_duration.rs#L58)仍拿旧源版本与新绑定做比较，[写进度](../../../crates/store/src/playback/event/connection.rs#L65)才使用新版本。[播放单元](../../../crates/store/src/playback/event.rs#L388)用空时长覆盖原值，[归档](../../../crates/store/src/playback/event/session.rs#L240)却还能使用会话保存的时长。

**实测**　旧会话在 5,200,000 ms 停止，原时长为 5,400,000 ms。数据库返回 `(None, false, 0, true)`，依次为播放单元时长、已看标志、播放次数和历史完成标志。相同流程中显式携带时长的原用例通过。

**Files**　改 `crates/store/src/playback/event_duration.rs` 和 `crates/store/src/playback/event/connection.rs`。测试扩展 `crates/store/tests/strm_transition.rs:475–613`，保留原用例。

- [ ] 将 [DirectPlay 夹具](../../../crates/store/tests/strm_transition.rs#L475) 提取为 `check_direct_play_stop(omit_duration: bool)`，原用例传 false。新增 `review_efae_stop_after_strm_without_duration` 传 true，初次 Playing 时长 5,400,000 ms，转换后用同一旧会话发送以下 Stop 并检查公开查询。

```rust
let stopped = store::playback::BoundPlaybackEvent {
    event_sequence: Some(2), position_ms: Some(5_200_000), duration_ms: None,
    paused: true, event_type: store::playback::PlaybackEventType::Stopped, ..playing
};
assert_eq!(store.commit_playback_event(&stopped, 1_010_000).unwrap(),
    store::playback::EventOutcome::Applied);
let unit = store.unit_state(user_id, media.id, -1, -1).unwrap().unwrap();
let logs = store.list_logs(10, None, None, None, 1010, Some(user_id)).unwrap();
assert_eq!(logs.len(), 1);
assert_eq!((unit.duration_ms, unit.played, unit.play_count, logs[0].completed),
           (Some(5_400_000), true, 1, true));
```

- [ ] 执行下列命令。预期播放单元丢失时长且未计为已看，日志却已完成。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_4 review_efae_stop_after_strm_without_duration -- --test-threads=4
```

- [ ] 给 `effective_event_duration` 增加参数 `strm_target: Option<&(i64, String)>`，传入本次事务已经验证的 `strm_target.as_ref()`。保留事件给出的正时长优先，其后使用以下判断。不得仅凭相同 file_id 继承异源时长。

```rust
let previous = previous?;
let (rev, source) = match strm_target {
    Some((rev, source)) => (*rev, source.as_str()),
    None => (event.source_id.revision, event.source_version.as_str()),
};
let same = previous.file_id == event.source_id.file_id.to_string()
    && previous.revision == rev
    && previous.source_version == source
    && previous.timeline == TimelineMode::FullFile.as_str();
previous.duration_ms.filter(|d| same && *d > 0)
```

- [ ] 把同一个有效时长传给单元更新、完成计数和会话归档。复跑原测试和新测试，再覆盖转换后先 Progress 后 Stop 均不带时长、显式正时长、另一版本、重复 Stop 与旧会话已关闭。重复 Stop 不得增加次数。后续实施可单独提交 `fix(store): retain duration for verified local sessions after STRM transition`。

## 模块验收

- [ ] 两套全部通过，并检查扫描和整理均未改变探测默认值，未放宽删除前的文件身份校验。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p store --test store_suite_4 strm_transition:: -- --test-threads=4
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 strm_transition:: -- --test-threads=4
```
