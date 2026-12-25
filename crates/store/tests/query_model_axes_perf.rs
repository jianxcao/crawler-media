//! Orthogonal release representatives for the remaining local §9.2 axes.
//! AXIS_SIZE=100000 cargo test --release -p store --test query_model_axes_perf -- --ignored --nocapture --test-threads=1
use domain::{LibraryId, MediaKind, ProtocolParent, ProtocolSort, ProtocolSortKey};
use std::time::Instant;
use store::{
    Store,
    library_query::{
        BrowseFilter, BrowseOrder, BrowsePage, FacetRequest, FacetTier, LibraryQuery,
        items::QueryWorkStats,
    },
};
mod actors {
    use super::*;

    fn set_cast(store: &Store, library: LibraryId, people: usize) {
        let cast = (0..people)
            .map(|index| serde_json::json!({"name":format!("Actor {index}")}))
            .collect::<Vec<_>>();
        let field = serde_json::json!({"state":"value","value":cast}).to_string();
        let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        db.execute(
            "UPDATE library_metadata_inputs SET fields_json=json_set(fields_json,'$.cast',json(?1)), present_fields_json='[\"genres\",\"year\",\"cast\"]' WHERE library_id=?2",
            rusqlite::params![field, library.to_string()],
        )
        .unwrap();
        drop(db);
        repair(store, library, &format!("cast-{people}"));
    }

    fn measure_cast(store: &Store, library: LibraryId, size: usize, people: usize) {
        let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        let rows: i64 = db
            .query_row(
                "SELECT count(*) FROM library_protocol_people WHERE library_id=?1 AND role='Actor'",
                [library.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, (size * people) as i64);
        drop(db);
        let mut query = support::protocol();
        query.parent = ProtocolParent::Library(library);
        query.limit = 100;
        measure(&format!("actors_{people}_protocol"), size as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            (page.total, work)
        });
        if people > 0 {
            query.person_ids = vec![
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"name:actor 0:Actor").to_string(),
            ];
            measure(
                &format!("actors_{people}_person_filter"),
                size as u64,
                || {
                    let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
                    (page.total, work)
                },
            );
        }
        db_sizes(store, &format!("actors_{people}"));
    }

    pub(super) fn run(size: usize) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let library = fixed_library(&store, MediaKind::Movie, "axis-actors");
        support::seed_into(
            &store,
            MediaKind::Movie,
            0,
            size,
            library,
            "/query-work/movie",
        );
        measure_cast(&store, library, size, 0);
        for people in [20, 100] {
            let started = Instant::now();
            set_cast(&store, library, people);
            println!(
                "actors_{people}_repair_ms={:.3}",
                started.elapsed().as_secs_f64() * 1_000.
            );
            measure_cast(&store, library, size, people);
        }
    }
}
mod hierarchy {
    use super::*;
    use domain::ProtocolItemType;

    fn measure_page(
        store: &Store,
        label: &str,
        query: &domain::ProtocolItemQuery,
        expected: usize,
    ) {
        measure(label, expected as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(query).unwrap();
            assert_eq!(page.items.len(), expected.min(query.limit));
            (page.total, work)
        });
    }

    pub(super) fn run(size: usize) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let library = fixed_library(&store, MediaKind::Tv, "axis-tv-hierarchy");
        support::seed_into(&store, MediaKind::Tv, 0, size, library, "/query-work/tv");
        let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        db.execute(
            "INSERT INTO library_file_units(file_id,library_id,media_id,season,episode)
             SELECT file_id,library_id,media_id,1,1 FROM library_files WHERE library_id=?1",
            [library.to_string()],
        )
        .unwrap();
        drop(db);
        repair(&store, library, "tv-units");
        let root_id = store
            .list_library_roots()
            .unwrap()
            .into_iter()
            .find(|row| row.library_id == library.to_string())
            .unwrap()
            .id;
        let first = media_id(MediaKind::Tv, 0);
        let mut query = support::protocol();
        query.parent = ProtocolParent::Library(library);
        query.limit = 100;
        query.include_types = vec![ProtocolItemType::Series];
        measure_page(&store, "hierarchy_series", &query, size);
        query.parent = ProtocolParent::Series(first);
        query.include_types = vec![ProtocolItemType::Season];
        measure_page(&store, "hierarchy_season", &query, 1);
        query.parent = ProtocolParent::Season(first, 1);
        query.series_id = Some(first);
        query.season = Some((first, 1));
        query.include_types = vec![ProtocolItemType::Episode];
        query.sort = vec![
            ProtocolSort {
                key: ProtocolSortKey::SeasonNumber,
                descending: false,
            },
            ProtocolSort {
                key: ProtocolSortKey::EpisodeNumber,
                descending: false,
            },
        ];
        measure_page(&store, "hierarchy_episode_explicit_unit_default", &query, 1);
        query.parent = ProtocolParent::Folder { root_id };
        query.series_id = None;
        query.season = None;
        measure_page(&store, "hierarchy_folder_episodes", &query, size);
        query.parent = ProtocolParent::Library(library);
        query.include_types = vec![ProtocolItemType::Series, ProtocolItemType::Episode];
        query.sort.clear();
        measure_page(&store, "hierarchy_mixed", &query, size * 2);
        db_sizes(&store, "hierarchy_tv");
    }
}
mod metadata {
    use super::*;

