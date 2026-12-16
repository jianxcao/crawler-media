#[path = "support/mod.rs"]
mod support;

use axum::http::StatusCode;
use support::library_presence::PresenceFixture;

#[test]
fn claimed_scan_finishes_after_runtime_stops_before_task_is_polled() {
    use std::time::{Duration, Instant};
    let fix = PresenceFixture::new();
    std::fs::write(fix.root.join("Movie1 (2024).mkv"), b"video").unwrap();
    let signature = fix.scope_signature();
    let op = fix
        .state
        .store()
        .enqueue_scan(&fix.library_id, &signature, &[], 1000)
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        fix.state.scan_coordinator.trigger_next(&fix.state);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let status = fix
                .state
                .store()
                .scan_operation(&op.id)
                .unwrap()
                .unwrap()
                .status;
            if status != store::ScanOperationStatus::Queued {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("scan was not claimed");
    });
    drop(runtime);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        let status = fix
            .state
            .store()
            .scan_operation(&op.id)
            .unwrap()
            .unwrap()
            .status;
        if !status.is_active() || Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status, store::ScanOperationStatus::Completed);
    assert_eq!(fix.state.store().list_file_coverage().unwrap().len(), 1);
}

#[tokio::test]
async fn scan_returns_202_with_operation_id_and_polls() {
    let fix = PresenceFixture::new();

    let (status, res) = fix
        .request(
            "POST",
            &format!("/api/v1/libraries/{}/scan", fix.library_id),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(res["ok"], true);
    assert_eq!(res["data"]["queued"], true);

    let op_id = res["data"]["operation_id"]
        .as_str()
        .expect("must return operation_id");

    // Poll operation status
    let (poll_status, poll_res) = fix
        .request(
            "GET",
            &format!(
                "/api/v1/libraries/{}/scan-operations/{}",
                fix.library_id, op_id
            ),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(poll_status, StatusCode::OK);
    assert_eq!(poll_res["ok"], true);
    assert_eq!(poll_res["data"]["operation_id"], op_id);
}

#[tokio::test]
async fn cancel_scan_does_not_break_subsequent_library_work_leases() {
    let fix = PresenceFixture::new();

    // 1. Enqueue scan
    let (status, res) = fix
        .request(
            "POST",
            &format!("/api/v1/libraries/{}/scan", fix.library_id),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let op_id = res["data"]["operation_id"].as_str().unwrap();

    // 2. Cancel scan with wrong library id -> 404
    let (wrong_status, _) = fix
        .request(
            "POST",
            &format!(
                "/api/v1/libraries/wrong-lib-id/scan-operations/{}/cancel",
                op_id
            ),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(wrong_status, StatusCode::NOT_FOUND);

    // 3. Cancel scan with correct library id -> 200
    let (cancel_status, cancel_res) = fix
        .request(
            "POST",
            &format!(
                "/api/v1/libraries/{}/scan-operations/{}/cancel",
                fix.library_id, op_id
            ),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(cancel_status, StatusCode::OK);
    assert_eq!(cancel_res["ok"], true);

    // 3b. 取消是幂等的：同一个操作再取消一次仍须 200（cancelled=false），不是 404。
    let (again_status, again_res) = fix
        .request(
            "POST",
            &format!(
                "/api/v1/libraries/{}/scan-operations/{}/cancel",
                fix.library_id, op_id
            ),
            Some(&fix.admin_token),
        )
        .await;
    assert_eq!(
        again_status,
        StatusCode::OK,
        "重复取消必须幂等: {again_res}"
    );
    assert_eq!(again_res["data"]["cancelled"], false);

    // 4. Critical: library work lease must NOT be permanently broken!
    let lease_res = fix.state.acquire_library_work(&fix.library_id);
    assert!(
        lease_res.is_ok(),
        "Canceling a scan must not freeze the library permanently"
    );

    // 5. Subsequent scan must be accepted and **actually complete** — a
    //    cancelled shared control would leave it failed/partial.
    let next_res = fix.scan_and_wait_completed(&fix.library_id).await;
    assert_eq!(next_res["status"], "completed");
}

/// P2-3 端到端：**两次独立 operation** 之间的文件变化必须被识别。
///
/// operation A 扫完即清空 `scan_seen`；随后普通文件内容变化、`.strm` URL 换成同 size
/// 同 mtime 的另一条；operation B 对该路径没有断点，只能靠 durable 源版本证明它变了。
/// 变化必须让派生探测事实失效并重挂 durable probe 义务，同时**复用**既有台账行。
#[tokio::test]
async fn cross_operation_change_invalidates_derived_facts() {
    let fix = PresenceFixture::new();
    let mkv = fix.root.join("Movie1 (2024).mkv");
    let strm = fix.root.join("Movie2 (2024).strm");
    std::fs::write(&mkv, b"v1").unwrap();
    std::fs::write(&strm, "https://example.invalid/video_a").unwrap();
    let strm_len = std::fs::metadata(&strm).unwrap().len();
    let strm_mtime = std::fs::metadata(&strm).unwrap().modified().unwrap();
    let sig = fix.scope_signature();

    // operation A：真实扫描，登记台账并记录 durable 源版本；终态后 scan_seen 被清空。
    let op_a = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &sig, &[], 1000)
            .unwrap()
    };
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done_a = fix.wait_scan_terminal_op(&op_a.id).await;
    assert_eq!(
        done_a.status,
        store::ScanOperationStatus::Completed,
        "{:?}",
        done_a.report
    );

    // 变化前的基线：探测义务已了结、派生探测事实存在。
    let (mkv_id, strm_id) = {
        let store = fix.state.store();
        let guard = store.as_ref();
        let rows = guard.list_file_coverage().unwrap();
        assert_eq!(rows.len(), 2, "operation A 必须登记两个文件");
        seed_probe_baseline(guard, &rows)
    };

    // 文件变化：mkv 内容变长；strm 换成同长度 URL 并把 mtime 恢复成原值。
    std::fs::write(&mkv, b"v1-changed-content").unwrap();
    std::fs::write(&strm, "https://example.invalid/video_b").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&strm)
        .unwrap()
        .set_modified(strm_mtime)
        .unwrap();
    let after = std::fs::metadata(&strm).unwrap();
    assert_eq!(after.len(), strm_len, "测试前提：URL 长度未变");
    assert_eq!(
        after.modified().unwrap(),
        strm_mtime,
        "测试前提：mtime 未变"
    );

    // operation B：全新 operation，没有任何该路径的 scan_seen 断点。
    let op_b = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &sig, &[], 2000)
            .unwrap()
    };
    assert_ne!(op_a.id, op_b.id, "A 已终态，B 必须是新 operation");
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done_b = fix.wait_scan_terminal_op(&op_b.id).await;
    assert_eq!(
        done_b.status,
        store::ScanOperationStatus::Completed,
        "{:?}",
        done_b.report
    );
    assert_eq!(
        done_b.report["scanned"], 2,
        "两个变化文件都必须重新处理: {}",
        done_b.report
    );

    let store = fix.state.store();
    let guard = store.as_ref();
    let rows = guard.list_file_coverage().unwrap();
    assert_eq!(rows.len(), 2, "变化文件必须复用既有台账行，不得重新入库");
    for id in [mkv_id, strm_id] {
        assert!(
            rows.iter().any(|row| row.file.file_id == id),
            "台账行身份必须保持不变（{id}）"
        );
        assert!(
            guard.get_file_meta(&id.to_string()).unwrap().is_none(),
            "变化后派生探测事实必须失效（{id}）"
        );
    }
    let obligations = guard.scan_probe_obligations(100).unwrap();
    for (label, id) in [("普通文件", mkv_id), (".strm", strm_id)] {
        let obligation = obligations
            .iter()
            .find(|obligation| obligation.ledger_id == id)
            .unwrap_or_else(|| {
                panic!("{label} 变化后必须重挂 durable probe 义务: {obligations:?}")
            });
        assert_eq!(obligation.reason, "scan_changed", "{label}");
    }
}

