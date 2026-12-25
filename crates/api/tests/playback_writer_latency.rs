//! In-process HTTP plus actual public scan/publication: writer lifetimes and durable heartbeats.
mod fixture {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    pub const BASE: i64 = 1_800_000_000_125;
    pub struct Clock(pub AtomicI64);
    impl api::playback_events::PlaybackClock for Clock {
        fn now_ms(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }
    pub struct Env {
        pub fixture: PresenceFixture,
        pub app: axum::Router,
        pub clock: Arc<Clock>,
        pub user: domain::UserId,
        pub playing: domain::LibraryFile,
        pub media: domain::MediaId,
        pub scope: store::library_write::WriteScope,
        pub root_path: std::path::PathBuf,
        pub templates: Vec<domain::LibraryFile>,
    }
    impl Env {
        pub fn new() -> Self {
            let fixture = PresenceFixture::new();
            let (media, mut playing) = fixture.insert_media_and_ledger("playing.mkv");
            let clock = Arc::new(Clock(AtomicI64::new(BASE)));
            let state = fixture.state.clone().with_playback_clock(clock.clone());
            let store = state.store();
            playing.duration_ms = Some(3_600_000);
            store
                .publish_files(
                    &store::library_write::WriteScope {
                        library_id: playing.library_id,
                        config_revision: 0,
                    },
                    &[publication(&playing, &[domain::UnitKey::WHOLE])],
                    BASE,
                )
                .unwrap();
            let user = store
                .user_by_token(&fixture.admin_token)
                .unwrap()
                .unwrap()
                .id;
            let root_path = fixture.dir.path().join("workload");
            let lib = store
                .create_library(
                    domain::MediaKind::Tv,
                    "L1",
                    &[root_path.to_str().unwrap()],
                    "everyone",
                    true,
                    &[],
                )
                .unwrap();
            let root = store
                .list_library_roots()
                .unwrap()
                .into_iter()
                .find(|r| r.library_id == lib.id)
                .unwrap()
                .id;
            let scope = store::library_write::WriteScope {
                library_id: lib.id.parse().unwrap(),
                config_revision: 0,
            };
            let mut templates = Vec::new();
            for n in 0..100 {
                let mut work = store.get_media(media).unwrap().unwrap();
                work.id = domain::MediaId::new();
                work.kind = domain::MediaKind::Tv;
                work.title = format!("Workload {n}");
                store.insert_media(&work).unwrap();
                let mut file = playing.clone();
                file.library_id = scope.library_id;
                file.root_id = root.clone();
                file.media_id = work.id;
                file.kind = work.kind;
                templates.push(file);
            }
            let app = api::router(state);
            Self {
                fixture,
                app,
                clock,
                user,
                playing,
                media,
                scope,
                root_path,
                templates,
            }
        }
        pub fn readonly(&self) -> rusqlite::Connection {
            rusqlite::Connection::open_with_flags(
                self.fixture.dir.path().join("data/library.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap()
        }
        pub async fn event(
            &self,
            protocol: bool,
            session: &str,
            event: &str,
            sequence: i64,
            position: i64,
        ) -> (u16, f64, media_server::query_metrics::QueryMetricsSnapshot) {
            let (path, body) = if protocol {
                let path = match event {
                    "start" => "/Sessions/Playing",
                    "stop" => "/Sessions/Playing/Stopped",
                    _ => "/Sessions/Playing/Progress",
                };
                (
                    path,
                    json!({"ItemId":domain::TypedItemId::Work(self.media).to_wire_string(),"PlaySessionId":session,"EventSequence":sequence,"PositionTicks":position*10_000}),
                )
            } else {
                (
                    "/api/v1/playback/progress",
                    json!({"media_item_id":self.media,"play_session_id":session,"event_sequence":sequence,"device_id":"l1-player","event":event,"position_ms":position,"duration_ms":3_600_000}),
                )
            };
            let timing = media_server::provider::QueryTiming::start();
            let metrics = media_server::query_metrics::QueryMetrics::new(timing, true);
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header(
                    "Authorization",
                    format!("Bearer {}", self.fixture.admin_token),
                )
                .header("Content-Type", "application/json")
                .header("X-Emby-Device-Id", "l1-player")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            request.extensions_mut().insert(timing);
            request.extensions_mut().insert(metrics.clone());
            let start = Instant::now();
            let response = self.app.clone().oneshot(request).await.unwrap();
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            let code = response.status().as_u16();
            if code == 503 {
                eprintln!(
                    "L1 503 retry_after={:?}",
                    response.headers().get("Retry-After")
                );
            }
            assert_eq!(
                code,
                if protocol { 204 } else { 200 },
                "heartbeat persistence HTTP error: {}",
                String::from_utf8_lossy(
                    &axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap()
                )
            );
            (code, elapsed, metrics.snapshot())
        }
        pub fn assert_progress(&self, session: &str, sequence: i64, position: i64, now: i64) {
            let db = self.readonly();
            let row:(i64,i64,String,String,i64,String,i64)=db.query_row("SELECT position_ms,last_report_at_ms,play_session_id,file_id,file_revision,source_version,last_event_sequence FROM playback_sessions WHERE user_id=?1 AND device_id='l1-player'",[self.user.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).unwrap();
            assert_eq!(
                row,
                (
                    position,
                    now,
                    session.into(),
                    self.playing.file_id.to_string(),
                    self.playing.version.revision,
                    self.playing.version.source_version.clone(),
                    sequence
                )
            );
            let unit:(i64,String,i64,i64)=db.query_row("SELECT position_ms,resume_file_id,favorite,play_count FROM playback_units WHERE user_id=?1 AND media_id=?2",rusqlite::params![self.user.to_string(),self.media.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
            assert_eq!(unit, (position, self.playing.file_id.to_string(), 1, 0));
        }
    }
    pub fn publication<'a>(
        file: &'a domain::LibraryFile,
        units: &'a [domain::UnitKey],
    ) -> store::library_write::FilePublication<'a> {
        store::library_write::FilePublication {
            file,
            units,
            expected_version: None,
            nfo_observation: None,
            probe_required: false,
        }
    }
}
#[path = "support/mod.rs"]
mod support;
mod workload {
    use super::*;
    pub struct Sample {
        pub outcome: &'static str,
        pub writer_wait_ns: u64,
        pub writer_hold_ns: u64,
        pub covered_owned_write_tx_count: u64,
        pub covered_owned_write_tx_ns: u64,
    }
    #[derive(Default)]
    pub struct Report {
        pub samples: Vec<Sample>,
        pub calls_ms: Vec<f64>,
        pub files: usize,
    }
    pub struct RendezvousState {
        arrived: usize,
        aborted: bool,
    }

    pub struct BoundedRendezvous {
        parties: usize,
        state: std::sync::Mutex<RendezvousState>,
        changed: std::sync::Condvar,
    }

    pub struct RendezvousGuard {
        rendezvous: Arc<BoundedRendezvous>,
        armed: bool,
    }

    impl RendezvousGuard {
        pub fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for RendezvousGuard {
        fn drop(&mut self) {
            if self.armed {
                let mut guard = self
                    .rendezvous
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.aborted = true;
                self.rendezvous.changed.notify_all();
            }
        }
    }

    impl BoundedRendezvous {
        pub fn new(parties: usize) -> Arc<Self> {
            Arc::new(Self {
                parties,
                state: std::sync::Mutex::new(RendezvousState {
                    arrived: 0,
                    aborted: false,
                }),
                changed: std::sync::Condvar::new(),
            })
        }

        pub fn guard(self: &Arc<Self>) -> RendezvousGuard {
            RendezvousGuard {
                rendezvous: self.clone(),
                armed: true,
            }
        }

        pub fn wait(&self) {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
            guard.arrived += 1;
            if guard.arrived >= self.parties {
                self.changed.notify_all();
                return;
            }
            let deadline = Instant::now() + std::time::Duration::from_secs(10);
            while guard.arrived < self.parties && !guard.aborted {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                };
                let (next, timeout) = self
                    .changed
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if timeout.timed_out() && guard.arrived < self.parties && !guard.aborted {
                    guard.aborted = true;
                    self.changed.notify_all();
                    drop(guard);
                    panic!("rendezvous timed out");
                }
            }
            if guard.aborted {
                drop(guard);
                panic!("rendezvous aborted");
            }
        }
    }

    pub fn run(
        store: Arc<store::Store>,
        templates: Vec<domain::LibraryFile>,
        root: std::path::PathBuf,
        scope: store::library_write::WriteScope,
        config: (bool, bool, usize),
        start: Arc<BoundedRendezvous>,
    ) -> Report {
        let (scan, dispersed, phase) = config;
        let samples = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed = samples.clone();
        let mut report = Report::default();
        let mut guard = start.guard();
        start.wait();
        guard.disarm();
        store.with_writer_diagnostics(
            move |s| {
                if s.database == store::Db::Library {
                    observed.borrow_mut().push(Sample {
                        outcome: s.outcome,
                        writer_wait_ns: s.writer_wait_ns,
                        writer_hold_ns: s.writer_hold_ns,
                        covered_owned_write_tx_count: s.covered_owned_write_tx_count,
                        covered_owned_write_tx_ns: s.covered_owned_write_tx_ns,
                    });
                }
            },
            || {
                for round in 0..20 {
                    let files: Vec<_> = (0..100)
                        .map(|n| {
                            let mut f = templates[if dispersed { n } else { 0 }].clone();
                            f.file_id = domain::LedgerId::new();
                            f.path = root.join(format!("p{phase}-r{round}-f{n}.mkv"));
                            f
                        })
                        .collect();
                    let units: Vec<_> = (0..100)
                        .map(|n| [domain::UnitKey::new(1, 1 + (round * 100 + n))])
                        .collect();
                    let began = Instant::now();
                    if scan {
                        let rows: Vec<_> = files
                            .iter()
                            .zip(&units)
                            .map(|(f, u)| store::ScannedLedger {
                                file_id: f.file_id,
                                media_id: f.media_id,
                                path: f.path.display().to_string(),
                                units: u.to_vec(),
                                resolution: f.resolution.clone(),
                                codec: f.codec.clone(),
                                hdr: None,
                                quality_source: f.quality_source,
                                confidence: f.confidence,
                                filter_score: None,
                                source_version: f.version.source_version.clone(),
                                source_digest: None,
                                size_bytes: Some(1000),
                                created_ns: None,
                                modified_ns: None,
                                artwork: Default::default(),
                                observations: vec![],
                            })
                            .collect();
                        store
                            .insert_scanned_files(&rows, BASE + phase as i64)
                            .unwrap();
                    } else {
                        let publications: Vec<_> = files
                            .iter()
                            .zip(&units)
                            .map(|(f, u)| publication(f, u))
                            .collect();
                        store
                            .publish_files(&scope, &publications, BASE + phase as i64)
                            .unwrap();
                    }
                    report.calls_ms.push(began.elapsed().as_secs_f64() * 1000.);
                    report.files += files.len();
                }
            },
        );
        report.samples = std::mem::take(&mut *samples.borrow_mut());
        report
    }
    pub fn distribution(label: &str, mut values: Vec<f64>) {
        values.sort_by(f64::total_cmp);
        assert!(!values.is_empty());
        let p = |n: usize| values[(values.len() - 1) * n / 100];
        eprintln!(
            "L1 {label} n={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3} gt500={} gt1000={}",
            values.len(),
            p(50),
            p(95),
            p(100),
            values.iter().filter(|v| **v > 500.).count(),
            values.iter().filter(|v| **v > 1000.).count()
        );
    }
    pub fn summarize(report: &Report, label: &str) {
        distribution(&format!("{label} call_wall"), report.calls_ms.clone());
        for (name, field) in [
            ("writer_wait", 0),
            ("writer_hold", 1),
            ("covered_owned_write_tx", 2),
        ] {
            distribution(&format!("{label} {name}"),report.samples.iter().map(|s|match field{0=>s.writer_wait_ns,1=>s.writer_hold_ns,_=>s.covered_owned_write_tx_ns} as f64/1e6).collect());
        }
        eprintln!(
            "L1 {label} files={} throughput_files_s={:.1} covered_owned_tx_count={}",
            report.files,
            report.files as f64 / (report.calls_ms.iter().sum::<f64>() / 1000.),
            report
                .samples
                .iter()
                .map(|s| s.covered_owned_write_tx_count)
                .sum::<u64>()
        );
    }
}
use fixture::*;
use serde_json::json;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};
use support::library_presence::PresenceFixture;
use tower::ServiceExt;
use workload::*;

#[test]
fn native_playback_persists_during_scan_and_transfer_publication() {
    measure(false);
}
#[test]
fn protocol_playback_persists_during_scan_and_transfer_publication() {
    measure(true);
}
fn measure(protocol: bool) {
    let env = Env::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(exercise(&env, protocol));
}
async fn exercise(env: &Env, protocol: bool) {
    let store = env.fixture.state.store();
    let session = support::session::issue_session(
        &store,
        env.user,
        "l1-player",
        env.playing.file_id,
        BASE / 1000,
    );
    store
        .mutate_playback(
            env.media,
            &store::playback::PlaybackMutation::marks(env.user, -1, -1, Some(true), Some(true)),
            BASE,
        )
        .unwrap();
    env.event(protocol, &session, "start", 1, 0).await;
    let mut sequence = 1;
    let mut position = 0;
    for (phase, (scan, dispersed)) in [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        run_phase(
            env,
            protocol,
            &session,
            (phase, scan, dispersed),
            &mut sequence,
            &mut position,
        )
        .await;
    }
    finish(env, protocol, &session, sequence, position).await;
}
async fn run_phase(
    env: &Env,
    protocol: bool,
    session: &str,
    config: (usize, bool, bool),
    sequence: &mut i64,
    position: &mut i64,
) {
    let (phase, scan, dispersed) = config;
    let store = env.fixture.state.store();
    let barrier = BoundedRendezvous::new(2);
    let (thread_store, templates, root, scope, start) = (
        store.clone(),
        env.templates.clone(),
        env.root_path.clone(),
        env.scope.clone(),
        barrier.clone(),
    );
    let worker = std::thread::spawn(move || {
        run(
            thread_store,
            templates,
            root,
            scope,
            (scan, dispersed, phase),
            start,
        )
    });
    let mut guard = barrier.guard();
    barrier.wait();
    guard.disarm();
    let mut latencies = Vec::new();
    let mut waits = Vec::new();
    let mut holds = Vec::new();
    let mut overlapping = 0;
    while !worker.is_finished() || latencies.len() < 20 {
        if !worker.is_finished() {
            overlapping += 1;
        }
        *sequence += 1;
        *position += 2000;
        let now = BASE + *position;
        env.clock.0.store(now, Ordering::SeqCst);
        let (_, ms, metrics) = env
            .event(protocol, session, "progress", *sequence, *position)
            .await;
        latencies.push(ms);
        if let (Some(wait), Some(hold)) = (metrics.writer_wait_ns, metrics.writer_hold_ns) {
            waits.push(wait as f64 / 1e6);
            holds.push(hold as f64 / 1e6);
        } else {
            assert!(protocol, "native writer metrics must be observed");
        }
        env.assert_progress(session, *sequence, *position, now);
        assert!(latencies.len() < 5000, "background workload must finish");
    }
    let report = worker.join().unwrap();
    let label = format!("protocol={protocol} scan={scan} dispersed={dispersed}");
    summarize(&report, &label);
    distribution(&format!("{label} HTTP"), latencies);
    if waits.is_empty() {
        eprintln!(
            "L1 {label} heartbeat_writer_wait/hold=unavailable; protocol provider does not propagate request metrics"
        );
    } else {
        distribution(&format!("{label} heartbeat_writer_wait"), waits);
        distribution(&format!("{label} heartbeat_writer_hold"), holds);
    }
    eprintln!(
        "L1 {label} overlapping_requests={overlapping} 503=0 durable_verified_every_sequence=true"
    );
    assert!(overlapping > 0);
    assert_eq!(report.samples.len(), 20);
    assert!(
        report
            .samples
            .iter()
            .all(|s| s.outcome == "ok" && s.covered_owned_write_tx_count == 1)
    );
    assert!(
        report.samples.iter().all(
            |s| s.writer_hold_ns < 1_000_000_000 && s.covered_owned_write_tx_ns < 1_000_000_000
        ),
        "actual background writer exceeded1s budget"
    );
}
async fn finish(env: &Env, protocol: bool, session: &str, sequence: i64, position: i64) {
    env.clock.0.store(BASE + position + 2000, Ordering::SeqCst);
    env.event(protocol, session, "stop", sequence + 1, position + 2000)
        .await;
    let reopened = store::Store::open(env.fixture.dir.path().join("data")).unwrap();
    let unit = reopened
        .unit_state(env.user, env.media, -1, -1)
        .unwrap()
        .unwrap();
    assert_eq!(unit.position_ms, position + 2000);
    assert!(unit.favorite);
    assert!(unit.played);
    assert_eq!(unit.play_count, 0);
    assert_eq!(
        reopened.playback_progress(env.user, env.media).unwrap(),
        Some(position + 2000)
    );
    let logs = reopened
        .list_logs(
            10,
            None,
            None,
            None,
            (BASE + position + 2000) / 1000,
            Some(env.user),
        )
        .unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].end_position_ms, position + 2000);
    assert_eq!(logs[0].watched_ms, position + 2000);
    eprintln!(
        "L1 protocol={protocol} reopened position={} marks=true/true play_count=0 logs=1 watch_ms={}",
        unit.position_ms, logs[0].watched_ms
    );
}