    fn genre(name: &str) -> serde_json::Value {
        serde_json::json!({"source":"fixture","name":name,"filter_key":name})
    }

    fn nfo(name: &str) -> String {
        serde_json::json!({
            "genres":{"state":"value","value":[genre(name)]},
            "year":{"state":"value","value":2024}
        })
        .to_string()
    }

    fn adopted(name: &str) -> (String, String) {
        let value = genre(name);
        (
            serde_json::json!([value.clone()]).to_string(),
            serde_json::json!({
                "fields":{"genres":{"state":"value","value":[value]}},
                "padding":"x".repeat(8192)
            })
            .to_string(),
        )
    }

    fn add_conflicting_metadata(store: &Store, library: LibraryId, size: usize) {
        let mut db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "UPDATE library_metadata_inputs SET fields_json=?1 WHERE library_id=?2 AND locale='zh-CN'",
            rusqlite::params![nfo("Common"), library.to_string()],
        )
        .unwrap();
        tx.execute(
            "UPDATE library_metadata_inputs SET fields_json=?1 WHERE library_id=?2 AND locale='zh-CN' AND rowid%100=0",
            rusqlite::params![nfo("Rare"), library.to_string()],
        )
        .unwrap();
        for (locale, genre_name) in [("en-US", "NfoEnglish"), ("ja", "NfoJapanese")] {
            tx.execute(
                "INSERT INTO library_metadata_inputs(library_id,media_id,entity_scope,season,episode,locale,input_key,root_id,path_key,parse_state,source_version,fields_json,present_fields_json,revision)
                 SELECT library_id,media_id,entity_scope,season,episode,?1,input_key||?2,root_id,path_key||?2,parse_state,source_version,?3,present_fields_json,revision
                 FROM library_metadata_inputs WHERE library_id=?4 AND locale='zh-CN'",
                rusqlite::params![locale,format!(".{locale}"),nfo(genre_name),library.to_string()],
            )
            .unwrap();
        }
        for (locale, genre_name) in [
            ("zh-CN", "AdoptedChinese"),
            ("en-US", "AdoptedEnglish"),
            ("ja", "AdoptedJapanese"),
        ] {
            let (genres_json, details_json) = adopted(genre_name);
            assert!(details_json.len() > 8192);
            tx.execute(
                "INSERT INTO media_metadata(media_id,locale,title,year,genres_json,details_json,revision)
                 SELECT media_id,?1,title,2024,?2,?3,1 FROM media WHERE kind='movie'",
                rusqlite::params![locale, genres_json, details_json],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let nfo_count: i64 = db
            .query_row(
                "SELECT count(*) FROM library_metadata_inputs WHERE library_id=?1",
                [library.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let adopted_count: i64 = db
            .query_row("SELECT count(*) FROM media_metadata", [], |r| r.get(0))
            .unwrap();
        let rare_count: i64 = db
            .query_row(
                "SELECT count(*) FROM library_metadata_inputs WHERE library_id=?1 AND locale='zh-CN' AND fields_json LIKE '%Rare%'",
                [library.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            (nfo_count, adopted_count, rare_count),
            ((size * 3) as i64, (size * 3) as i64, (size / 100) as i64)
        );
        println!(
            "metadata_raw size={size} adopted_8k_rows={adopted_count} nfo_locale_rows={nfo_count} zh_rare_rows={rare_count}"
        );
    }

    fn browse_request(library: LibraryId, genres: Vec<String>) -> LibraryQuery {
        LibraryQuery {
            library_id: library,
            user_id: None,
            filter: BrowseFilter {
                genres,
                ..Default::default()
            },
            order: BrowseOrder::Title,
            descending: false,
            page: BrowsePage::Offset {
                start: 0,
                limit: 100,
            },
            include_total: true,
        }
    }

    fn measure_cursor(store: &Store, library: LibraryId, size: usize) {
        let mut request = browse_request(library, vec![]);
        request.page = BrowsePage::Cursor {
            after: None,
            limit: 100,
        };
        request.include_total = false;
        let pages = size / 200;
        for _ in 0..pages {
            let page = store.library_item_page(&request).unwrap();
            request.page = BrowsePage::Cursor {
                after: page.next_cursor,
                limit: 100,
            };
        }
        request.include_total = true;
        measure("web_cursor_deep", size as u64, || {
            let (page, work) = store.library_item_page_with_stats(&request).unwrap();
            assert_eq!(page.items.len(), size.saturating_sub(pages * 100).min(100));
            (page.total.unwrap(), work)
        });
    }

    pub(super) fn run(size: usize) {
        assert_eq!(size % 100, 0, "1% fixture needs a multiple of 100");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let library = fixed_library(&store, MediaKind::Movie, "axis-metadata");
        support::seed_into(
            &store,
            MediaKind::Movie,
            0,
            size,
            library,
            "/query-work/movie",
        );
        let started = Instant::now();
        add_conflicting_metadata(&store, library, size);
        repair(&store, library, "metadata");
        println!(
            "metadata_repair_ms={:.3}",
            started.elapsed().as_secs_f64() * 1_000.
        );
        db_sizes(&store, "metadata_8k_three_locale");
        let rare = browse_request(library, vec!["Rare".into()]);
        measure("genre_one_percent_work", (size / 100) as u64, || {
            let (page, work) = store.library_item_page_with_stats(&rare).unwrap();
            (page.total.unwrap(), work)
        });
        let facets = FacetRequest {
            library_id: library,
            user_id: None,
            filter: rare.filter.clone(),
            tier: FacetTier::All,
        };
        measure("genre_one_percent_facets", (size / 100) as u64, || {
            let (page, work) = store.library_facets_with_stats(&facets).unwrap();
            (page.total, work)
        });
        let mut protocol = support::protocol();
        protocol.parent = ProtocolParent::Library(library);
        protocol.limit = 100;
        protocol.sort.clear();
        measure("protocol_empty_sort_default", size as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(&protocol).unwrap();
            (page.total, work)
        });
        protocol.sort = vec![
            ProtocolSort {
                key: ProtocolSortKey::DateCreated,
                descending: true,
            },
            ProtocolSort {
                key: ProtocolSortKey::Name,
                descending: true,
            },
        ];
        measure("protocol_api_default_explicit", size as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(&protocol).unwrap();
            (page.total, work)
        });
        measure_cursor(&store, library, size);
    }
}
mod ordering {
    use super::*;
    use domain::TypedItemId;

    fn sorted_ids(store: &Store, query: &domain::ProtocolItemQuery) -> Vec<domain::MediaId> {
        store
            .protocol_item_page(query)
            .unwrap()
            .items
            .into_iter()
            .map(|row| match row.item {
                TypedItemId::Work(id) => id,
                _ => panic!("Work expected"),
            })
            .collect()
    }

    pub(super) fn run() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let library = fixed_library(&store, MediaKind::Movie, "axis-unicode-sort");
        support::seed_into(
            &store,
            MediaKind::Movie,
            0,
            100,
            library,
            "/query-work/movie",
        );
        let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        for (index, title) in ["A", "a", "Ä", "ä"].into_iter().enumerate() {
            let id = media_id(MediaKind::Movie, index).to_string();
            db.execute(
                "UPDATE media SET title=?2 WHERE media_id=?1",
                rusqlite::params![id, title],
            )
            .unwrap();
            db.execute(
                "UPDATE library_files SET created_ns=100 WHERE media_id=?1",
                [id],
            )
            .unwrap();
        }
        drop(db);
        repair(&store, library, "unicode-ties");
        let ids = (0..4)
            .map(|index| media_id(MediaKind::Movie, index))
            .collect::<Vec<_>>();
        let mut query = support::protocol();
        query.parent = ProtocolParent::Library(library);
        query.limit = 100;
        query.sort = vec![
            ProtocolSort {
                key: ProtocolSortKey::DateCreated,
                descending: true,
            },
            ProtocolSort {
                key: ProtocolSortKey::Name,
                descending: true,
            },
        ];
        assert_eq!(
            &sorted_ids(&store, &query)[..4],
            &[ids[2], ids[3], ids[0], ids[1]]
        );
        measure("unicode_multisort_desc_ties", 100, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            let first: Vec<_> = page
                .items
                .iter()
                .take(4)
                .map(|row| row.item.media_id())
                .collect();
            assert_eq!(first, [ids[2], ids[3], ids[0], ids[1]]);
            (page.total, work)
        });
        query.sort[1].descending = false;
        assert_eq!(
            &sorted_ids(&store, &query)[..4],
            &[ids[0], ids[1], ids[2], ids[3]]
        );
        measure("unicode_multisort_asc_ties", 100, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            (page.total, work)
        });
        query.sort.remove(0);
        measure("unicode_name_asc", 100, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            assert_eq!(page.items[0].item.media_id(), ids[0]);
            assert_eq!(page.items[1].item.media_id(), ids[1]);
            (page.total, work)
        });
        query.sort[0].descending = true;
        measure("unicode_name_desc", 100, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            assert_eq!(page.items[0].item.media_id(), ids[2]);
            assert_eq!(page.items[1].item.media_id(), ids[3]);
            (page.total, work)
        });
    }
}
mod overlap_user {
    use super::*;
    use store::playback::PlaybackMutation;

