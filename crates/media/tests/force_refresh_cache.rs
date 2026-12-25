use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use media::cache::with_force_refresh;
use media::{CatalogGet, Tmdb, TmdbError};
use parking_lot::Mutex;

const NOW: i64 = 1_700_000_000;

enum Mode {
    Ok(String),
    HttpErr(String),
    OriginTimeout,
    NotFound(String),
}

struct SwitchableGet {
    mode: Arc<Mutex<Mode>>,
    calls: Arc<AtomicUsize>,
}

impl CatalogGet for SwitchableGet {
    fn get(&self, _path: &str) -> Result<String, TmdbError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &*self.mode.lock() {
            Mode::Ok(body) => Ok(body.clone()),
            Mode::HttpErr(msg) => Err(TmdbError::Http(msg.clone())),
            Mode::OriginTimeout => Err(TmdbError::OriginTimeout),
            Mode::NotFound(msg) => Err(TmdbError::NotFound(msg.clone())),
        }
    }
}

fn movie_body(title: &str) -> String {
    serde_json::json!({
        "id": 603,
        "title": title,
        "original_title": title,
        "release_date": "1999-03-31",
        "overview": format!("overview for {title}"),
    })
    .to_string()
}

#[test]
fn force_refresh_bypasses_fresh_cache_updates_db_and_dedups_within_scope() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let db = dir.path().join("cache.db");
    let mode = Arc::new(Mutex::new(Mode::Ok(movie_body("Old Title"))));
    let calls = Arc::new(AtomicUsize::new(0));
    let tmdb = Tmdb::new_at(
        SwitchableGet {
            mode: mode.clone(),
            calls: calls.clone(),
        },
        &db,
        NOW,
    )
    .unwrap();

    // Populate fresh cache (7-day TTL).
    let first = tmdb.movie_details("603").unwrap();
    assert_eq!(first.title, "Old Title");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Normal call hits fresh cache.
    let cached = tmdb.movie_details("603").unwrap();
    assert_eq!(cached.title, "Old Title");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Change upstream response while cache is still fresh.
    *mode.lock() = Mode::Ok(movie_body("New Title"));

    // Force refresh bypasses fresh cache once, updates cache.db, and reuses within scope.
    let (r1, r2) = with_force_refresh(|| {
        let a = tmdb.movie_details("603").unwrap();
        let b = tmdb.movie_details("603").unwrap();
        (a, b)
    });
    assert_eq!(r1.title, "New Title");
    assert_eq!(r2.title, "New Title");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Subsequent normal call outside scope sees the updated cached body.
    let after = tmdb.movie_details("603").unwrap();
    assert_eq!(after.title, "New Title");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn force_refresh_returns_error_and_preserves_cache_on_upstream_failures() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let db = dir.path().join("cache.db");
    let mode = Arc::new(Mutex::new(Mode::Ok(movie_body("Good Cached Title"))));
    let calls = Arc::new(AtomicUsize::new(0));
    let tmdb = Tmdb::new_at(
        SwitchableGet {
            mode: mode.clone(),
            calls: calls.clone(),
        },
        &db,
        NOW,
    )
    .unwrap();

    assert_eq!(
        tmdb.movie_details("603").unwrap().title,
        "Good Cached Title"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for failure in [
        Mode::HttpErr("500 internal error".into()),
        Mode::OriginTimeout,
        Mode::Ok("{not valid json".into()),
        Mode::NotFound("gone".into()),
    ] {
        *mode.lock() = failure;
        let res = with_force_refresh(|| tmdb.movie_details("603"));
        assert!(
            res.is_err(),
            "force refresh must return Err on upstream failure, never stale cache"
        );
        // Existing valid cache entry must stay intact and not be replaced by error/negative cache.
        let preserved = tmdb.movie_details("603").unwrap();
        assert_eq!(preserved.title, "Good Cached Title");
    }
}
