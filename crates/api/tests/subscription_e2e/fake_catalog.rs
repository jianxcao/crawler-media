//! Catalog (TMDB stand-in) with per-episode air dates, plus TV helpers.

use std::sync::Arc;

use api::catalog::Catalog;
use domain::SubscribeId;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::harness::{Harness, TOKEN};

type OnCompletion = dyn FnOnce(&str, u32) + Send;
type ObserveEpisodes = dyn Fn(&mut Vec<media::SeasonEpisode>) -> Result<(), String> + Send + Sync;

#[derive(Default)]
pub struct FakeCatalog {
    /// season -> [(episode, air_date YYYY-MM-DD)]
    pub episodes: Mutex<Vec<(u32, u32, Option<String>)>>,
    /// Optional TMDB series status (e.g. "Ended", "Returning Series").
    pub show_status: Mutex<Option<String>>,
    pub series_counts: Mutex<(Option<u32>, Option<u32>)>,
    pub season_counts: Mutex<Vec<(u32, Option<u32>)>>,
    pub observe_episodes: Mutex<Option<Arc<ObserveEpisodes>>>,
    pub on_completion: Mutex<Option<(u32, Box<OnCompletion>)>>,
    pub completion_missing_id: Mutex<Option<String>>,
}

impl FakeCatalog {
    pub fn with_episodes(rows: &[(u32, u32, Option<String>)]) -> Arc<Self> {
        Arc::new(Self {
            episodes: Mutex::new(rows.to_vec()),
            show_status: Mutex::new(None),
            series_counts: Mutex::new((None, None)),
            season_counts: Mutex::new(Vec::new()),
            observe_episodes: Mutex::new(None),
            on_completion: Mutex::new(None),
            completion_missing_id: Mutex::new(None),
        })
    }

    pub fn set_status(&self, status: Option<&str>) {
        *self.show_status.lock() = status.map(str::to_string);
    }
}

impl Catalog for FakeCatalog {
    fn search_movie(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn search_tv(&self, _: &str) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(vec![])
    }
    fn details(&self, _: domain::MediaKind, _: &str) -> Result<Option<domain::Media>, String> {
        Ok(None)
    }
    fn metadata(&self, _: domain::MediaKind, _: &str) -> Result<Option<media::ItemMeta>, String> {
        let status = self.show_status.lock().clone();
        let (seasons, episodes) = *self.series_counts.lock();
        Ok(status.map(|status| media::ItemMeta {
            status: Some(status),
            number_of_seasons: seasons,
            number_of_episodes: episodes,
            ..Default::default()
        }))
    }
    fn tv_completion_details(
        &self,
        id: &str,
        _: bool,
    ) -> Result<Option<media::TvCompletionDetails>, String> {
        if self.completion_missing_id.lock().as_deref() == Some(id) {
            return Ok(None);
        }
        let (seasons, episodes) = *self.series_counts.lock();
        Ok(Some(media::TvCompletionDetails {
            status: self.show_status.lock().clone(),
            number_of_seasons: seasons,
            number_of_episodes: episodes,
            season_counts: self.season_counts.lock().clone(),
        }))
    }
    fn completion_season_episodes(
        &self,
        id: &str,
        season: u32,
        _: bool,
    ) -> Result<Option<Vec<media::SeasonEpisode>>, String> {
        let result = self.season_episodes(id, season)?;
        let on_completion = self
            .on_completion
            .lock()
            .take_if(|(target, _)| *target == season);
        if let Some((_, on_completion)) = on_completion {
            on_completion(id, season);
        }
        Ok(Some(result))
    }
    fn season_episodes(&self, _: &str, season: u32) -> Result<Vec<media::SeasonEpisode>, String> {
        let mut episodes = self
            .episodes
            .lock()
            .iter()
            .filter(|(s, _, _)| *s == season)
            .map(|(_, ep, air)| media::SeasonEpisode {
                episode_number: *ep,
                air_date: air.clone(),
            })
            .collect();
        let observe = self.observe_episodes.lock().clone();
        if let Some(observe) = observe {
            observe(&mut episodes)?;
        }
        Ok(episodes)
    }
}

/// `YYYY-MM-DD` for today (UTC) shifted by `days`.
pub fn date_in(days: i64) -> String {
    let secs = api::job_loop::unix_now() + days * 86_400;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

async fn rule_set(h: &Harness, name: &str) -> String {
    let response = tower::ServiceExt::oneshot(
        h.app.clone(),
        super::common::request(
            "POST",
            "/api/v1/rule-sets",
            Some(TOKEN),
            json!({
                "name": name,
                "atoms": [
                    { "kind": "resolution", "value": "1080p", "priority": 100 },
                    { "kind": "title_match", "value": "Long", "priority": 80 }
                ]
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    super::common::json_data(response).await["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// TV Subscribe for "The Long Watch" (1080p filter) with `coverage` and extra fields.
pub async fn tv_subscribe(h: &Harness, coverage: Value, extra: Value) -> SubscribeId {
    let payload = tv_subscribe_payload(h, coverage, extra).await;
    let response = tower::ServiceExt::oneshot(
        h.app.clone(),
        super::common::request("POST", "/api/v1/subscriptions", Some(TOKEN), payload),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    super::common::json_data(response).await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

pub async fn tv_subscribe_payload(h: &Harness, coverage: Value, extra: Value) -> Value {
    let filter_id = rule_set(h, "long-watch-1080p").await;
    let mut payload = json!({
        "media": { "kind": "tv", "title": "The Long Watch", "tmdb_id": "100" },
        "coverage": coverage,
        "fetch_mode": "search",
        "filter_id": filter_id,
        "wash_cut": false,
        "full_season_pack": false
    });
    if let (Some(target), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            target.insert(k.clone(), v.clone());
        }
    }
    payload
}

/// Select the alias in the fixture's SQLite library, rather than adding a
/// non-target alias (which deliberately leaves the live TMDB ID alone).
pub fn retarget_tv_catalog(store: &store::Store, media: domain::MediaId, target: &str) {
    store
        .add_media_alias(
            media,
            &domain::MediaAlias {
                source: "tmdb".into(),
                kind: domain::MediaKind::Tv,
                external_id: target.into(),
            },
        )
        .unwrap();
    let mut conn = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "UPDATE media_aliases SET is_refresh_target=0
         WHERE media_id=?1 AND source='tmdb' AND kind='tv' AND is_refresh_target=1",
        [media.to_string()],
    )
    .unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE media_aliases SET is_refresh_target=1
         WHERE media_id=?1 AND source='tmdb' AND kind='tv' AND external_id=?2",
            rusqlite::params![media.to_string(), target],
        )
        .unwrap(),
        1
    );
    assert_eq!(
        tx.execute(
            "UPDATE media SET metadata_revision=metadata_revision+1 WHERE media_id=?1",
            [media.to_string()],
        )
        .unwrap(),
        1
    );
    tx.commit().unwrap();
    assert_eq!(
        store.get_media(media).unwrap().unwrap().tmdb_id.as_deref(),
        Some(target)
    );
}