    fn add_overlap_library(store: &Store, size: usize, ordinal: usize) {
        let root = format!("/query-work/overlap/{ordinal}");
        let library = store
            .create_library(MediaKind::Movie, "Overlap", &[&root], "everyone", true, &[])
            .unwrap();
        let root_id = store
            .list_library_roots()
            .unwrap()
            .into_iter()
            .find(|row| row.library_id == library.id)
            .unwrap()
            .id;
        let mut db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
        let tx = db.transaction().unwrap();
        for index in 0..size {
            let file = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                format!("overlap-{ordinal}-{index}").as_bytes(),
            )
            .to_string();
            let media = media_id(MediaKind::Movie, index).to_string();
            let path = format!("{root}/{index}.mkv");
            tx.execute("INSERT INTO library_files(file_id,library_id,root_id,media_id,kind,path_key,display_path,presence_state,publication_state,file_revision,source_version,quality_source,confidence)
                VALUES(?1,?2,?3,?4,'movie',?5,?5,'present','published',1,'v1','probe','high')",
                rusqlite::params![file, library.id, root_id, media, path]).unwrap();
            tx.execute("INSERT INTO library_file_units(file_id,library_id,media_id,season,episode) VALUES(?1,?2,?3,-1,-1)",
                rusqlite::params![file, library.id, media]).unwrap();
        }
        tx.commit().unwrap();
        repair(
            store,
            library.id.parse().unwrap(),
            &format!("overlap-{ordinal}"),
        );
    }

    fn measure_overlap(store: &Store, size: usize, libraries: usize) {
        let mut query = support::protocol();
        query.parent = ProtocolParent::Root;
        query.limit = 100;
        query.sort = vec![
            ProtocolSort {
                key: ProtocolSortKey::DateCreated,
                descending: true,
            },
            ProtocolSort {
                key: ProtocolSortKey::Name,
                descending: true,
            },
        ];
        measure(&format!("overlap_{libraries}_root"), size as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            assert_eq!(page.items.len(), size.min(100));
            let ids = page
                .items
                .iter()
                .map(|row| &row.item)
                .collect::<std::collections::HashSet<_>>();
            assert_eq!(ids.len(), page.items.len());
            (page.total, work)
        });
        db_sizes(store, &format!("overlap_{libraries}"));
    }

    pub(super) fn overlap(size: usize) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let first = fixed_library(&store, MediaKind::Movie, "axis-overlap-first");
        support::seed_into(
            &store,
            MediaKind::Movie,
            0,
            size,
            first,
            "/query-work/movie",
        );
        add_overlap_library(&store, size, 2);
        measure_overlap(&store, size, 2);
        for ordinal in 3..=5 {
            add_overlap_library(&store, size, ordinal);
        }
        measure_overlap(&store, size, 5);
    }

    fn measure_user(store: &Store, library: LibraryId, _size: usize, marked: usize, label: &str) {
        let mut query = support::protocol();
        query.parent = ProtocolParent::Library(library);
        query.limit = 100;
        query.is_favorite = Some(true);
        query.is_played = Some(true);
        measure(label, marked as u64, || {
            let (page, work) = store.protocol_item_page_with_stats(&query).unwrap();
            assert_eq!(page.items.len(), marked.min(100));
            (page.total, work)
        });
        let facets = FacetRequest {
            library_id: library,
            user_id: Some(query.user_id),
            filter: BrowseFilter {
                watch: Some("played".into()),
                genres: vec!["Drama".into()],
                ..Default::default()
            },
            tier: FacetTier::All,
        };
        let expected = marked.div_ceil(2) as u64;
        measure(&format!("{label}_watch_genre"), expected, || {
            let (page, work) = store.library_facets_with_stats(&facets).unwrap();
            (page.total, work)
        });
    }

    pub(super) fn users(size: usize) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let library = fixed_library(&store, MediaKind::Movie, "axis-users");
        support::seed_into(
            &store,
            MediaKind::Movie,
            0,
            size,
            library,
            "/query-work/movie",
        );
        measure_user(&store, library, size, 0, "user_empty");
        let user = support::protocol().user_id;
        store
            .insert_user(&domain::User {
                id: user,
                login: format!("perf-{user}"),
                enabled: true,
                role: domain::UserRole::Member,
            })
            .unwrap();
        for (end, label) in [
            (size / 100, "user_sparse_1pct"),
            (size, "user_dense_100pct"),
        ] {
            for index in if end == size { size / 100 } else { 0 }..end {
                store
                    .mutate_playback(
                        media_id(MediaKind::Movie, index),
                        &PlaybackMutation::marks(user, -1, -1, Some(true), Some(true)),
                        8_000,
                    )
                    .unwrap();
            }
            measure_user(&store, library, size, end, label);
            db_sizes(&store, label);
        }
    }
}
#[path = "query_work/support.rs"]
mod support;

