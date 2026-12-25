use super::*;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn restart_resumes_accepted_library_backfill() {
    let Fixture {
        _tmp,
        state,
        library,
        media: _,
    } = {
        let fixture = Fixture::new();
        let existing = fixture.file(1);
        fixture.cache(&existing, Some(2_400_000));
        fixture
    };
    let store = state.store();
    for obligation in store.scan_probe_obligations(100).unwrap() {
        store
            .ack_scan_probe_obligation_if_current(&obligation)
            .unwrap();
    }
    let held: Vec<_> = std::iter::from_fn(|| state.fs_work.try_reserve().ok()).collect();
    assert!(!held.is_empty());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let response = router(state.clone())
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/libraries/{library}"),
                Some("management-secret"),
                json!({ "detect_intros": true, "enable_fingerprint": true }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
    });
    drop(held);
    drop(store);
    drop(state);
    let reopened = common::state(
        _tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(MemoryDownloader::new(_tmp.path().join("stage"))),
    );
    let store = reopened.store();
    assert!(
        store
            .get_library(&library)
            .unwrap()
            .unwrap()
            .enable_fingerprint
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        api::scan_probe_dispatch::start_dispatcher(reopened.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store.fingerprint_queue_counts().unwrap().total_pending != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the committed backfill should resume automatically");
    });
}

#[test]
fn cancelling_unseen_file_excludes_it_from_current_backfill() {
    let fixture = Fixture::new();
    let cancelled = fixture.file(1);
    let retained = fixture.file(2);
    fixture.cache(&cancelled, Some(2_400_000));
    fixture.cache(&retained, Some(2_400_000));
    let held: Vec<_> = std::iter::from_fn(|| fixture.state.fs_work.try_reserve().ok()).collect();
    assert!(!held.is_empty());
    let store = fixture.state.store();
    let app = router(fixture.state.clone());
    let uri = format!("/api/v1/libraries/{}", fixture.library);
    let configure = |enabled| {
        app.clone().oneshot(request(
            "PATCH",
            &uri,
            Some("management-secret"),
            json!({"detect_intros": enabled, "enable_fingerprint": enabled}),
        ))
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        assert_eq!(configure(true).await.unwrap().status(), StatusCode::OK);
        assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/probe/fingerprint/cancel",
                    Some("management-secret"),
                    json!({"file_id": cancelled.file_id}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        drop(held);
        let now = std::time::Duration::from_secs(3);
        tokio::time::timeout(now, async {
            while store
                .active_probe_unit_for_ledger(&retained.file_id.to_string())
                .unwrap()
                .is_none()
                || !fixture.state.library_work_idle_for_test()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            store
                .active_probe_unit_for_ledger(&cancelled.file_id.to_string())
                .unwrap()
                .is_none()
        );
        assert_eq!(configure(false).await.unwrap().status(), StatusCode::OK);
        assert_eq!(configure(true).await.unwrap().status(), StatusCode::OK);
        tokio::time::timeout(now, async {
            while store
                .active_probe_unit_for_ledger(&cancelled.file_id.to_string())
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a new enable transition may request work again");
    });
}

fn arm_page_two_gate(
    fixture: &Fixture,
    db_path: &std::path::Path,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let pool = fixture.state.store().reader_pool(store::Db::Library);
    let fired = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let mut leases = Vec::new();
    while let Ok(mut lease) = pool.try_checkout() {
        let fired = Arc::clone(&fired);
        let entered_tx = entered_tx.clone();
        let release_rx = Arc::clone(&release_rx);
        let observer = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        lease
            .with_connection(
                &store::QueryBudget {
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                    cancelled: Arc::new(AtomicBool::new(false)),
                },
                |conn| {
                    conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                        if fired.load(Ordering::Acquire) {
                            return Authorization::Allow;
                        }
                        if matches!(
                            ctx.action,
                            AuthAction::Read {
                                table_name: "library_files",
                                ..
                            }
                        ) {
                            let active: i64 = observer
                                .query_row(
                                    "SELECT COUNT(DISTINCT file_id) FROM probe_job_units
                                     WHERE status IN ('queued', 'running')",
                                    [],
                                    |row| row.get(0),
                                )
                                .unwrap_or(0);
                            if active == 100
                                && fired
                                    .compare_exchange(
                                        false,
                                        true,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    )
                                    .is_ok()
                            {
                                let _ = entered_tx.send(());
                                let _ = release_rx
                                    .lock()
                                    .recv_timeout(std::time::Duration::from_secs(8));
                            }
                        }
                        Authorization::Allow
                    }));
                    Ok(())
                },
            )
            .unwrap();
        leases.push(lease);
    }
    drop(leases);
    (entered_rx, release_tx)
}

