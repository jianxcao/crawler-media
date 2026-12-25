//! Regression tests for S1–S4, S6, and S7 coverage review replay and admission.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
        mpsc,
    },
    time::Duration,
};

use serde_json::json;
use store::test_support::{FixtureFile, publish_fixture_file};
use tower::ServiceExt;

use super::super::{
    common::{json_data, request},
    g_m3_auto_next_season::tick_followups_at,
    harness::{TOKEN, probed_video},
};
use super::{
    completed_default_fixture,
    coverage_recovery::{DynamicDenyStat, GateStat, ReviewStat, cancel_queued_search_jobs},
    search_def_enabled, seed_completed_sub, set_default_via_http, state_of,
};

fn hold_writer(
    s: Arc<store::Store>,
    db: store::Db,
) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (ready, start) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        s.with_writer(db, |_| {
            ready.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(8));
            Ok(())
        })
        .unwrap();
    });
    start.recv().unwrap();
    (release, holder)
}

async fn wait_for_writer_waiter(s: &store::Store, db: store::Db) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while s.writer_waiters(db) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

// --- S1: verify admission on each coverage mutation ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_coverage_stays_completed() {
    let (h, id) = completed_default_fixture().await;
    let h = Arc::new(h);
    let s = h.state.store();
    let files = h.library_files();
    let dir = Path::new(&files[0]).parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();
    let (release, holder) = hold_writer(s.clone(), store::Db::Subscribe);
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 61).await });
    wait_for_writer_waiter(&s, store::Db::Subscribe).await;
    let _ = h.state.clone().with_instance_writable(false);
    release.send(()).unwrap();
    holder.join().unwrap();
    let _ = tick.await;
    assert_eq!(state_of(&h, id), "completed");
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .is_empty(),
        "pending coverage review must be retained when admission refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_coverage_ack_replays_once() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let h = Arc::new(h);
    let s = h.state.store();
    let files = h.library_files();
    let dir = Path::new(&files[0]).parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();

    // Hold Library writer while coverage review commits Subscribe=active, then
    // turn instance read-only before Library ack can execute.
    let (release, holder) = hold_writer(s.clone(), store::Db::Library);
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 61).await });
    wait_for_writer_waiter(&s, store::Db::Library).await;
    let _ = h.state.clone().with_instance_writable(false);
    release.send(()).unwrap();
    holder.join().unwrap();
    let _ = tick.await;

    assert_eq!(state_of(&h, id), "active");
    assert!(
        !s.due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .is_empty(),
        "Library ack must not run after switching to read-only"
    );

    // Restore writability and replay: ack completes cleanly with exactly one search def.
    let _ = h.state.clone().with_instance_writable(true);
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert!(
        s.due_subscribe_coverage_reviews(i64::MAX, 16, None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    let defs = h
        .state
        .jobs
        .acquire()
        .unwrap()
        .list_defs()
        .unwrap()
        .into_iter()
        .filter(|d| {
            d.kind == jobs::JobKind::SubscribeSearch && d.scope == jobs::JobScope::Subscribe(id)
        })
        .count();
    assert_eq!(defs, 1);
}

// --- S2: consecutive moves across libraries ---

#[tokio::test]
async fn two_consecutive_moves_recover_both_prior_libraries() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let files = h.library_files();
    let season = Path::new(&files[0]).parent().unwrap();
    let add = |dir: &Path, name: &str| {
        let lib = s
            .create_library(
                domain::MediaKind::Tv,
                name,
                &[dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        s.drain_root_reassignments().unwrap();
        assert_eq!(
            s.list_file_coverage().unwrap()[0]
                .file
                .library_id
                .to_string(),
            lib.id
        );
        lib
    };
    let second = add(season.parent().unwrap(), "show");
    let template = s.get_subscribe(id).unwrap().unwrap();
    let sub_b = seed_completed_sub(&s, &template, Some(second.id.parse().unwrap()), 1, 1);
    let _third = add(season, "season");
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (state_of(&h, id), state_of(&h, sub_b)),
        ("active".into(), "active".into())
    );
}

#[tokio::test]
async fn two_moves_reopen_with_alternate_copy() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let files = h.library_files();
    let season = Path::new(&files[0]).parent().unwrap();
    let show = season.parent().unwrap();
    let add = |dir: &Path, name: &str| {
        let lib = s
            .create_library(
                domain::MediaKind::Tv,
                name,
                &[dir.to_str().unwrap()],
                "everyone",
                true,
                &[],
            )
            .unwrap();
        s.drain_root_reassignments().unwrap();
        lib
    };
    let lib_b = add(show, "show");
    let alt_b = show.join("The Long Watch S01E01 - alt.mkv");
    std::fs::write(&alt_b, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: alt_b.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let sub_b = seed_completed_sub(&s, &template, Some(lib_b.id.parse().unwrap()), 1, 1);
    let lib_c = add(season, "season");
    let sub_c = seed_completed_sub(&s, &template, Some(lib_c.id.parse().unwrap()), 1, 1);

    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(state_of(&h, sub_b), "completed");
    assert_eq!(state_of(&h, sub_c), "completed");
}

// --- S3: cross-library organize ---

#[tokio::test]
async fn cross_library_organize_reactivates_source() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let from = h.library_files()[0].clone();
    let to = root.path().join("The Long Watch S01E01.mkv");
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":from,"to":to,"to_library_id":b.id}]}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(to.is_file() && !from.exists());
    assert_eq!(
        s.list_file_coverage().unwrap()[0]
            .file
            .library_id
            .to_string(),
        b.id
    );
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn organize_replays_after_library_commit() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let sub_b = seed_completed_sub(&s, &template, Some(b.id.parse().unwrap()), 1, 1);
    let from = h.library_files()[0].clone();
    let to = root.path().join("The Long Watch S01E01.mkv");

    // Block Subscribe fact rewrite so organize commits library_published and stops.
    let sub_conn = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    sub_conn
        .execute_batch(
            "CREATE TRIGGER block_fact_rewrite BEFORE UPDATE OF path ON subscribe_facts
             BEGIN SELECT RAISE(ABORT,'stop before refs'); END",
        )
        .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":from,"to":to,"to_library_id":b.id}]}),
        ))
        .await
        .unwrap();
    assert!(r.status().is_server_error() || r.status().is_success());
    sub_conn
        .execute_batch("DROP TRIGGER block_fact_rewrite")
        .unwrap();
    drop(sub_conn);

    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    let s = h.state.store();
    s.resume_pending_file_renames(api::job_loop::unix_now() + 86400)
        .unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert_eq!(state_of(&h, sub_b), "completed");
}