#[tokio::test]
async fn cross_operation_origin_only_strm_change_preserves_derived_facts() {
    let fix = PresenceFixture::new();
    let strm = fix.root.join("Movie2 (2024).strm");
    std::fs::write(&strm, "http://127.0.0.1:8082/api/302?fileid=42&spaceId=115").unwrap();
    let sig = fix.scope_signature();

    let op_a = fix
        .state
        .store()
        .enqueue_scan(&fix.library_id, &sig, &[], 1000)
        .unwrap();
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done_a = fix.wait_scan_terminal_op(&op_a.id).await;
    assert_eq!(done_a.status, store::ScanOperationStatus::Completed);

    let (strm_id, version_before) = {
        let store = fix.state.store();
        let guard = store.as_ref();
        for obligation in guard.scan_probe_obligations(100).unwrap() {
            assert!(
                guard
                    .ack_scan_probe_obligation_if_current(&obligation)
                    .unwrap()
            );
        }
        let rows = guard.list_file_coverage().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        let tracks = library::Tracks {
            video: Some(library::VideoTrack {
                codec: Some("hevc".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        guard
            .put_file_meta_versioned(
                &row.file.file_id.to_string(),
                &tracks,
                Some(&row.file.version.source_version),
                Some(1_000),
            )
            .unwrap();
        (row.file.file_id, row.file.version.clone())
    };

    // Only change origin (scheme + host + port + whitespace), altering byte length & mtime.
    std::fs::write(
        &strm,
        "https://proxy.example.com/api/302?fileid=42&spaceId=115\r\n",
    )
    .unwrap();

    let op_b = fix
        .state
        .store()
        .enqueue_scan(&fix.library_id, &sig, &[], 2000)
        .unwrap();
    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done_b = fix.wait_scan_terminal_op(&op_b.id).await;
    assert_eq!(done_b.status, store::ScanOperationStatus::Completed);

    let store = fix.state.store();
    let guard = store.as_ref();
    let row = guard.file_coverage_by_id(strm_id).unwrap().unwrap();
    assert_eq!(row.file.version, version_before, "仅换域名不得推进源版本");
    assert!(
        guard.get_file_meta(&strm_id.to_string()).unwrap().is_some(),
        "仅换域名必须保留已探测的媒体信息"
    );
    assert!(
        guard.scan_probe_obligations(100).unwrap().is_empty(),
        "仅换域名不得重挂探测义务"
    );
}

/// 变化前的基线：了结 `rows` 的全部探测义务、为每行写入派生探测事实，
/// 然后返回 (mkv, strm) 两行的台账行身份。
fn seed_probe_baseline(
    store: &store::Store,
    rows: &[domain::FileCoverage],
) -> (domain::LedgerId, domain::LedgerId) {
    for obligation in store.scan_probe_obligations(100).unwrap() {
        assert!(
            store
                .ack_scan_probe_obligation_if_current(&obligation)
                .unwrap()
        );
    }
    for row in rows {
        let tracks = library::Tracks {
            video: Some(library::VideoTrack {
                codec: Some("h264".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        store
            .put_file_meta_versioned(
                &row.file.file_id.to_string(),
                &tracks,
                Some("v1"),
                Some(1000),
            )
            .unwrap();
    }
    assert!(
        store.scan_probe_obligations(100).unwrap().is_empty(),
        "基线不应有未了结的探测义务"
    );
    (
        rows.iter()
            .find(|r| r.file.path.to_string_lossy().ends_with(".mkv"))
            .unwrap()
            .file
            .file_id,
        rows.iter()
            .find(|r| r.file.path.to_string_lossy().ends_with(".strm"))
            .unwrap()
            .file
            .file_id,
    )
}

/// P2-1 端到端：先排整库、再把 watch 目标 A 合并进来，整库语义不得被缩小，
/// A 与 B 都必须登记。
#[tokio::test]
async fn full_scan_merged_with_watch_target_still_ledgers_whole_library() {
    let fix = PresenceFixture::new();
    let a_dir = fix.root.join("Show A");
    let b_dir = fix.root.join("Show B");
    std::fs::create_dir_all(&a_dir).unwrap();
    std::fs::create_dir_all(&b_dir).unwrap();
    std::fs::write(a_dir.join("Movie A (2024).mkv"), b"a").unwrap();
    std::fs::write(b_dir.join("Movie B (2024).mkv"), b"b").unwrap();
    let sig = fix.scope_signature();

    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        let full = guard
            .enqueue_scan(&fix.library_id, &sig, &[], 1000)
            .unwrap();
        assert!(full.is_full_scope());
        let merged = guard
            .enqueue_scan(&fix.library_id, &sig, std::slice::from_ref(&a_dir), 1001)
            .unwrap();
        assert_eq!(full.id, merged.id, "单飞：仍是同一个 operation");
        assert!(merged.is_full_scope(), "整库意图不得被目标合并缩小");
        merged
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Completed,
        "{:?}",
        done.report
    );

    let rows = fix.state.store().list_file_coverage().unwrap();
    let paths: Vec<String> = rows
        .iter()
        .map(|row| row.file.path.to_string_lossy().to_string())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("Movie A (2024).mkv")),
        "目标 A 必须入账: {paths:?}"
    );
    assert!(
        paths.iter().any(|p| p.ends_with("Movie B (2024).mkv")),
        "整库扫描必须登记 B（不得被缩成 A）: {paths:?}"
    );
    assert_eq!(rows.len(), 2);
}

/// P2-2 端到端：同一 target 的第二个事件虽然不改变目标列表，但必须让该 target 被
/// 重新处理；终态报告是整轮累计结果（P3-3），不会因为多轮而清零。
#[tokio::test]
async fn repeated_watch_event_for_same_target_is_consumed_with_cumulative_report() {
    let fix = PresenceFixture::new();
    let dir = fix.root.join("Show A");
    std::fs::create_dir_all(&dir).unwrap();
    let f1 = dir.join("Movie1 (2024).mkv");
    std::fs::write(&f1, b"1").unwrap();
    // f1 已由上一轮登记过：预置台账 + 断点，模拟「A 正在扫时 A 又变了」。
    fix.insert_media_and_ledger("Show A/Movie1 (2024).mkv");
    let sig = fix.scope_signature();

    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        let op = guard
            .enqueue_scan(&fix.library_id, &sig, std::slice::from_ref(&dir), 1000)
            .unwrap();
        guard
            .record_scan_seen(&op.id, std::slice::from_ref(&f1))
            .unwrap();
        let merged = guard
            .enqueue_scan(&fix.library_id, &sig, std::slice::from_ref(&dir), 1001)
            .unwrap();
        assert_eq!(op.id, merged.id);
        assert_eq!(merged.dirty_rev, 1, "重复事件必须推进 dirty_rev");
        op
    };

    let f2 = dir.join("Movie2 (2024).mkv");
    std::fs::write(&f2, b"2").unwrap();

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Completed,
        "{:?}",
        done.report
    );
    assert_eq!(done.dirty_rev, 1);
    // 本轮已带上合并后的意图：新文件入账，终态报告是累计结果而不是被清空。
    assert_eq!(
        done.report["scanned"], 1,
        "合并事件必须让 target 被重新处理: {}",
        done.report
    );
    assert_eq!(done.report["inserted"], 1, "{}", done.report);

    let rows = fix.state.store().list_file_coverage().unwrap();
    let paths: Vec<String> = rows
        .iter()
        .map(|row| row.file.path.to_string_lossy().to_string())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("Movie2 (2024).mkv")),
        "补扫轮的新文件必须入账: {paths:?}"
    );
    assert_eq!(rows.len(), 2);
}

/// P3-3 端到端：chunk 前缀已提交、后续 chunk 失败时，终态报告必须保留已提交计数与
/// 错误摘要，而不是只剩 http_status。
#[tokio::test]
async fn committed_chunk_prefix_survives_a_later_chunk_failure() {
    let fix = PresenceFixture::new();
    // 根键规范化后无法再构造「同一物理根两个 Library」的歧义；改用 library.db
    // 触发器只拒绝 `sub/` 下文件的入账：root 里的 100 个文件构成第一个 chunk
    // 并提交，sub 的文件落在第二个 chunk 并必然失败。
    let sub = fix.root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    for i in 0..100 {
        std::fs::write(fix.root.join(format!("Movie_{i:03} (2024).mkv")), b"x").unwrap();
    }
    std::fs::write(sub.join("Movie_sub (2024).mkv"), b"x").unwrap();
    {
        let db_path = fix.state.store().data_dir().join("library.db");
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute(
            "CREATE TRIGGER fail_sub_publish BEFORE INSERT ON library_files
             WHEN NEW.path_key LIKE '%/sub/%'
             BEGIN SELECT RAISE(ABORT, 'injected sub chunk failure'); END;",
            [],
        )
        .unwrap();
    }
    let sig = fix.scope_signature();
    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &sig, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Failed,
        "{:?}",
        done.report
    );
    assert_eq!(
        done.report["scanned"], 100,
        "失败终态必须保留已提交前缀: {}",
        done.report
    );
    assert_eq!(done.report["inserted"], 100, "{}", done.report);
    assert!(
        done.report["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "失败终态必须写错误摘要: {}",
        done.report
    );
    let rows = fix.state.store().list_file_coverage().unwrap();
    assert_eq!(rows.len(), 100, "只有已提交的 chunk 前缀入账");
}

/// Clean cutover rejects old scope encodings even when the roots have not changed.
#[tokio::test]
async fn old_signature_is_cancelled_without_upgrading_or_publishing() {
    let fix = PresenceFixture::new();
    let file = fix.root.join("Movie1 (2024).mkv");
    std::fs::write(&file, b"1").unwrap();
    let legacy = fix.legacy_scope_signature();

    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &legacy, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Cancelled,
        "{}",
        done.report
    );
    assert_eq!(done.scope_signature, legacy);
    assert_eq!(done.report["error"], "library.scope_changed");
    assert!(fix.state.store().list_file_coverage().unwrap().is_empty());
}