#[test]
fn page_two_busy_resumes_without_duplicate_jobs() {
    let fixture = Fixture::new();
    let files: Vec<_> = (1..=101)
        .map(|ep| {
            let file = fixture.file(ep);
            fixture.cache(&file, Some(2_400_000));
            file
        })
        .collect();
    fixture.state.probe.pause_fingerprint();
    let db_path = fixture._tmp.path().join("data/library.db");
    let (entered_rx, release_tx) = arm_page_two_gate(&fixture, &db_path);

    let store = fixture.state.store();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let response = router(fixture.state.clone())
                .oneshot(request(
                    "PATCH",
                    &format!("/api/v1/libraries/{}", fixture.library),
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            tokio::task::spawn_blocking(move || {
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("page 2 read must enter after page 1 queued 100 files");
                std::thread::sleep(std::time::Duration::from_millis(5200));
                let _ = release_tx.send(());
            })
            .await
            .unwrap();

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if store.fingerprint_queue_counts().unwrap().total_pending == 101
                        && fixture.state.library_work_idle_for_test()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("page 2 must retry after ReadDeadline and queue episode 101");

            let expected: HashSet<String> = files.iter().map(|f| f.file_id.to_string()).collect();
            let mut active = HashSet::new();
            for file in &files {
                let unit = store
                    .active_probe_unit_for_ledger(&file.file_id.to_string())
                    .unwrap()
                    .expect("every episode must have an active unit");
                assert_eq!(
                    store.get_probe_job(&unit.job_id).unwrap().unwrap().kind,
                    "fingerprint_probe"
                );
                assert!(active.insert(unit.ledger_id));
            }
            assert_eq!(active, expected);
            let conn = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let total_rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM probe_job_units", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                total_rows, 101,
                "page 1 must not receive duplicate probe jobs"
            );
        });
}

#[test]
fn mid_pass_disable_and_reconfiguration_leave_no_stale_jobs() {
    let fixture = Fixture::new();
    let files: Vec<_> = (1..=101)
        .map(|ep| {
            let file = fixture.file(ep);
            fixture.cache(&file, Some(2_400_000));
            file
        })
        .collect();
    fixture.state.probe.pause_fingerprint();
    let db_path = fixture._tmp.path().join("data/library.db");
    let (entered_rx, release_tx) = arm_page_two_gate(&fixture, &db_path);

    let store = fixture.state.store();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = router(fixture.state.clone());
            let path = format!("/api/v1/libraries/{}", fixture.library);
            let res = app
                .clone()
                .oneshot(request(
                    "PATCH",
                    &path,
                    Some("management-secret"),
                    json!({ "detect_intros": true, "enable_fingerprint": true }),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            tokio::task::spawn_blocking(move || {
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            })
            .await
            .unwrap();

            // Disable while page 2 is blocked; then release page 2 so retry sees disabled.
            let disable = app
                .oneshot(request(
                    "PATCH",
                    &path,
                    Some("management-secret"),
                    json!({ "enable_fingerprint": false }),
                ))
                .await
                .unwrap();
            assert_eq!(disable.status(), StatusCode::OK);
            let _ = release_tx.send(());

            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while !fixture.state.library_work_idle_for_test() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("mid-pass disable must terminate the pass cleanly");
            // Disabling `enable_fingerprint` cancels queued automatic fingerprint jobs too,
            // and episode 101 must never be enqueued when the blocked page 2 finishes.
            assert_eq!(store.fingerprint_queue_counts().unwrap().total_pending, 0);
            assert!(
                store
                    .active_probe_unit_for_ledger(&files[100].file_id.to_string())
                    .unwrap()
                    .is_none(),
                "episode 101 must not be queued after enable_fingerprint is disabled"
            );
        });
}