fn fixed_library(store: &Store, kind: MediaKind, label: &str) -> LibraryId {
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, label.as_bytes()).to_string();
    let root_id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("{label}-root").as_bytes(),
    )
    .to_string();
    let path = format!("/query-work/{}", kind.as_str());
    let db = rusqlite::Connection::open(store.data_dir().join("library.db")).unwrap();
    db.execute("INSERT INTO libraries(library_id,kind,name,is_default,access_mode,admin_visible) VALUES(?1,?2,'Axis',0,'everyone',1)",rusqlite::params![id,kind.as_str()]).unwrap();
    db.execute(
        "INSERT INTO library_roots(root_id,library_id,path_key,display_path) VALUES(?1,?2,?3,?3)",
        rusqlite::params![root_id, id, path],
    )
    .unwrap();
    id.parse().unwrap()
}

fn media_id(kind: MediaKind, index: usize) -> domain::MediaId {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("query-media-{}-{index}", kind.as_str()).as_bytes(),
    )
    .to_string()
    .parse()
    .unwrap()
}

fn repair(store: &Store, library: LibraryId, label: &str) {
    let op = format!("axis-{label}-{}", uuid::Uuid::new_v4());
    store
        .begin_library_integrity(library, true, &op, 5_000)
        .unwrap();
    loop {
        let state = store.advance_library_operation(&op, 5_001, 100).unwrap();
        if state.state != "applying" {
            assert_eq!(state.state, "succeeded", "{label}");
            break;
        }
    }
}