#[tokio::test]
async fn same_library_organize_and_alternate_copy_stay_completed() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let from = h.library_files()[0].clone();
    let to = a.root_paths[0].join("The Long Watch S01E01 renamed.mkv");
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":from,"to":to}]}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );

    // Cross-library move while source still has an alternate copy keeps source completed.
    let template = s.get_subscribe(id).unwrap().unwrap();
    let alt = a.root_paths[0].join("The Long Watch S01E01 - alt.mkv");
    std::fs::write(&alt, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: alt.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let moved = root.path().join("The Long Watch S01E01.mkv");
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":to,"to":moved,"to_library_id":b.id}]}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, api::job_loop::unix_now() + 86400 * 2).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

// --- S4: persist reviews with presence loss ---

#[tokio::test]
async fn verify_loss_survives_failed_reactivation() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    std::fs::remove_file(&h.library_files()[0]).unwrap();
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_active BEFORE UPDATE OF tracking_state ON subscribes
         WHEN NEW.tracking_state='active' BEGIN SELECT RAISE(ABORT,'intentional'); END",
    )
    .unwrap();
    for attempt in 0..2 {
        let r = h
            .app
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/libraries/{}/verify", a.id),
                Some(TOKEN),
                json!(null),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        if attempt == 0 {
            conn.execute_batch("DROP TRIGGER block_active").unwrap();
        }
    }
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn verify_reopen_before_reactivation() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let a = h
        .state
        .store()
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    std::fs::remove_file(&h.library_files()[0]).unwrap();
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_active BEFORE UPDATE OF tracking_state ON subscribes
         WHEN NEW.tracking_state='active' BEGIN SELECT RAISE(ABORT,'intentional'); END",
    )
    .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/verify", a.id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    conn.execute_batch("DROP TRIGGER block_active").unwrap();
    drop(conn);
    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn verify_restored_before_replay() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let a = h
        .state
        .store()
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    let path = h.library_files()[0].clone();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let conn = rusqlite::Connection::open(h.tmp.path().join("data/subscribe.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER block_active BEFORE UPDATE OF tracking_state ON subscribes
         WHEN NEW.tracking_state='active' BEGIN SELECT RAISE(ABORT,'intentional'); END",
    )
    .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/verify", a.id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    std::fs::write(&path, &bytes).unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/verify", a.id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    conn.execute_batch("DROP TRIGGER block_active").unwrap();
    drop(conn);
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

// --- S6: discard contended default-library review decisions ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_default_review_discarded_when_writer_busy() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let notice_key = format!("subscribe.completed:{id}");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_release_tx, gate_release_rx) = mpsc::channel();
    let s = h.state.store();
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "empty",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let b_copy = root.path().join("The Long Watch S01E01.mkv");
    let template = s.get_subscribe(id).unwrap().unwrap();
    std::fs::write(&b_copy, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: b_copy.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    // Remove on disk so observing B sees NotFound (missing copy) right after GateStat fires.
    std::fs::remove_file(&b_copy).unwrap();
    let gate = Arc::new(GateStat {
        target: b_copy,
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(gate_release_rx)),
        hits: AtomicUsize::new(0),
    });
    h.state = h.state.with_file_stat_read(gate.clone());
    h.app = api::router(h.state.clone());
    let h = Arc::new(h);
    set_default_via_http(&h, &b.id).await;
    let notice_before = s.get_setting(&notice_key).unwrap();
    assert!(notice_before.is_some());

    // Hold Subscribe writer while the review observes B (missing copy) and attempts to write.
    let (writer_release, holder) = hold_writer(s.clone(), store::Db::Subscribe);
    let h2 = h.clone();
    let tick =
        tokio::spawn(async move { tick_followups_at(&h2, api::job_loop::unix_now() + 61).await });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(4)).unwrap())
        .await
        .unwrap();
    gate_release_tx.send(()).unwrap();
    // Wait until the tick finishes (with Duration::ZERO it must defer instead of queuing).
    tokio::time::timeout(Duration::from_secs(4), tick)
        .await
        .expect("contended default review must not block waiting on Subscribe writer")
        .unwrap();
    // Switch default back to A BEFORE releasing the Subscribe writer.
    s.set_default_library(&a.id).unwrap();
    writer_release.send(()).unwrap();
    holder.join().unwrap();

    // Even after another tick, A is default and has the intact copy.
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert_eq!(s.get_setting(&notice_key).unwrap(), notice_before);
}

