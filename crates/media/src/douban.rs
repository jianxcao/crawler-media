mod subject;
pub use subject::DoubanSubject;

use std::path::Path;

use domain::{Media, MediaId, MediaKind};
use serde::Deserialize;

use crate::cache::CatalogCache;
use crate::client::{CatalogGet, TmdbError};
use crate::parse::CatalogHit;

pub struct Douban<H> {
    http: H,
    cache: CatalogCache,
}

impl<H: CatalogGet> Douban<H> {
    pub fn new(http: H, catalog_db: &Path) -> Result<Self, TmdbError> {
        // now = 0 → CatalogCache 走实时时钟（生产路径缓存正常过期）。
        Self::new_at(http, catalog_db, 0)
    }

    pub fn new_at(http: H, catalog_db: &Path, now: i64) -> Result<Self, TmdbError> {
        Ok(Self {
            http,
            cache: CatalogCache::open_source(catalog_db, now, "douban")?,
        })
    }

    pub fn with_cache(http: H, cache: CatalogCache) -> Self {
        Self { http, cache }
    }

    pub fn set_now(&self, now: i64) {
        self.cache.set_now(now);
    }

    pub fn search_movie(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_suggest(MediaKind::Movie, query)
    }

    pub fn search_tv(&self, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_suggest(MediaKind::Tv, query)
    }