fn measure(label: &str, expected: u64, mut query: impl FnMut() -> (u64, QueryWorkStats)) {
    let started = Instant::now();
    let (first_total, _) = query();
    let first_ms = started.elapsed().as_secs_f64() * 1_000.;
    assert_eq!(first_total, expected, "{label} first");
    for _ in 0..5 {
        assert_eq!(query().0, expected, "{label} warmup");
    }
    let mut values = Vec::with_capacity(50);
    let mut work = None;
    for _ in 0..50 {
        let started = Instant::now();
        let (total, stats) = query();
        values.push(started.elapsed().as_secs_f64() * 1_000.);
        assert_eq!(total, expected, "{label}");
        if let Some(previous) = &work {
            let previous: &QueryWorkStats = previous;
            assert_eq!(stats.vm_steps, previous.vm_steps, "{label} VM drift");
            assert_eq!(
                stats.statements, previous.statements,
                "{label} statement drift"
            );
        }
        work = Some(stats);
    }
    values.sort_by(f64::total_cmp);
    println!(
        "{label}\ttotal={expected}\tfirst_ms={first_ms:.3}\tp50_ms={:.3}\tp95_ms={:.3}\tmax_ms={:.3}\t{:?}",
        values[24],
        values[47],
        values[49],
        work.unwrap()
    );
}

fn db_sizes(store: &Store, label: &str) {
    let path = store.data_dir().join("library.db");
    println!(
        "{label} db_bytes={} wal_bytes={:?}",
        std::fs::metadata(&path).unwrap().len(),
        std::fs::metadata(format!("{}-wal", path.display()))
            .map(|m| m.len())
            .ok()
    );
}

#[test]
#[ignore = "manual sequential release matrix"]
fn orthogonal_matrix() {
    let high_end_size = std::env::var("AXIS_SIZE")
        .unwrap_or_else(|_| "100000".into())
        .parse()
        .unwrap();
    metadata::run(high_end_size);
    actors::run(1_000);
    overlap_user::overlap(1_000);
    overlap_user::users(1_000);
    hierarchy::run(1_000);
    ordering::run();
}