/// P2-A：v1 编码不是单射——两组不同的根数组可以编码出同一串字节，逐字节相等不能
/// 证明配置相等。带着旧根数组签名的 operation 绝不能被升级成当前 scope 去扫新根。
///
/// 碰撞与任务给出的例子同形，只是把根放在 tempdir 下以便新 scope 里真的有文件：
///   旧根 `[<P>/a, b,<P>/c]` 与当前根 `[<P>/a,b, <P>/c]`
///   都编码成 `movie:2:<P>/a,b,<P>/c`。
#[tokio::test]
async fn colliding_legacy_signature_never_adopts_current_scope() {
    let fix = PresenceFixture::new();
    let base = fix.dir.path().to_string_lossy().to_string();
    // 当前（新）配置：第二个根路径自身含逗号，v1 的逗号拼接无法唯一还原。
    let comma_root = format!("{base}/a,b");
    let plain_root = format!("{base}/c");
    std::fs::create_dir_all(&comma_root).unwrap();
    std::fs::create_dir_all(&plain_root).unwrap();
    // 新 scope 里放真实文件：修复前会被登记进台账，这正是必须为 0 的行。
    std::fs::write(format!("{comma_root}/Movie Comma (2024).mkv"), b"1").unwrap();
    std::fs::write(format!("{plain_root}/Movie Plain (2024).mkv"), b"2").unwrap();
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[comma_root.as_str(), plain_root.as_str()]),
                None,
            )
            .unwrap();
    }

    // 旧配置的根数组：只留在遗留 operation 的签名里，配置里已经不存在。
    let old_roots = [format!("{base}/a"), format!("b,{base}/c")];
    let legacy = format!("movie:{}:{}", old_roots.len(), old_roots.join(","));
    assert_eq!(
        legacy,
        fix.legacy_scope_signature(),
        "测试前提：旧根数组与当前根数组的 v1 编码逐字节碰撞"
    );
    assert_ne!(
        legacy,
        fix.scope_signature(),
        "测试前提：遗留签名仍是旧编码"
    );

    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &legacy, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Cancelled,
        "碰撞的遗留签名无法证明等价，必须取消而不是扫当前 scope: {}",
        done.report
    );
    assert_eq!(done.report["error"], "library.scope_changed");
    assert_eq!(
        done.scope_signature, legacy,
        "取消时不得把持久化签名改写成当前 scope"
    );
    assert!(
        fix.state.store().list_file_coverage().unwrap().is_empty(),
        "取消的 operation 不得把当前 scope 的文件登记进台账"
    );
}

