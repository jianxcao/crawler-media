use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use domain::{
    Coverage, FetchMode, Filter, FilterId, Media, MediaId, MediaKind, QualityFact, Subscribe,
    SubscribeFacts, SubscribeId, UserId,
};
use store::Store;
use store::test_support::{FixtureFile, publish_fixture_file};

struct TvSubFx {
    _tmp: tempfile::TempDir,
    store: Arc<Store>,
    root: PathBuf,
    media_id: MediaId,
    sub_id: SubscribeId,
    f1: domain::LibraryFile,
    e01_old: PathBuf,
    e02_old: PathBuf,
}

fn seed_tv_subscribe() -> TvSubFx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data")).unwrap());
    store
        .create_library(
            MediaKind::Tv,
            "TV",
            &[root.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let media_id = MediaId::new();
    store
        .insert_media(&Media {
            id: media_id,
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2024),
            original_title: None,
            aliases: Vec::new(),
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let e01_old = root.join("S01E01.mkv");
    let e02_old = root.join("S01E02.mkv");
    std::fs::write(&e01_old, b"e01").unwrap();
    std::fs::write(&e02_old, b"e02").unwrap();
    let f1 = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id,
            path: e01_old.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let sub_id = SubscribeId::new();
    let filter_id = FilterId::new();
    store
        .insert_filter(&Filter {
            id: filter_id,
            name: "f".into(),
            atoms: Vec::new(),
            keep_old_versions: false,
        })
        .unwrap();
    store
        .insert_subscribe(&Subscribe {
            id: sub_id,
            user_id: UserId::new(),
            media_id,
            coverage: Coverage::Tv {
                season: 1,
                episode_from: 1,
                episode_to: Some(2),
            },
            fetch_mode: FetchMode::Search,
            filter_id,
            wash_cut: true,
            wash_cut_filter_id: None,
            full_season_pack: false,
            downloader_id: None,
            library_id: None,
            tracking_state: "active".into(),
            follow_future: false,
            search_interval_secs: 1800,
            keep_old_versions: false,
        })
        .unwrap();
    let mut initial = SubscribeFacts::default();
    initial.upsert(
        Some(1),
        Some(1),
        QualityFact {
            score: 80,
            path: Some(e01_old.to_string_lossy().into_owned()),
        },
    );
    initial.upsert(
        Some(1),
        Some(2),
        QualityFact {
            score: 80,
            path: Some(e02_old.to_string_lossy().into_owned()),
        },
    );
    store.save_subscribe_facts(sub_id, &initial).unwrap();
    TvSubFx {
        _tmp: tmp,
        store,
        root,
        media_id,
        sub_id,
        f1,
        e01_old,
        e02_old,
    }
}

#[test]
fn rename_fact_path_update_preserves_concurrent_transfer_upgrade_and_third_path() {
    let fx = seed_tv_subscribe();
    let e01_renamed = fx.root.join("S01E01.renamed.mkv");
    let req = fx
        .store
        .begin_file_rename(fx.f1.file_id, &fx.f1.version, &fx.e01_old, &e01_renamed, 1)
        .unwrap();
    let receipt = store::library_write::execute_rename_disk(&req).unwrap();
    fx.store.record_rename_disk(&receipt, 2).unwrap();

    struct SignalOnDrop(Option<mpsc::SyncSender<()>>);
    impl Drop for SignalOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.try_send(());
            }
        }
    }

    let e02_upgraded = fx.root.join("S01E02.4K.mkv");
    let (held_tx, held_rx) = mpsc::sync_channel::<()>(1);
    std::thread::scope(|scope| {
        let store_r = Arc::clone(&fx.store);
        let rename_id = req.rename_id.clone();
        let held_guard = SignalOnDrop(Some(held_tx.clone()));
        let rename_handle = scope.spawn(move || {
            held_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("subscribe writer lock notification timed out");
            store_r.complete_file_rename(&rename_id, 3).unwrap();
        });
        fx.store
            .with_writer(store::Db::Subscribe, |conn| {
                let _ = held_tx.try_send(());
                // Allow a non-atomic read+write path to load the stale E02 snapshot first.
                std::thread::sleep(std::time::Duration::from_millis(30));
                conn.execute(
                    "UPDATE subscribe_facts SET score = 120, path = ?2
                     WHERE subscribe_id = ?1 AND season = 1 AND episode = 2",
                    rusqlite::params![fx.sub_id.to_string(), e02_upgraded.to_string_lossy()],
                )?;
                Ok(())
            })
            .unwrap();
        drop(held_guard);
        rename_handle.join().unwrap();
    });

    let after = fx.store.load_subscribe_facts(fx.sub_id).unwrap();
    assert_eq!(
        after.get(Some(1), Some(1)),
        Some(&QualityFact {
            score: 80,
            path: Some(e01_renamed.to_string_lossy().into_owned()),
        })
    );
    assert_eq!(
        after.get(Some(1), Some(2)),
        Some(&QualityFact {
            score: 120,
            path: Some(e02_upgraded.to_string_lossy().into_owned()),
        }),
        "concurrent E02 upgrade must not be overwritten by E01 rename"
    );

    // Same episode already upgraded to a third path: replaying the rename leaves it intact.
    let e01_third = fx.root.join("S01E01.4K.mkv");
    let mut third = after.clone();
    third.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 150,
            path: Some(e01_third.to_string_lossy().into_owned()),
        },
    );
    fx.store.save_subscribe_facts(fx.sub_id, &third).unwrap();
    fx.store
        .rewrite_fact_paths(
            fx.media_id,
            &fx.e01_old.to_string_lossy(),
            &e01_renamed.to_string_lossy(),
        )
        .unwrap();
    let final_facts = fx.store.load_subscribe_facts(fx.sub_id).unwrap();
    assert_eq!(
        final_facts.get(Some(1), Some(1)),
        Some(&QualityFact {
            score: 150,
            path: Some(e01_third.to_string_lossy().into_owned()),
        })
    );
    assert_eq!(
        final_facts.get(Some(1), Some(2)),
        Some(&QualityFact {
            score: 120,
            path: Some(e02_upgraded.to_string_lossy().into_owned()),
        })
    );
    let _ = fx.e02_old;
}

