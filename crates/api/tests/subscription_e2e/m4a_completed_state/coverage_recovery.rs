use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use serde_json::json;
use store::test_support::{FixtureFile, publish_fixture_file};

use super::super::g_m3_auto_next_season::tick_followups_at;
use super::super::harness::probed_video;
use super::{
    completed_default_fixture, search_def_enabled, seed_completed_sub, set_default_via_http,
    state_of,
};

pub(super) struct ReviewStat {
    pub(super) target: PathBuf,
    pub(super) rename: Option<(Arc<store::Store>, String)>,
    pub(super) only_once: bool,
    pub(super) hit: AtomicBool,
}

impl api::file_stat_read::FileStatRead for ReviewStat {
    fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
        None
    }

    fn metadata(&self, p: &Path) -> std::io::Result<std::fs::Metadata> {
        if p == self.target && (!self.only_once || !self.hit.swap(true, Ordering::SeqCst)) {
            if let Some((s, id)) = &self.rename {
                s.update_library(id, Some("renamed"), None, None).unwrap();
            } else {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
        }
        std::fs::metadata(p)
    }
}

pub(super) struct GateStat {
    pub(super) target: PathBuf,
    pub(super) entered: Mutex<Option<mpsc::Sender<()>>>,
    pub(super) release: Mutex<Option<mpsc::Receiver<()>>>,
    pub(super) hits: AtomicUsize,
}

impl api::file_stat_read::FileStatRead for GateStat {
    fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
        None
    }

    fn metadata(&self, p: &Path) -> std::io::Result<std::fs::Metadata> {
        if p == self.target {
            self.hits.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        }
        std::fs::metadata(p)
    }
}

pub(super) struct DynamicDenyStat {
    pub(super) deny_path: Mutex<Option<PathBuf>>,
}

impl api::file_stat_read::FileStatRead for DynamicDenyStat {
    fn read_nfo(&self, _: &Path) -> Option<library::NfoMeta> {
        None
    }

    fn metadata(&self, p: &Path) -> std::io::Result<std::fs::Metadata> {
        if self.deny_path.lock().unwrap().as_deref() == Some(p) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        std::fs::metadata(p)
    }
}

// --- S2: nested root reassignment ---