/// P2-A：旧编码有歧义（根路径含逗号）时，即使**逐字节等于**当前配置重新编码出的旧格式，
/// 也无法证明这行来自同一配置——必须取消，绝不升级成当前 scope。
#[tokio::test]
async fn ambiguous_legacy_signature_equal_to_current_encoding_is_cancelled() {
    let fix = PresenceFixture::new();
    // 第二个根路径带逗号：v1 的逗号拼接无法唯一还原（`split(',')` 段数多于 count）。
    let comma_root = fix.dir.path().join("movies,alt");
    std::fs::create_dir_all(&comma_root).unwrap();
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[fix.root.to_str().unwrap(), comma_root.to_str().unwrap()]),
                None,
            )
            .unwrap();
    }
    std::fs::write(fix.root.join("Movie1 (2024).mkv"), b"1").unwrap();
    std::fs::write(comma_root.join("Movie2 (2024).mkv"), b"2").unwrap();

    let legacy = fix.legacy_scope_signature();
    let current = fix.scope_signature();
    assert_ne!(legacy, current, "测试前提：旧编码与新编码不同");
    assert!(
        legacy.split(',').count() > 2,
        "测试前提：旧编码按逗号切分多于 count，无法唯一还原: {legacy}"
    );
    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &legacy, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Cancelled,
        "无法唯一还原的旧编码必须取消，不能升级成当前 scope: {}",
        done.report
    );
    assert_eq!(done.report["error"], "library.scope_changed");
    assert_eq!(done.scope_signature, legacy, "取消时不得改写签名");
    assert!(
        fix.state.store().list_file_coverage().unwrap().is_empty(),
        "取消的 operation 不得登记任何文件"
    );
}

