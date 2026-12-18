#[path = "management/common.rs"]
mod common;

use std::collections::HashMap;
use std::sync::Arc;

use domain::{Media, MediaId, MediaKind};
use parking_lot::Mutex;

type RecordedQuery = (MediaKind, String, Option<u16>);

struct NamesCatalog {
    hits: Vec<media::CatalogHit>,
    details: HashMap<String, Media>,
    recorded_queries: Arc<Mutex<Vec<RecordedQuery>>>,
}

struct OfflineArtwork;
impl api::PosterFetch for OfflineArtwork {
    fn get(&self, _: &str) -> Result<Vec<u8>, String> {
        Ok(b"{}".to_vec())
    }
}

impl api::catalog::Catalog for NamesCatalog {
    fn search_movie(&self, query: &str) -> Result<Vec<media::CatalogHit>, String> {
        self.search_movie_year(query, None)
    }
    fn search_movie_year(
        &self,
        query: &str,
        year: Option<u16>,
    ) -> Result<Vec<media::CatalogHit>, String> {
        self.recorded_queries
            .lock()
            .push((MediaKind::Movie, query.to_string(), year));
        Ok(self.hits.clone())
    }
    fn search_tv(&self, query: &str) -> Result<Vec<media::CatalogHit>, String> {
        self.search_tv_year(query, None)
    }
    fn search_tv_year(
        &self,
        query: &str,
        year: Option<u16>,
    ) -> Result<Vec<media::CatalogHit>, String> {
        self.recorded_queries
            .lock()
            .push((MediaKind::Tv, query.to_string(), year));
        Ok(self.hits.clone())
    }
    fn popular_movie(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(Vec::new())
    }
    fn popular_tv(&self) -> Result<Vec<media::CatalogHit>, String> {
        Ok(Vec::new())
    }
    fn details(&self, _: MediaKind, id: &str) -> Result<Option<Media>, String> {
        Ok(self.details.get(id).cloned())
    }
}