#[tokio::test]
async fn nested_root_move_reactivates_original_library_subscribe() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let original = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let files = h.library_files();
    let parent = Path::new(&files[0]).parent().unwrap();
    let nested = s
        .create_library(
            domain::MediaKind::Tv,
            "nested",
            &[parent.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    s.drain_root_reassignments().unwrap();
    assert_eq!(
        s.default_library(domain::MediaKind::Tv)
            .unwrap()
            .unwrap()
            .id,
        original.id
    );
    assert_eq!(
        s.list_file_coverage().unwrap()[0]
            .file
            .library_id
            .to_string(),
        nested.id
    );
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn nested_move_preserves_alternate_copy() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let original = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let media_id = s.get_subscribe(id).unwrap().unwrap().media_id;
    let files = h.library_files();
    let nested_dir = Path::new(&files[0]).parent().unwrap();

    // Publish an alternate copy directly under Library A's root (outside the nested dir).
    let alt = original.root_paths[0].join("The Long Watch S01E01 - alt.mkv");
    std::fs::write(&alt, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id,
            path: alt.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();

    s.create_library(
        domain::MediaKind::Tv,
        "nested",
        &[nested_dir.to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn nested_move_survives_restart() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let files = h.library_files();
    let nested_dir = Path::new(&files[0]).parent().unwrap();
    let nested = s
        .create_library(
            domain::MediaKind::Tv,
            "nested",
            &[nested_dir.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    s.drain_root_reassignments().unwrap();

    // Seed an unrelated completed subscribe bound to the nested library (must stay completed).
    let template = s.get_subscribe(id).unwrap().unwrap();
    let nested_sub = seed_completed_sub(&s, &template, Some(nested.id.parse().unwrap()), 1, 1);

    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    assert_eq!(state_of(&h, nested_sub), "completed");
}

#[tokio::test]
async fn same_library_root_move_does_not_reactivate() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let original = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let files = h.library_files();
    let sub_dir = Path::new(&files[0]).parent().unwrap();
    let mut roots = original.root_paths.clone();
    roots.push(sub_dir.to_path_buf());
    s.update_library(
        &original.id,
        None,
        Some(
            &roots
                .iter()
                .map(|p| p.to_str().unwrap())
                .collect::<Vec<_>>(),
        ),
        None,
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();
    tick_followups_at(&h, api::job_loop::unix_now() + 86400).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

// --- S3: background sweep isolation ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_sweep_does_not_block_unrelated_jobs() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "alternate",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("copy.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    h.set_search_rows(&[]);
    h.create_movie_subscribe(json!({})).await;
    // `Harness::scheduled_search` enqueues a child job (def_id = None) and invokes
    // `Runner::run` directly without marking the queued row finished; cancel that
    // stale row so only the background coverage sweep inspects the TV copy.
    cancel_queued_search_jobs(&h, id);
    set_default_via_http(&h, &b.id).await;

    let before = h.search_requests();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gate = Arc::new(GateStat {
        target: path,
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
        hits: AtomicUsize::new(0),
    });
    // Stay inside the 1800s periodic coverage_due_ms interval so this test isolates
    // the single-flight default-library CoverageSweep from S2's separate CompletionSweep.
    let now = api::job_loop::unix_now() + 60;
    let handle = api::job_loop::spawn_job_loop_with(
        h.state.clone().with_file_stat_read(gate.clone()),
        Duration::from_millis(40),
        move || now,
    );
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // While TV stat is blocked, movie search job must still progress.
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.search_requests() <= before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let blocked = gate.hits.load(Ordering::SeqCst);
    let _ = release_tx.send(());
    handle.shutdown().await.unwrap();
    assert_eq!(blocked, 1, "only one coverage sweep may be in flight");
    assert_eq!(state_of(&h, id), "completed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_shutdown_drains_once() {
    let (h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "alternate",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("copy.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    cancel_queued_search_jobs(&h, id);
    set_default_via_http(&h, &b.id).await;

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gate = Arc::new(GateStat {
        target: path,
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
        hits: AtomicUsize::new(0),
    });
    // Stay inside the 1800s periodic coverage_due_ms interval so this test isolates
    // the single-flight default-library CoverageSweep from S2's separate CompletionSweep.
    let now = api::job_loop::unix_now() + 60;
    let state = h.state.clone().with_file_stat_read(gate.clone());
    let handle =
        api::job_loop::spawn_job_loop_with(state.clone(), Duration::from_millis(40), move || now);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let shutdown = tokio::spawn(async move { handle.shutdown().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let _ = release_tx.send(());
    shutdown.await.unwrap();

    assert_eq!(gate.hits.load(Ordering::SeqCst), 1);
    // Subsequent dispatch after shutdown must be a no-op.
    api::job_loop::spawn_job_loop_with(state, Duration::from_millis(40), move || now)
        .shutdown()
        .await
        .unwrap();
    assert_eq!(gate.hits.load(Ordering::SeqCst), 1);
}

pub(super) fn cancel_queued_search_jobs(
    h: &super::super::harness::Harness,
    id: domain::SubscribeId,
) {
    let queue = h.state.jobs.acquire().unwrap();
    for job in queue
        .jobs_for_identity(jobs::JobIdentity::subscribe_search(id), 16)
        .unwrap()
    {
        if job.status == jobs::JobStatus::Queued {
            queue.with_connection(|conn| {
                conn.execute(
                    "UPDATE jobs SET status = 'cancelled', finished_at = strftime('%s','now') WHERE id = ?1",
                    [job.id.to_string()],
                )
                .unwrap();
            });
        }
    }
}

// --- S4: per-subscription retry deferral ---

#[tokio::test]
async fn default_review_failure_does_not_starve_later_items() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let second = seed_completed_sub(&s, &template, None, 2, 1);
    let (first, season, other) = if id.to_string() < second.to_string() {
        (id, 1, second)
    } else {
        (second, 2, id)
    };
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "nestedB",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("copy.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(season),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    set_default_via_http(&h, &b.id).await;
    h.app = api::router(h.state.clone().with_file_stat_read(Arc::new(ReviewStat {
        target: path,
        rename: None,
        only_once: false,
        hit: AtomicBool::new(false),
    })));
    for t in [31, 62, 93] {
        tick_followups_at(&h, api::job_loop::unix_now() + t).await;
    }
    assert_eq!(
        (state_of(&h, first), state_of(&h, other)),
        ("completed".into(), "active".into())
    );
}

#[tokio::test]
async fn default_retry_crosses_page_and_restart() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let mut ids = vec![id];
    for i in 2..=65u32 {
        ids.push(seed_completed_sub(&s, &template, None, i, 1));
    }
    ids.sort_by_key(|sub_id| sub_id.to_string());
    let first = ids[0];
    let last = ids[64];
    let first_season = match s.get_subscribe(first).unwrap().unwrap().coverage {
        domain::Coverage::Tv { season, .. } => season,
        _ => unreachable!(),
    };

    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "pageB",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("first.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(first_season),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    set_default_via_http(&h, &b.id).await;

    let deny = Arc::new(DynamicDenyStat {
        deny_path: Mutex::new(Some(path.clone())),
    });
    h.app = api::router(h.state.clone().with_file_stat_read(deny.clone()));
    let t0 = api::job_loop::unix_now();
    // Round 1 processes page 1 (64 rows), deferring `first` and advancing cursor past #64.
    tick_followups_at(&h, t0 + 1).await;
    assert_eq!(state_of(&h, first), "completed");
    assert_eq!(state_of(&h, last), "completed");

    // Restart preserves cursor and retry entry.
    h.restart(Arc::new(
        downloader::QbitDownloader::connect(h.qb.config()).unwrap(),
    ));
    h.app = api::router(h.state.clone().with_file_stat_read(deny.clone()));
    // Round 2 processes page 2 (#65 recovers) while `first` is still failing.
    tick_followups_at(&h, t0 + 32).await;
    assert_eq!(
        state_of(&h, last),
        "active",
        "#65 must recover after restart"
    );
    assert_eq!(state_of(&h, first), "completed");

    // Unblocking `first` allows its deferred retry to complete and clear the main review.
    *deny.deny_path.lock().unwrap() = None;
    tick_followups_at(&h, t0 + 63).await;
    assert_eq!(state_of(&h, first), "completed");
    assert!(
        h.state
            .store()
            .pending_default_library_reviews()
            .unwrap()
            .is_empty(),
        "main review row must be removed once scan finished and retries cleared"
    );

    // Stale generation cannot advance a newer default-library switch cursor.
    let s = h.state.store();
    let root_c = tempfile::tempdir().unwrap();
    let c = s
        .create_library(
            domain::MediaKind::Tv,
            "pageC",
            &[root_c.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    set_default_via_http(&h, &c.id).await;
    let advanced = s
        .advance_default_library_review(
            domain::MediaKind::Tv,
            "stale-generation",
            None,
            Some(first),
            true,
            &[first],
            (t0 + 100) * 1000,
        )
        .unwrap();
    assert!(!advanced, "stale generation must not advance active cursor");
}

// --- S5: observation failure vs missing files ---

#[tokio::test]
async fn default_changed_during_stat_defers_review() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let second = seed_completed_sub(&s, &template, None, 2, 1);
    let (first, season, other) = if id.to_string() < second.to_string() {
        (id, 1, second)
    } else {
        (second, 2, id)
    };
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "nestedB",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("copy.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(season),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    set_default_via_http(&h, &b.id).await;
    h.app = api::router(h.state.clone().with_file_stat_read(Arc::new(ReviewStat {
        target: path,
        rename: Some((s.clone(), b.id)),
        only_once: false,
        hit: AtomicBool::new(false),
    })));
    for t in [31, 62, 93] {
        tick_followups_at(&h, api::job_loop::unix_now() + t).await;
    }
    assert_eq!(
        (state_of(&h, first), state_of(&h, other)),
        ("completed".into(), "active".into())
    );
}

#[tokio::test]
async fn default_observation_recovers_with_intact_copy() {
    let (mut h, id) = completed_default_fixture().await;
    let s = h.state.store();
    let template = s.get_subscribe(id).unwrap().unwrap();
    let root = tempfile::tempdir().unwrap();
    let b = s
        .create_library(
            domain::MediaKind::Tv,
            "intactB",
            &[root.path().to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let path = root.path().join("copy.mkv");
    std::fs::write(&path, probed_video(1080, "h264", false)).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: template.media_id,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    set_default_via_http(&h, &b.id).await;
    h.app = api::router(h.state.clone().with_file_stat_read(Arc::new(ReviewStat {
        target: path,
        rename: Some((s.clone(), b.id)),
        only_once: true,
        hit: AtomicBool::new(false),
    })));
    let t0 = api::job_loop::unix_now();
    // First stat mutates library metadata -> deferred.
    tick_followups_at(&h, t0 + 1).await;
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    // Once stabilized, retry confirms intact copy and clears review.
    tick_followups_at(&h, t0 + 32).await;
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    assert!(s.pending_default_library_reviews().unwrap().is_empty());
}