    pub fn popular_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Movie, &popular_path("movie"))
    }

    pub fn popular_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Tv, &popular_path("tv"))
    }

    pub fn top_rated_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Movie, &tagged_path("movie", "豆瓣高分"))
    }

    pub fn top_rated_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Tv, &tagged_path("tv", "豆瓣高分"))
    }

    pub fn now_playing_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_subject_collection(
            MediaKind::Movie,
            "/rexxar/api/v2/subject_collection/movie_showing/items?start=0&count=20",
        )
    }

    pub fn on_the_air_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Tv, &tagged_path("tv", "最新"))
    }

    pub fn trending_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_subject_collection(
            MediaKind::Movie,
            "/rexxar/api/v2/subject_collection/movie_hot_gaia/items?start=0&count=20",
        )
    }

    pub fn trending_tv(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_subject_collection(
            MediaKind::Tv,
            "/rexxar/api/v2/subject_collection/tv_hot/items?start=0&count=20",
        )
    }

    /// 豆瓣榜单集合（例如实时热门榜 tv_hot / tv_real_time_hotest 等）
    pub fn subject_collection(
        &self,
        kind: MediaKind,
        collection_id: &str,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        let path =
            format!("/rexxar/api/v2/subject_collection/{collection_id}/items?start=0&count=20");
        self.cached_subject_collection(kind, &path)
    }

    pub fn upcoming_movie(&self) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(MediaKind::Movie, &tagged_path("movie", "最新"))
    }

    /// Map a TMDB discover query onto Douban tags where one exists.
    /// Unmapped queries (networks, runtime windows, votes) return empty.
    pub fn filtered(&self, kind: MediaKind, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        let Some(tag) = douban_tag_for_query(kind, query) else {
            return Ok(Vec::new());
        };
        self.cached_popular(kind, &tagged_path(kind_key(kind), tag))
    }

    /// Direct tag wall — the douban wall's own section table passes the real
    /// Douban tag (实时热榜/经典/冷门佳片/IMAX…) instead of a TMDB query.
    pub fn tagged(&self, kind: MediaKind, tag: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(kind, &tagged_path(kind_key(kind), tag))
    }

    /// Paginated direct tag wall.
    pub fn tagged_paged(
        &self,
        kind: MediaKind,
        tag: &str,
        page: i64,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cached_popular(kind, &tagged_path_paged(kind_key(kind), tag, page))
    }

    /// Paginated tag wall for a collection listing (page 1-based, 20/page).
    pub fn filtered_paged(
        &self,
        kind: MediaKind,
        query: &str,
        page: i64,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        let Some(tag) = douban_tag_for_query(kind, query) else {
            return Ok(Vec::new());
        };
        self.cached_popular(kind, &tagged_path_paged(kind_key(kind), tag, page))
    }

    fn cached_suggest(&self, kind: MediaKind, query: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cache.get_or_fetch(
            &self.http,
            &format!("/j/subject_suggest?q={}", encode(query)),
            |body| {
                crate::contracts::json(body)?;
                parse_suggest(kind, body)
            },
        )
    }

    fn cached_popular(&self, kind: MediaKind, path: &str) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cache.get_or_fetch(&self.http, path, |body| {
            crate::contracts::json(body)?;
            parse_popular(kind, body)
        })
    }

    fn cached_subject_collection(
        &self,
        kind: MediaKind,
        path: &str,
    ) -> Result<Vec<CatalogHit>, TmdbError> {
        self.cache.get_or_fetch(&self.http, path, |body| {
            crate::contracts::object(body, &["subject_collection_items"])?;
            parse_subject_collection(kind, body)
        })
    }

    /// 豆瓣 subject 详情：抓移动端 Rexxar JSON `/rexxar/api/v2/movie/{id}?for_mobile=1`
    /// 解析标题/原名/年份/别名/类型。
    pub fn detail(&self, id: &str) -> Result<Option<Media>, TmdbError> {
        validate_subject_id(id)?;
        let path = format!("/rexxar/api/v2/movie/{id}?for_mobile=1");
        match self
            .cache
            .get_or_fetch(&self.http, &path, |body| parse_rexxar_detail(id, body))
        {
            Ok(media) => Ok(Some(media)),
            Err(TmdbError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn popular_path(kind: &str) -> String {
    tagged_path(kind, "热门")
}

fn kind_key(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie | MediaKind::Video => "movie",
        MediaKind::Tv => "tv",
    }
}

/// TMDB discover query → Douban tag name. Returns None when Douban has no
/// equivalent row (networks, vote thresholds, runtime, date windows).
fn douban_tag_for_query(kind: MediaKind, query: &str) -> Option<&'static str> {
    let lang = |key: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(key))
            .map(str::to_string)
    };
    match kind {
        MediaKind::Movie | MediaKind::Video => {
            if let Some(language) = lang("with_original_language=") {
                return match language.as_str() {
                    "zh" => Some("华语"),
                    "ja" => Some("日本"),
                    "ko" => Some("韩国"),
                    "en" => Some("欧美"),
                    _ => None,
                };
            }
            if let Some(genres) = lang("with_genres=") {
                return match genres.as_str() {
                    "878" => Some("科幻"),
                    "28" => Some("动作"),
                    "53" => Some("悬疑"),
                    "35" => Some("喜剧"),
                    "10749" => Some("爱情"),
                    "27" => Some("恐怖"),
                    "16" => Some("动画"),
                    "99" => Some("纪录片"),
                    _ => None,
                };
            }
            // 高分经典：豆瓣 tag「豆瓣高分」（可翻页）。
            if query.contains("vote_average.desc") && !query.contains("with_") {
                return Some("豆瓣高分");
            }
            None
        }
        MediaKind::Tv => {
            if let Some(language) = lang("with_original_language=") {
                return match language.as_str() {
                    "zh" => Some("国产剧"),
                    "ja" => Some("日剧"),
                    "ko" => Some("韩剧"),
                    "en" => Some("美剧"),
                    _ => None,
                };
            }
            if let Some(genres) = lang("with_genres=") {
                return match genres.as_str() {
                    "16" => Some("动漫"),
                    "99" => Some("纪录片"),
                    _ => None,
                };
            }
            if let Some(country) = lang("with_origin_country=") {
                return match country.as_str() {
                    "US" => Some("美剧"),
                    "GB" => Some("英剧"),
                    _ => None,
                };
            }
            None
        }
    }
}

/// Douban tag name → `/j/search_subjects` path.
fn tagged_path(kind: &str, tag: &str) -> String {
    format!(
        "/j/search_subjects?type={kind}&tag={}&page_limit=20&page_start=0",
        encode(tag)
    )
}

/// Paginated `/j/search_subjects` path (page 1-based, 20 per page).
fn tagged_path_paged(kind: &str, tag: &str, page: i64) -> String {
    let start = (page - 1).max(0) * 20;
    format!(
        "/j/search_subjects?type={kind}&tag={}&page_limit=20&page_start={start}",
        encode(tag)
    )
}

#[derive(Deserialize)]
struct SuggestHit {
    id: String,
    title: Option<String>,
    year: Option<String>,
    img: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    episode: Option<String>,
}

#[derive(Deserialize)]
struct PopularResponse {
    subjects: Vec<PopularHit>,
}

#[derive(Deserialize)]
struct PopularHit {
    id: String,
    title: String,
    cover: Option<String>,
    #[serde(default)]
    rate: Option<String>,
}

#[derive(Deserialize)]
struct SubjectCollectionResponse {
    #[serde(default)]
    subject_collection_items: Vec<SubjectCollectionItem>,
}