fn tv(title: &str, year: Option<u16>, id: Option<&str>) -> Media {
    Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: title.into(),
        year,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: id.map(str::to_string),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn movie(title: &str, id: Option<&str>) -> Media {
    Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: Some(2023),
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: id.map(str::to_string),
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn hit(media: Media) -> media::CatalogHit {
    media::CatalogHit {
        media,
        poster_path: None,
        backdrop_path: None,
        rating: None,
        vote_count: None,
        popularity: None,
        overview: None,
    }
}

fn rich_hit(
    media: Media,
    poster: Option<&str>,
    backdrop: Option<&str>,
    rating: f32,
    vote_count: u64,
    popularity: f32,
) -> media::CatalogHit {
    media::CatalogHit {
        media,
        poster_path: poster.map(str::to_string),
        backdrop_path: backdrop.map(str::to_string),
        rating: Some(rating),
        vote_count: Some(vote_count),
        popularity: Some(popularity),
        overview: None,
    }
}

fn resolve(wanted: &Media, hits: Vec<media::CatalogHit>) -> Option<Media> {
    resolve_with_details(wanted, hits, HashMap::new())
}

fn resolve_at_path(
    wanted: &Media,
    hits: Vec<media::CatalogHit>,
    rel_path: &str,
) -> (Option<Media>, Vec<RecordedQuery>) {
    let tmp = tempfile::tempdir().unwrap();
    let queries = Arc::new(Mutex::new(Vec::new()));
    let state = common::state(
        tmp.path(),
        Arc::new(common::Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(downloader::MemoryDownloader::new(tmp.path().join("stage"))),
    )
    .with_catalog(Arc::new(NamesCatalog {
        hits,
        details: HashMap::new(),
        recorded_queries: queries.clone(),
    }))
    .with_poster_fetch(Arc::new(OfflineArtwork));
    state.store().insert_media(wanted).unwrap();
    let target = tmp.path().join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let resolved = api::auto_resolve::auto_resolve_media(&state, wanted, &target);
    let captured = queries.lock().clone();
    (resolved, captured)
}

fn resolve_with_details(
    wanted: &Media,
    hits: Vec<media::CatalogHit>,
    details: HashMap<String, Media>,
) -> Option<Media> {
    let tmp = tempfile::tempdir().unwrap();
    let state = common::state(
        tmp.path(),
        Arc::new(common::Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        Arc::new(downloader::MemoryDownloader::new(tmp.path().join("stage"))),
    )
    .with_catalog(Arc::new(NamesCatalog {
        hits,
        details,
        recorded_queries: Arc::new(Mutex::new(Vec::new())),
    }))
    .with_poster_fetch(Arc::new(OfflineArtwork));
    state.store().insert_media(wanted).unwrap();
    api::auto_resolve::auto_resolve_media(&state, wanted, &tmp.path().join("movie.mkv"))
}

#[test]
fn localized_alias_from_details_identifies_an_english_search_candidate() {
    let wanted = movie("大侦探皮卡丘", None);
    let candidate = movie("Pokémon Detective Pikachu", Some("447404"));
    let mut details = candidate.clone();
    details.aliases = vec![wanted.title.clone()];
    assert_eq!(
        resolve_with_details(
            &wanted,
            vec![hit(candidate)],
            HashMap::from([("447404".into(), details)])
        )
        .unwrap()
        .tmdb_id
        .as_deref(),
        Some("447404")
    );
}

#[test]
fn localized_search_matches_original_name_and_known_aliases() {
    let wanted = movie("长安三万里", None);
    let mut catalog = movie("Chang'an", Some("1008042"));
    catalog.original_title = Some("长安三万里".into());
    assert_eq!(
        resolve(&wanted, vec![hit(catalog)])
            .unwrap()
            .tmdb_id
            .as_deref(),
        Some("1008042")
    );

    let wanted = movie("哆啦A梦：大雄的绘画奇遇记", None);
    let mut catalog = movie("Doraemon the Movie: Nobita's Art World Tales", Some("123"));
    catalog.aliases = vec![wanted.title.clone()];
    assert_eq!(
        resolve(&wanted, vec![hit(catalog)])
            .unwrap()
            .tmdb_id
            .as_deref(),
        Some("123")
    );
}

#[test]
fn ambiguous_exact_names_never_bind_the_first_catalog_row() {
    let wanted = movie("Common Name", None);
    assert!(
        resolve(
            &wanted,
            vec![
                hit(movie("Common Name", Some("one"))),
                hit(movie("Common Name", Some("two")))
            ]
        )
        .is_none()
    );
}

#[test]
fn matching_original_name_still_rejects_wrong_year() {
    let wanted = movie("长安三万里", None);
    let mut catalog = movie("Chang'an", Some("1008042"));
    catalog.original_title = Some(wanted.title.clone());
    catalog.year = Some(1993);
    assert!(resolve(&wanted, vec![hit(catalog)]).is_none());
}

#[test]
fn same_name_same_year_picks_dominant_mainstream_over_zero_vote_noise() {
    let wanted = tv("新生", Some(2024), None);
    let main_drama = rich_hit(
        tv("新生", Some(2024), Some("236617")),
        Some("/poster.jpg"),
        Some("/backdrop.jpg"),
        7.1,
        19,
        4.24,
    );
    let micro_drama = rich_hit(
        tv("新生", Some(2024), Some("277080")),
        Some("/micro.jpg"),
        None,
        0.0,
        0,
        0.24,
    );
    let resolved = resolve(&wanted, vec![micro_drama, main_drama]).unwrap();
    assert_eq!(resolved.tmdb_id.as_deref(), Some("236617"));
}

#[test]
fn same_name_same_year_refuses_to_guess_when_both_have_votes() {
    let wanted = tv("新生", Some(2024), None);
    let first = rich_hit(
        tv("新生", Some(2024), Some("236617")),
        Some("/poster1.jpg"),
        Some("/backdrop1.jpg"),
        7.1,
        19,
        4.24,
    );
    let second = rich_hit(
        tv("新生", Some(2024), Some("277080")),
        Some("/poster2.jpg"),
        Some("/backdrop2.jpg"),
        6.5,
        2,
        1.1,
    );
    assert!(resolve(&wanted, vec![first, second]).is_none());
}

#[test]
fn same_name_different_years_without_target_year_never_guesses_dominant() {
    let wanted = tv("新生", None, None);
    let y2024 = rich_hit(
        tv("新生", Some(2024), Some("236617")),
        Some("/poster.jpg"),
        Some("/backdrop.jpg"),
        7.1,
        19,
        4.24,
    );
    let y2015 = rich_hit(
        tv("新生", Some(2015), Some("999999")),
        None,
        None,
        0.0,
        0,
        0.1,
    );
    assert!(resolve(&wanted, vec![y2024, y2015]).is_none());
}

#[test]
fn extracts_year_from_ancestor_dir_and_skips_season_dir_queries() {
    let wanted = tv("新生", None, None);
    let y2024 = hit(tv("新生", Some(2024), Some("236617")));
    let y2015 = hit(tv("新生", Some(2015), Some("999999")));
    let (resolved, queries) = resolve_at_path(
        &wanted,
        vec![y2015, y2024],
        "新生 (2024)/Season 1/新生 - S01E01.strm",
    );
    assert_eq!(resolved.unwrap().tmdb_id.as_deref(), Some("236617"));
    assert!(
        queries
            .iter()
            .all(|(_, q, _)| !q.eq_ignore_ascii_case("Season 1")),
        "Season 1 must never be sent as a search query: {queries:?}"
    );
    assert_eq!(queries[0], (MediaKind::Tv, "新生".to_string(), Some(2024)));
}

#[test]
fn zero_width_characters_do_not_block_exact_title_matching() {
    let wanted = tv("白日提灯", Some(2026), None);
    let candidate = hit(tv("白日提灯\u{200b}", Some(2026), Some("258865")));
    let resolved = resolve(&wanted, vec![candidate]).unwrap();
    assert_eq!(resolved.tmdb_id.as_deref(), Some("258865"));
}

#[test]
fn movie_auto_resolve_passes_release_year_to_catalog_search() {
    let wanted = movie("流浪地球", None);
    let candidate = hit(movie("流浪地球", Some("535167")));
    let (resolved, queries) =
        resolve_at_path(&wanted, vec![candidate], "流浪地球 (2023)/movie.mkv");
    assert_eq!(resolved.unwrap().tmdb_id.as_deref(), Some("535167"));
    assert_eq!(
        queries[0],
        (MediaKind::Movie, "流浪地球".to_string(), Some(2023))
    );
}

#[test]
fn same_name_match_requires_explicit_zero_votes_and_comparable_popularity() {
    let wanted = tv("新生", Some(2024), None);
    let main = rich_hit(
        wanted.clone(),
        Some("/main.jpg"),
        Some("/backdrop.jpg"),
        8.0,
        25,
        20.0,
    );
    let mut main = main;
    main.media.tmdb_id = Some("101".into());
    for (votes, backdrop, popularity, expected) in [
        (None, true, None, None),
        (None, false, Some(0.0), None),
        (Some(0), true, None, None),
        (Some(0), true, Some(4.0), Some("101")),
        (Some(0), true, Some(4.1), None),
        (Some(0), false, None, Some("101")),
    ] {
        let mut other = rich_hit(
            tv("新生", Some(2024), Some("202")),
            Some("/other.jpg"),
            backdrop.then_some("/other-backdrop.jpg"),
            0.0,
            0,
            0.0,
        );
        other.vote_count = votes;
        other.popularity = popularity;
        for candidates in [vec![main.clone(), other.clone()], vec![other, main.clone()]] {
            let found = resolve(&wanted, candidates).and_then(|media| media.tmdb_id);
            assert_eq!(
                found.as_deref(),
                expected,
                "votes={votes:?} backdrop={backdrop} popularity={popularity:?}"
            );
        }
    }
}
