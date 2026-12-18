//! Shared refresh failures retain their category and do not prevent recovery.
use domain::MediaKind;
use media::{CatalogGet, Tmdb, TmdbError};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicUsize, Ordering},
};

struct RendezvousState {
    arrived: usize,
    aborted: bool,
}

struct BoundedRendezvous {
    parties: usize,
    state: Mutex<RendezvousState>,
    changed: Condvar,
}

struct RendezvousGuard {
    rendezvous: Arc<BoundedRendezvous>,
    armed: bool,
}

impl RendezvousGuard {
    fn disarm(&mut self) {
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
    fn new(parties: usize) -> Arc<Self> {
        Arc::new(Self {
            parties,
            state: Mutex::new(RendezvousState {
                arrived: 0,
                aborted: false,
            }),
            changed: Condvar::new(),
        })
    }

    fn guard(self: &Arc<Self>) -> RendezvousGuard {
        RendezvousGuard {
            rendezvous: self.clone(),
            armed: true,
        }
    }

    fn wait(&self) {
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while guard.arrived < self.parties && !guard.aborted {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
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

struct FiniteFailure {
    state: AtomicUsize,
    missing: bool,
}
#[derive(Clone)]
struct Source(Arc<FiniteFailure>);
impl CatalogGet for Source {
    fn get(&self, _: &str) -> Result<String, TmdbError> {
        match self
            .0
            .state
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if self.0.missing {
                    Err(TmdbError::NotFound("real resource missing".into()))
                } else {
                    Err(TmdbError::Http("finite upstream failure".into()))
                }
            }
            Err(2) => Ok(include_str!("fixtures/rich_movie_details.json").into()),
            Err(_) => Err(TmdbError::Parse(
                "competing request must not consume source".into(),
            )),
        }
    }
}

#[test]
fn shared_failures_retain_not_found_or_transport_category_and_allow_recovery() {
    for missing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let source = Arc::new(FiniteFailure {
            state: AtomicUsize::new(0),
            missing,
        });
        let tmdb = Arc::new(
            Tmdb::new_at(
                Source(source.clone()),
                &dir.path().join("cache.db"),
                1_000_000,
            )
            .unwrap(),
        );
        let ready = BoundedRendezvous::new(8);
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let tmdb = tmdb.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    let mut guard = ready.guard();
                    ready.wait();
                    guard.disarm();
                    tmdb.details_with_meta(MediaKind::Movie, "603")
                })
            })
            .collect();
        for worker in workers {
            let error = worker.join().unwrap().unwrap_err();
            if missing {
                assert!(
                    matches!(error, TmdbError::NotFound(ref text) if text == "real resource missing")
                );
            } else {
                assert!(
                    matches!(error, TmdbError::Http(ref text) if text == "finite upstream failure")
                );
            }
        }
        source.state.store(2, Ordering::SeqCst);
        // A real negative remains negative until expiry; a transient never poisons cache.
        if missing {
            tmdb.set_now(1_000_000 + media::DEFAULT_TTL_SECS + 1);
        }
        let recovered = tmdb.details_with_meta(MediaKind::Movie, "603").unwrap();
        assert!(recovered.overview.is_some());
        assert!(!recovered.cast.is_empty());
    }
}

#[derive(Clone)]
struct CompletionSource(Arc<AtomicUsize>);
impl CatalogGet for CompletionSource {
    fn get(&self, key: &str) -> Result<String, TmdbError> {
        match self.0.load(Ordering::SeqCst) {
            0 if key.contains("/season/") => Ok(r#"{"season_number":1,"episodes":[{"episode_number":1},{"episode_number":2}]}"#.into()),
            0 => Ok(r#"{"id":73,"name":"Local fixture","status":"Ended","number_of_seasons":1,"number_of_episodes":3,"seasons":[{"season_number":1,"episode_count":3}]}"#.into()),
            1 => Err(TmdbError::OriginTimeout),
            _ => panic!("a cache-only completion check must never contact origin"),
        }
    }
}

#[test]
fn round35_completion_evidence_never_adopts_stale_display_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicUsize::new(0));
    let tmdb = Tmdb::new_at(
        CompletionSource(mode.clone()),
        &temp.path().join("cache.db"),
        1_000_000,
    )
    .unwrap();
    let show = tmdb.tv_completion_details("73", false).unwrap().unwrap();
    assert_eq!(show.season_counts, [(1, Some(3))]);
    assert_eq!(
        tmdb.completion_season_episodes("73", 1, false)
            .unwrap()
            .unwrap()
            .len(),
        2
    );

    tmdb.set_now(1_000_000 + media::DEFAULT_TTL_SECS + 1);
    mode.store(2, Ordering::SeqCst);
    assert!(tmdb.tv_completion_details("73", true).unwrap().is_none());
    assert!(
        tmdb.completion_season_episodes("73", 1, true)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        tmdb.cached_season_episodes("73", 1).unwrap().unwrap().len(),
        2
    );

    mode.store(1, Ordering::SeqCst);
    assert_eq!(
        tmdb.details_with_meta(MediaKind::Tv, "73")
            .unwrap()
            .status
            .as_deref(),
        Some("Ended")
    );
    assert_eq!(tmdb.season_episodes("73", 1).unwrap().len(), 2);
    assert!(tmdb.tv_completion_details("73", false).unwrap().is_none());
    assert!(
        tmdb.completion_season_episodes("73", 1, false)
            .unwrap()
            .is_none()
    );
}

struct WrongSeason(bool);
impl CatalogGet for WrongSeason {
    fn get(&self, _: &str) -> Result<String, TmdbError> {
        Ok(if self.0 {
            r#"{"season_number":1,"episodes":[{"episode_number":1},{"episode_number":2}]}"#
        } else {
            r#"{"season_number":2,"episodes":[{"season_number":1,"episode_number":1},{"season_number":2,"episode_number":2}]}"#
        }.into())
    }
}

#[test]
fn round35_completion_rejects_a_wrong_season_even_with_the_right_count() {
    for wrong_envelope in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let tmdb = Tmdb::new_at(
            WrongSeason(wrong_envelope),
            &temp.path().join("cache.db"),
            1_000_000,
        )
        .unwrap();
        assert!(!matches!(
            tmdb.completion_season_episodes("73", 2, false),
            Ok(Some(_))
        ));
    }
}
