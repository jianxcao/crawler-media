mod backend;
mod force_refresh;
mod refresh;
mod swr;
pub use backend::CacheBackend;
pub use force_refresh::with_force_refresh;
pub use swr::{PreferStaleOutcome, with_prefer_stale};

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
#[cfg(test)]
use rusqlite::Connection;
use std::sync::Arc;

use crate::client::TmdbError;

pub const DEFAULT_TTL_SECS: i64 = 7 * 24 * 60 * 60;
pub const DISCOVER_TTL_SECS: i64 = 24 * 60 * 60;

/// Volatile discovery / ranking / tag-wall list keys use a 24h TTL and
/// Stale-While-Revalidate; individual work/season/person details keep 7d TTL.
pub fn is_discover_or_list_key(key: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "/trending/",
        "/discover/",
        "/now_playing",
        "/popular",
        "/top_rated",
        "/upcoming",
        "/airing_today",
        "/on_the_air",
        "search_subjects",
        "movie_hot",
        "movie_showing",
        "tv_hot",
        "subject_collection",
    ];
    PATTERNS.iter().any(|pattern| key.contains(pattern))
}

/// Real unix seconds for cache expiry. `new_at(..., 0)` stays available for
/// tests; production `new()` must not use 0 or cache never expires.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

pub struct CatalogCache {
    flights: refresh::Flights,
    backend: Arc<dyn CacheBackend>,
    ttl_secs: i64,
    /// 测试用固定时钟。`None` = 每次访问都取实时时钟（生产路径），
    /// 避免「进程启动时钉死的 now 让缓存永不过期」。
    now: Mutex<Option<i64>>,
    source: crate::response_cache::CacheSource,
}

impl CatalogCache {
    pub fn open(path: impl AsRef<Path>, now: i64) -> Result<Self, TmdbError> {
        Self::open_source(path, now, "tmdb")
    }

    pub fn open_source(
        path: impl AsRef<Path>,
        now: i64,
        source: &'static str,
    ) -> Result<Self, TmdbError> {
        let cache_source = source.parse::<crate::response_cache::CacheSource>()?;
        let conn = crate::response_cache::open(path)?;
        Ok(Self::with_backend(
            Arc::new(backend::OwnedSqlite(Mutex::new(conn))),
            cache_source,
            now,
        ))
    }

    pub fn with_backend(
        backend: Arc<dyn CacheBackend>,
        source: crate::response_cache::CacheSource,
        now: i64,
    ) -> Self {
        Self {
            flights: refresh::Flights::default(),
            backend,
            ttl_secs: DEFAULT_TTL_SECS,
            now: Mutex::new((now != 0).then_some(now)),
            source,
        }
    }

    /// 测试用：把时钟钉到指定值（生产不要调用，0 表示实时）。
    pub fn set_now(&self, now: i64) {
        *self.now.lock() = Some(now);
    }

    fn now_secs(&self) -> i64 {
        self.now.lock().unwrap_or_else(crate::cache::unix_now)
    }

    pub fn get_fresh(&self, key: &str) -> Result<Option<String>, TmdbError> {
        self.load(key, false)
    }

    pub fn get_stale(&self, key: &str) -> Result<Option<String>, TmdbError> {
        self.load(key, true)
    }

    pub fn ttl_for_key(&self, key: &str) -> i64 {
        if is_discover_or_list_key(key) {
            DISCOVER_TTL_SECS.min(self.ttl_secs)
        } else {
            self.ttl_secs
        }
    }

    pub fn put(&self, key: &str, body: &str) -> Result<(), TmdbError> {
        let now = self.now_secs();
        let expires = now + self.ttl_for_key(key);
        self.backend
            .put(self.source, key, body, now, Some(expires))?;
        Ok(())
    }