#[test]
fn transfer_diff_commit_after_rename_preserves_renamed_episode_path() {
    let fx = seed_tv_subscribe();
    let baseline = fx.store.load_subscribe_facts(fx.sub_id).unwrap();

    // Rename E01 commits before Transfer persists its E02 upgrade.
    let e01_renamed = fx.root.join("S01E01.renamed.mkv");
    let req = fx
        .store
        .begin_file_rename(fx.f1.file_id, &fx.f1.version, &fx.e01_old, &e01_renamed, 1)
        .unwrap();
    let _pub = fx.store.apply_file_rename(&req, 2).unwrap();

    // Transfer's outcome was built from `baseline` (holding E01's old path) and upgraded E02.
    let e02_upgraded = fx.root.join("S01E02.4K.mkv");
    let mut outcome = baseline.clone();
    outcome.replace(
        Some(1),
        Some(2),
        QualityFact {
            score: 120,
            path: Some(e02_upgraded.to_string_lossy().into_owned()),
        },
    );
    fx.store
        .save_subscribe_facts_diff(fx.sub_id, &baseline, &outcome)
        .unwrap();

    let after = fx.store.load_subscribe_facts(fx.sub_id).unwrap();
    assert_eq!(
        after.get(Some(1), Some(1)),
        Some(&QualityFact {
            score: 80,
            path: Some(e01_renamed.to_string_lossy().into_owned()),
        }),
        "Transfer diff save must not overwrite E01's concurrent rename back to old path"
    );
    assert_eq!(
        after.get(Some(1), Some(2)),
        Some(&QualityFact {
            score: 120,
            path: Some(e02_upgraded.to_string_lossy().into_owned()),
        })
    );
    let _ = fx.e02_old;
}