#[derive(Deserialize)]
struct SubjectCollectionItem {
    id: String,
    title: String,
    year: Option<String>,
    #[serde(default)]
    card_subtitle: Option<String>,
    #[serde(default)]
    pic: Option<SubjectCollectionPic>,
    #[serde(default)]
    cover: Option<SubjectCollectionCover>,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default)]
    rating: Option<SubjectCollectionRating>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct SubjectCollectionPic {
    normal: Option<String>,
    large: Option<String>,
}

#[derive(Deserialize)]
struct SubjectCollectionCover {
    url: Option<String>,
}

#[derive(Deserialize)]
struct SubjectCollectionRating {
    value: Option<f32>,
}

fn parse_suggest(kind: MediaKind, body: &str) -> Result<Vec<CatalogHit>, TmdbError> {
    let parsed: Vec<SuggestHit> = serde_json::from_str(body)?;
    parsed
        .into_iter()
        .filter(|hit| {
            let effective = if hit
                .episode
                .as_deref()
                .is_some_and(|ep| !ep.trim().is_empty())
            {
                Some("tv")
            } else {
                hit.kind.as_deref()
            };
            matches_kind(kind, effective)
        })
        .map(|hit| to_hit(kind, hit.id, hit.title, hit.year, hit.img, None))
        .collect()
}

fn parse_popular(kind: MediaKind, body: &str) -> Result<Vec<CatalogHit>, TmdbError> {
    let parsed: PopularResponse = serde_json::from_str(body)?;
    parsed
        .subjects
        .into_iter()
        .map(|hit| to_hit(kind, hit.id, Some(hit.title), None, hit.cover, hit.rate))
        .collect()
}

fn parse_subject_collection(kind: MediaKind, body: &str) -> Result<Vec<CatalogHit>, TmdbError> {
    let parsed: SubjectCollectionResponse = serde_json::from_str(body)?;
    parsed
        .subject_collection_items
        .into_iter()
        .map(|item| {
            let poster = item
                .pic
                .as_ref()
                .and_then(|p| p.normal.clone().or_else(|| p.large.clone()))
                .or_else(|| item.cover.as_ref().and_then(|c| c.url.clone()))
                .or(item.cover_url);
            let year = item
                .year
                .or_else(|| {
                    item.card_subtitle
                        .as_deref()
                        .and_then(|sub| sub.split('/').next())
                        .map(|y| y.trim().to_string())
                })
                .and_then(|y| y.parse::<u16>().ok());
            let rating = item.rating.and_then(|r| r.value).filter(|&v| v > 0.0);
            Ok(CatalogHit {
                media: Media {
                    id: MediaId::new(),
                    kind,
                    title: crate::parse::strip_zero_width(&item.title),
                    year,
                    original_title: None,
                    aliases: Vec::new(),
                    tmdb_id: None,
                    douban_id: Some(item.id),
                    tvdb_id: None,
                    bangumi_id: None,
                    anilist_id: None,
                },
                poster_path: poster.filter(|path| !path.is_empty()),
                backdrop_path: None,
                rating,
                vote_count: None,
                popularity: None,
                overview: crate::parse::clean_opt_text(item.description),
            })
        })
        .collect()
}

fn matches_kind(kind: MediaKind, raw: Option<&str>) -> bool {
    !matches!(
        (kind, raw),
        (MediaKind::Movie, Some("tv")) | (MediaKind::Tv, Some("movie") | None)
    )
}

fn to_hit(
    kind: MediaKind,
    id: String,
    title: Option<String>,
    year: Option<String>,
    poster: Option<String>,
    rate: Option<String>,
) -> Result<CatalogHit, TmdbError> {
    let title = title.ok_or_else(|| TmdbError::Parse("missing title".into()))?;
    Ok(CatalogHit {
        media: Media {
            id: MediaId::new(),
            kind,
            title: crate::parse::strip_zero_width(&title),
            year: year.and_then(|value| value.parse().ok()),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: Some(id),
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        },
        poster_path: poster.filter(|path| !path.is_empty()),
        backdrop_path: None,
        rating: rate.and_then(|value| value.parse::<f32>().ok()),
        vote_count: None,
        popularity: None,
        overview: None,
    })
}

fn encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            _ => {
                use std::fmt::Write;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

pub(super) fn validate_subject_id(id: &str) -> Result<(), TmdbError> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(TmdbError::Parse(format!("invalid Douban subject id: {id}")));
    }
    Ok(())
}

