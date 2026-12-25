use super::*;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{Coverage, FetchMode, FilterId, Media, QualityFact, SubscribeFacts, UserId};

fn setup_media_and_sub() -> (
    tempfile::TempDir,
    Store,
    MediaId,
    domain::LibraryFile,
    Subscribe,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data")).unwrap();
    let root = dir.path().join("tv");
    std::fs::create_dir_all(&root).unwrap();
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
    let media = MediaId::new();
    store
        .insert_media(&Media {
            id: media,
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2025),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    let path = root.join("Caf\u{00e9}.S01E01.mkv");
    std::fs::write(&path, b"video").unwrap();
    let file = publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: media,
            path: path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let sub = Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(1),
        },
        fetch_mode: FetchMode::Both,
        filter_id: FilterId::new(),
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: "completed".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
        library_id: Some(file.library_id),
    };
    store.insert_subscribe(&sub).unwrap();
    (dir, store, media, file, sub)
}

#[test]
fn review_697_apply_coverage_review_deletes_exact_observed_alias_and_rolls_back_on_third_path() {
    let (dir, store, media, file, sub) = setup_media_and_sub();
    let root = dir.path().join("tv");
    let canonical = file.path.display().to_string();
    let alias = format!("{}/./Caf\u{00e9}.S01E01.mkv", root.display());
    let third = root.join("S01E01-third.mkv").display().to_string();

    let mut facts = SubscribeFacts::default();
    facts.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 100,
            path: Some(alias.clone()),
        },
    );
    store.save_subscribe_facts(sub.id, &facts).unwrap();

    let review = SubscribeCoverageReview {
        id: 1,
        generation: 1,
        media_id: media,
        library_id: file.library_id,
        path: canonical,
        unit: (Some(1), Some(1)),
        exclude_saved_path: true,
    };

    // Matching raw observed alias deletes that exact row.
    store
        .apply_subscribe_coverage_review(&sub, &review, Some(&alias), false)
        .unwrap();
    assert!(store.load_subscribe_fact_rows(sub.id).unwrap().is_empty());

    // Race: fact now points to a third path. Passing the stale alias must return
    // Conflict, leave the third path intact, and roll back reactivation too.
    let mut replaced = SubscribeFacts::default();
    replaced.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 200,
            path: Some(third.clone()),
        },
    );
    store.save_subscribe_facts(sub.id, &replaced).unwrap();
    let err = store
        .apply_subscribe_coverage_review(&sub, &review, Some(&alias), true)
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
    let rows = store.load_subscribe_fact_rows(sub.id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, third);
    assert_eq!(
        store.get_subscribe(sub.id).unwrap().unwrap().tracking_state,
        "completed"
    );
}

#[test]
fn review_697_reclassified_paths_match_normalized_alias_without_case_folding() {
    let (dir, store, media, file, sub) = setup_media_and_sub();
    let root = dir.path().join("tv");
    let canonical = file.path.display().to_string();
    let dot_nfd_alias = format!("{}/./Cafe\u{0301}.S01E01.mkv", root.display());
    let upper_case = root.join("CAF\u{00c9}.S01E01.mkv").display().to_string();
    std::fs::write(&upper_case, b"video").unwrap();

    // Record a pending reclassification review for canonical path and delete ledger row.
    store
        .with_library_write(|db| record_in_tx(db.library, file.file_id, true))
        .unwrap();
    store
        .delete_files(file.library_id, &[file.file_id])
        .unwrap();
    let expected_key = store.recorded_path_key(&canonical);
    assert!(
        store
            .reclassified_subscribe_paths(media, &file.library_id.to_string())
            .unwrap()
            .contains(&((Some(1), Some(1)), expected_key))
    );

    // Dot+NFD alias of the reclassified path is invalidated even though raw string differs.
    let mut alias_facts = SubscribeFacts::default();
    alias_facts.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 100,
            path: Some(dot_nfd_alias),
        },
    );
    store.save_subscribe_facts(sub.id, &alias_facts).unwrap();
    let snap = store
        .subscribe_library_snapshot(&sub, MediaKind::Tv)
        .unwrap();
    let eval = crate::resolve_subscribe_facts(&snap)
        .unwrap()
        .evaluate_presence(&|_| crate::SubscribePathPresence::Present)
        .unwrap();
    assert!(eval.facts.get(Some(1), Some(1)).is_none());
    assert!(eval.missing.contains(&(Some(1), Some(1))));

    // Different-case spelling is NOT folded and stays valid when present on disk.
    let mut upper_facts = SubscribeFacts::default();
    upper_facts.replace(
        Some(1),
        Some(1),
        QualityFact {
            score: 100,
            path: Some(upper_case),
        },
    );
    store.save_subscribe_facts(sub.id, &upper_facts).unwrap();
    let snap2 = store
        .subscribe_library_snapshot(&sub, MediaKind::Tv)
        .unwrap();
    let eval2 = crate::resolve_subscribe_facts(&snap2)
        .unwrap()
        .evaluate_presence(&|_| crate::SubscribePathPresence::Present)
        .unwrap();
    assert!(eval2.facts.get(Some(1), Some(1)).is_some());
    assert!(!eval2.missing.contains(&(Some(1), Some(1))));
}