#[test]
fn rewrite_fact_paths_matches_equivalent_path_keys_without_case_folding() {
    let fx = seed_tv_subscribe();
    let lib_a = fx.store.default_library(MediaKind::Tv).unwrap().unwrap();
    let root_b = fx._tmp.path().join("tv-b");
    std::fs::create_dir_all(&root_b).unwrap();
    let lib_b = fx
        .store
        .create_library(
            MediaKind::Tv,
            "TV-B",
            &[root_b.to_str().unwrap()],
            "everyone",
            true,
            &[],
        )
        .unwrap();
    let lib_b_id: domain::LibraryId = lib_b.id.parse().unwrap();

    // Seed NFC/NFD equivalent paths and a distinct case spelling under root A.
    let nfc = fx.root.join("Caf\u{00e9}.S01E01.mkv");
    let nfd = format!("{}/./Cafe\u{0301}.S01E01.mkv", fx.root.display());
    let upper = fx.root.join("CAF\u{00c9}.S01E01.mkv");
    let moved = root_b.join("Caf\u{00e9}.S01E01.moved.mkv");

    let bound_b = SubscribeId::new();
    let implicit = SubscribeId::new();
    let other_case = SubscribeId::new();
    let filter_id = fx
        .store
        .get_subscribe(fx.sub_id)
        .unwrap()
        .unwrap()
        .filter_id;
    for (id, library_id, fact_path) in [
        (bound_b, Some(lib_b_id), nfd.clone()),
        (implicit, None, nfd.clone()),
        (
            other_case,
            Some(lib_b_id),
            upper.to_string_lossy().into_owned(),
        ),
    ] {
        fx.store
            .insert_subscribe(&Subscribe {
                id,
                user_id: UserId::new(),
                media_id: fx.media_id,
                coverage: Coverage::Tv {
                    season: 1,
                    episode_from: 1,
                    episode_to: Some(1),
                },
                fetch_mode: FetchMode::Search,
                filter_id,
                wash_cut: false,
                wash_cut_filter_id: None,
                full_season_pack: false,
                downloader_id: None,
                library_id,
                tracking_state: "completed".into(),
                follow_future: false,
                search_interval_secs: 1800,
                keep_old_versions: false,
            })
            .unwrap();
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            Some(1),
            Some(1),
            QualityFact {
                score: 90,
                path: Some(fact_path),
            },
        );
        fx.store.save_subscribe_facts(id, &facts).unwrap();
    }

    let fact_path = |id| {
        fx.store
            .load_subscribe_facts(id)
            .unwrap()
            .get(Some(1), Some(1))
            .unwrap()
            .path
            .clone()
    };
    let nfc_str = nfc.to_string_lossy();
    let moved_str = moved.to_string_lossy();
    let upper_str = upper.to_string_lossy();

    // Cross-library rewrite updates only the subscription explicitly bound to library B,
    // matching by NFC/lexical path key and never folding case.
    fx.store
        .rewrite_fact_paths_for_library(fx.media_id, lib_b_id, &nfc_str, &moved_str)
        .unwrap();
    assert_eq!(fact_path(bound_b).as_deref(), Some(moved_str.as_ref()));
    assert_eq!(fact_path(implicit).as_deref(), Some(nfd.as_str()));
    assert_eq!(fact_path(other_case).as_deref(), Some(upper_str.as_ref()));

    // Same-library rewrite matches equivalent NFD + `/./` spelling and leaves case-different path untouched.
    let renamed = fx.root.join("Caf\u{00e9}.S01E01.renamed.mkv");
    let renamed_str = renamed.to_string_lossy();
    fx.store
        .rewrite_fact_paths(fx.media_id, &nfc_str, &renamed_str)
        .unwrap();
    assert_eq!(fact_path(implicit).as_deref(), Some(renamed_str.as_ref()));
    assert_eq!(fact_path(other_case).as_deref(), Some(upper_str.as_ref()));
    // Already moved to lib_b path: replay must not overwrite it.
    assert_eq!(fact_path(bound_b).as_deref(), Some(moved_str.as_ref()));
    let _ = lib_a;
}