/// P2-NEW-1（安全）：旧编码有歧义、且与当前配置重新编码出的旧格式**不同**时，无法证明
/// 等价，必须取消，绝不能升级成当前配置去扫新 scope。
///
/// 场景：旧根 `/old,movies`（签名 `movie:1:/old,movies`），根随后改成 `/new`；
/// 逗号切分 2 段 ≠ count 1。修复前会被判为「只是格式歧义」并升级成 `/new` 的签名，
/// 于是照扫新 scope 并把 `/new` 的文件登记进台账。
#[tokio::test]
async fn ambiguous_legacy_signature_after_scope_change_is_cancelled() {
    let fix = PresenceFixture::new();
    let old_root = fix.dir.path().join("old,movies");
    let new_root = fix.dir.path().join("new");
    std::fs::create_dir_all(&old_root).unwrap();
    std::fs::create_dir_all(&new_root).unwrap();
    std::fs::write(old_root.join("Old (2024).mkv"), b"old").unwrap();
    std::fs::write(new_root.join("New (2024).mkv"), b"new").unwrap();

    // 1. 旧配置：唯一根路径里含逗号 → 旧编码 `movie:1:<old_root>` 有歧义。
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[old_root.to_str().unwrap()]),
                None,
            )
            .unwrap();
    }
    let legacy = fix.legacy_scope_signature();
    assert!(
        legacy.contains("old,movies"),
        "测试前提：旧签名来自含逗号的旧根: {legacy}"
    );
    assert_eq!(
        legacy.split(',').count(),
        2,
        "测试前提：旧编码逗号切分 2 段 ≠ count 1: {legacy}"
    );

    // 2. operation 入队前配置已经改成另一个根。
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[new_root.to_str().unwrap()]),
                None,
            )
            .unwrap();
    }

    // 3. 遗留 operation 仍带着旧签名。
    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &legacy, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Cancelled,
        "无法证明等价的旧签名必须取消，而不是升级到当前配置: {}",
        done.report
    );
    assert_eq!(done.report["error"], "library.scope_changed");
    assert_eq!(done.scope_signature, legacy, "取消时不得改写签名");
    assert!(
        fix.state.store().list_file_coverage().unwrap().is_empty(),
        "取消的 operation 不得登记任何文件（尤其不能扫新根）"
    );
}