    /// Decode at the public endpoint's contract before replacing durable bytes.
    pub(crate) fn get_or_fetch<T>(
        &self,
        http: &impl crate::client::CatalogGet,
        key: &str,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<T, TmdbError> {
        if self.source == crate::response_cache::CacheSource::Tmdb {
            let request = crate::CatalogRequest::origin(
                std::time::Instant::now() + crate::TMDB_REQUEST_TIMEOUT,
            );
            request.scope(|| self.get_or_fetch_in_scope(http, key, decode))
        } else {
            self.get_or_fetch_in_scope(http, key, decode)
        }
    }

    /// Trust a durable response only while its cache entry is fresh.
    /// Use the shared refresh flight in the live path, then read the fresh
    /// entry: a refresh that served stale display bytes must not supply evidence.
    pub(crate) fn get_fresh_for_decision<T>(
        &self,
        http: &impl crate::client::CatalogGet,
        key: &str,
        cached_only: bool,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<Option<T>, TmdbError> {
        if !cached_only {
            self.get_or_fetch(http, key, &decode)?;
        }
        self.get_fresh(key)?.as_deref().map(decode).transpose()
    }

    fn get_or_fetch_in_scope<T>(
        &self,
        http: &impl crate::client::CatalogGet,
        key: &str,
        decode: impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<T, TmdbError> {
        crate::catalog_request::check_current()?;
        let force = force_refresh::is_force_refresh() && !force_refresh::already_refreshed(key);
        let mut malformed_fresh = false;
        if !force && let Some(body) = self.get_fresh(key)? {
            match decode(&body) {
                Ok(value) => {
                    tracing::debug!(source = %self.source, path = key, "Metadata cache hit");
                    return Ok(value);
                }
                Err(error @ TmdbError::NotFound(_)) => return Err(error),
                Err(error) => {
                    malformed_fresh = true;
                    tracing::warn!(source = %self.source, path = key, %error, "Malformed fresh Metadata cache; refetching");
                }
            }
        }
        if !force
            && !malformed_fresh
            && swr::is_prefer_stale()
            && is_discover_or_list_key(key)
            && let Some(body) = self.get_stale(key)?
            && let Ok(value) = decode(&body)
        {
            swr::record_stale_key(key);
            tracing::debug!(source = %self.source, path = key, "Discover SWR cache hit; serving valid stale entry");
            return Ok(value);
        }
        let refresh = self.flights.run(key, || {
            // Recheck after election: another leader may have populated the cache.
            if !force && let Some(body) = self.get_fresh(key)? {
                match decode(&body) {
                    Ok(_) => return Ok(Arc::from(body)),
                    Err(error @ TmdbError::NotFound(_)) => return Err(error),
                    Err(_) => {}
                }
            }
            self.refresh_body(http, key, force, &decode)
        });
        let body = match refresh {
            Ok(Ok(body)) => body,
            Ok(Err(error @ TmdbError::OriginTimeout)) => {
                if force {
                    return Err(error);
                }
                return self.stale_or_error(key, error, &decode);
            }
            Ok(Err(error)) => return Err(error),
            Err(refresh::CapacityExhausted) => {
                let error = TmdbError::Http("catalog refresh capacity exhausted".into());
                if force {
                    return Err(error);
                }
                return self.stale_or_error(key, error, &decode);
            }
        };
        decode(&body)
    }

    fn refresh_body<T>(
        &self,
        http: &impl crate::client::CatalogGet,
        key: &str,
        force: bool,
        decode: &impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<Arc<str>, TmdbError> {
        let response = refresh::OriginPermit::acquire().and_then(|_permit| http.get(key));
        let response = match crate::catalog_request::check_current() {
            Ok(()) => response,
            Err(error) => Err(error),
        };
        let fetched = match response {
            Ok(body) => match decode(&body) {
                Ok(_) => {
                    self.put(key, &body)?;
                    if force {
                        force_refresh::mark_refreshed(key);
                    }
                    Ok(Arc::from(body))
                }
                Err(error @ TmdbError::NotFound(_)) => {
                    if !force {
                        self.put(key, &body)?;
                    }
                    return Err(error);
                }
                Err(error) => Err(error),
            },
            Err(TmdbError::NotFound(message)) => {
                if !force {
                    let body = serde_json::json!({
                        "success": false,
                        "status_code": 34,
                        "status_message": message,
                    });
                    self.put(key, &body.to_string())?;
                }
                return Err(TmdbError::NotFound(message));
            }
            Err(error) => Err(error),
        };
        match fetched {
            Ok(body) => Ok(body),
            Err(error) if force => Err(error),
            Err(error) => {
                self.stale_or_error(key, error, &|body| decode(body).map(|_| Arc::from(body)))
            }
        }
    }

    fn stale_or_error<T>(
        &self,
        key: &str,
        error: TmdbError,
        decode: &impl Fn(&str) -> Result<T, TmdbError>,
    ) -> Result<T, TmdbError> {
        if matches!(
            &error,
            TmdbError::NotFound(_) | TmdbError::Cancelled | TmdbError::Deadline
        ) {
            return Err(error);
        }
        // An origin timeout still permits local stale data. A caller leaving
        // does not: check it again before and after the cache IO.
        match crate::catalog_request::check_current() {
            Ok(()) | Err(TmdbError::OriginTimeout) => {}
            Err(error) => return Err(error),
        }
        tracing::warn!(source = %self.source, path = key, %error, "Metadata refresh failed; trying valid stale cache");
        if let Some(body) = self.get_stale(key)? {
            match decode(&body) {
                Ok(value) => {
                    match crate::catalog_request::check_current() {
                        Ok(()) | Err(TmdbError::OriginTimeout) => {}
                        Err(error) => return Err(error),
                    }
                    tracing::info!(source = %self.source, path = key, "Using valid stale Metadata cache");
                    return Ok(value);
                }
                Err(stale_error) => {
                    tracing::warn!(source = %self.source, path = key, %stale_error, "Rejected malformed stale Metadata cache");
                }
            }
        }
        tracing::error!(source = %self.source, path = key, %error, "Metadata unavailable without valid cache");
        Err(error)
    }

    fn load(&self, key: &str, allow_stale: bool) -> Result<Option<String>, TmdbError> {
        let now = self.now_secs();
        let row = self.backend.get(self.source, key)?;
        let Some(row) = row else {
            return Ok(None);
        };
        if !allow_stale
            && let Some(expires) = row.expires_at
            && expires <= now
        {
            return Ok(None);
        }
        Ok(Some(row.body))
    }
}

/// 所有 `CatalogCache` 连接（含 fanart 缓存使用的同一个 `open_source`）统一的
/// **连接级**策略。`busy_timeout`/`foreign_keys` 是连接级设置，bundled 构建默认
/// 5000ms/ON，显式设置是为了不依赖构建默认值；`journal_mode=WAL` 是持久属性。
#[cfg(test)]
fn apply_connection_policy(conn: &Connection) -> Result<(), TmdbError> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "busy_timeout", "5000")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

#[cfg(test)]
mod policy_tests {
    use super::apply_connection_policy;

    /// 连接级 pragma 必须在**我们自己打开的连接**上断言：外部重开连接只会看到
    /// bundled 构建的默认值，证明不了策略被应用。
    #[test]
    fn catalog_cache_connection_policy_sets_timeout_and_foreign_keys() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        apply_connection_policy(&conn).unwrap();
        let timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        let foreign_keys: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
        assert_eq!(foreign_keys, 1);
    }
}