// --- S7: scope removal checks & defer inconclusive observations ---

#[tokio::test]
async fn unrelated_empty_removal_ignores_transient_stat_error() {
    let (mut h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let root = tempfile::tempdir().unwrap();
    let other = s
        .create_library(
            domain::MediaKind::Tv,
            "empty",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let stat = Arc::new(ReviewStat {
        target: h.library_files()[0].clone(),
        rename: None,
        only_once: true,
        hit: AtomicBool::new(false),
    });
    h.app = api::router(h.state.clone().with_file_stat_read(stat.clone()));
    let res = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/libraries/{}", other.id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    let op = json_data(res).await["operation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut finished = false;
    for _ in 0..200 {
        let r = h
            .app
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/library-removals/{op}"),
                Some(TOKEN),
                json!(null),
            ))
            .await
            .unwrap();
        finished = json_data(r).await["state"] == "succeeded";
        if finished && state_of(&h, id) == "active" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(finished);
    assert_eq!(state_of(&h, id), "completed");
}

#[tokio::test]
async fn default_switch_permission_denied_then_intact_or_missing() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "second",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let copy = root.path().join("The Long Watch S01E01.mkv");
    std::fs::write(&copy, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: copy.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let deny = Arc::new(DynamicDenyStat {
        deny_path: Mutex::new(Some(copy.clone())),
    });
    h.state = h.state.with_file_stat_read(deny.clone());
    h.app = api::router(h.state.clone());
    set_default_via_http(&h, &b.id).await;

    let t0 = api::job_loop::unix_now();
    // 1. Unreadable copy -> deferred, stays completed and review remains pending.
    tick_followups_at(&h, t0 + 1).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(!s.pending_default_library_reviews().unwrap().is_empty());

    // 2. Permission restored with intact copy -> stays completed and review finishes.
    *deny.deny_path.lock().unwrap() = None;
    tick_followups_at(&h, t0 + 32).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(s.pending_default_library_reviews().unwrap().is_empty());

    // 3. Confirmed missing after switching to empty C -> reactivated to active.
    let root_c = tempfile::tempdir().unwrap();
    let c = s
        .create_library(
            domain::MediaKind::Tv,
            "emptyC",
            &[root_c.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    set_default_via_http(&h, &c.id).await;
    tick_followups_at(&h, t0 + 63).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[path = "coverage_delete_review.rs"]
mod coverage_delete_review;