pub(super) fn check_rexxar_not_found(v: &serde_json::Value, id: &str) -> Result<(), TmdbError> {
    if v.get("code").and_then(|c| c.as_i64()) == Some(5000)
        || ["msg", "localized_message"].iter().any(|field| {
            v.get(*field).and_then(|m| m.as_str()).is_some_and(|m| {
                let lower = m.to_ascii_lowercase();
                lower.contains("not_found") || lower.contains("not found") || m.contains("不存在")
            })
        })
    {
        return Err(TmdbError::NotFound(id.to_string()));
    }
    Ok(())
}

fn parse_rexxar_detail(id: &str, body: &str) -> Result<Media, TmdbError> {
    let v = crate::contracts::json(body)?;
    check_rexxar_not_found(&v, id)?;
    if !v.is_object() {
        return Err(TmdbError::Parse(
            "expected Douban subject JSON object".into(),
        ));
    }
    if let Some(actual_id) = v.get("id") {
        let matches = actual_id.as_str().map_or_else(
            || {
                actual_id
                    .as_u64()
                    .is_some_and(|n| id.parse::<u64>().ok() == Some(n))
            },
            |s| s == id,
        );
        if !matches {
            return Err(TmdbError::Parse("mismatched Douban subject id".into()));
        }
    }
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TmdbError::Parse("missing Douban subject title".into()))?
        .to_string();
    let original_title = v
        .get("original_title")
        .and_then(|t| t.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != title)
        .map(str::to_string);
    let year = v.get("year").and_then(|y| {
        y.as_str()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .or_else(|| y.as_u64().and_then(|n| u16::try_from(n).ok()))
    });
    let is_tv = rexxar_is_tv(&v);
    let aliases = v
        .get("aka")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Media {
        id: MediaId::new(),
        kind: if is_tv {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        },
        title,
        year,
        original_title,
        aliases,
        tmdb_id: None,
        douban_id: Some(id.to_string()),
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    })
}

fn rexxar_is_tv(v: &serde_json::Value) -> bool {
    v.get("type").and_then(|s| s.as_str()) == Some("tv")
        || v.get("subtype").and_then(|s| s.as_str()) == Some("tv")
        || v.get("is_tv").and_then(|b| b.as_bool()) == Some(true)
        || v.get("episodes_count")
            .and_then(|n| n.as_u64())
            .is_some_and(|n| n > 0)
        || v.get("episodes_count")
            .and_then(|s| s.as_str())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::parse_rexxar_detail;
    use crate::client::TmdbError;
    use domain::MediaKind;

    #[test]
    fn parses_rexxar_movie_detail() {
        let json = r#"{"id":"1292052","title":"肖申克的救赎","year":"1994","type":"movie","subtype":"movie"}"#;
        let media = parse_rexxar_detail("1292052", json).unwrap();
        assert_eq!(media.title, "肖申克的救赎");
        assert_eq!(media.year, Some(1994));
        assert_eq!(media.kind, MediaKind::Movie);
    }

    #[test]
    fn parses_rexxar_tv_detail() {
        let json = r#"{"id":"3016187","title":"权力的游戏","year":"2011","type":"movie","subtype":"tv","episodes_count":73}"#;
        let media = parse_rexxar_detail("3016187", json).unwrap();
        assert_eq!(media.title, "权力的游戏");
        assert_eq!(media.year, Some(2011));
        assert_eq!(media.kind, MediaKind::Tv);
    }

    #[test]
    fn rexxar_code_5000_is_not_found() {
        let json = r#"{"code":5000,"msg":"subject_not_found"}"#;
        assert!(matches!(
            parse_rexxar_detail("99999999", json),
            Err(TmdbError::NotFound(_))
        ));
    }

    #[test]
    fn detail_and_subject_reject_unsafe_ids_before_upstream_fetch() {
        struct PanicGet;
        impl crate::CatalogGet for PanicGet {
            fn get(&self, path: &str) -> Result<String, TmdbError> {
                panic!("unexpected upstream request for invalid id: {path}");
            }
        }

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let douban = super::Douban::new(PanicGet, &dir.path().join("cache.db")).unwrap();
        for bad_id in [
            "",
            "1292052?foo=1",
            "1292052/../../x",
            "1292052#frag",
            " 1292052",
        ] {
            assert!(
                matches!(douban.detail(bad_id), Err(TmdbError::Parse(_))),
                "detail({bad_id:?}) should reject unsafe id"
            );
            assert!(
                matches!(
                    douban.subject_with_credits(bad_id),
                    Err(TmdbError::Parse(_))
                ),
                "subject_with_credits({bad_id:?}) should reject unsafe id"
            );
        }
    }
}
