use super::*;
use crate::test_support::{FixtureFile, publish_fixture_file};
use domain::{
    Coverage, FetchMode, FilterId, Media, MediaId, MediaKind, QualityFact, Subscribe,
    SubscribeFacts, UserId,
};

fn setup() -> (tempfile::TempDir, Store, MediaId, String) {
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
    let path = root.join("S01E01.mkv");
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
    (dir, store, media, file.path.display().to_string())
}

fn make_sub(media_id: MediaId, tracking_state: &str, wash_cut: bool) -> Subscribe {
    Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(2),
        },
        fetch_mode: FetchMode::Both,
        filter_id: FilterId::new(),
        wash_cut,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        tracking_state: tracking_state.into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
        library_id: None,
    }
}

fn seed_fact(
    store: &Store,
    sub_id: SubscribeId,
    season: u32,
    episode: u32,
    score: i32,
    path: &str,
) {
    let mut facts = SubscribeFacts::default();
    facts.upsert(
        Some(season),
        Some(episode),
        QualityFact {
            score,
            path: Some(path.to_string()),
        },
    );
    store.save_subscribe_facts(sub_id, &facts).unwrap();
}

#[test]
fn s1_policy_revision_mismatch_skips_delete_and_recheck() {
    let (_dir, store, media, path) = setup();
    let sub = make_sub(media, "completed", false);
    store.insert_subscribe(&sub).unwrap();
    seed_fact(&store, sub.id, 1, 1, 100, &path);
    let rev = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    let observed = store.load_subscribe_fact_rows(sub.id).unwrap();

    // Bump policy revision so the pre-cleanup observation is stale.
    let mut edited = sub.clone();
    edited.search_interval_secs = 3600;
    store.update_subscribe(&edited).unwrap();
    assert_ne!(
        store.subscribe_policy_revision(sub.id).unwrap().unwrap(),
        rev
    );

    assert_eq!(
        store
            .delete_observed_subscribe_facts(sub.id, rev, &observed, 5_000)
            .unwrap(),
        0
    );
    assert_eq!(store.load_subscribe_fact_rows(sub.id).unwrap().len(), 1);
    assert!(
        store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn s1_recheck_enqueued_atomically_and_replaces_recheck_id() {
    let (_dir, store, media, path) = setup();
    let sub = make_sub(media, "completed", false);
    store.insert_subscribe(&sub).unwrap();
    let rev = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    seed_fact(&store, sub.id, 1, 1, 100, &path);
    seed_fact(&store, sub.id, 1, 2, 100, "/tmp/s01e02.mkv");
    let observed = store.load_subscribe_fact_rows(sub.id).unwrap();
    let e1 = observed
        .iter()
        .filter(|f| f.episode == 1)
        .cloned()
        .collect::<Vec<_>>();
    let e2 = observed
        .iter()
        .filter(|f| f.episode == 2)
        .cloned()
        .collect::<Vec<_>>();

    assert_eq!(
        store
            .delete_observed_subscribe_facts(sub.id, rev, &e1, 1_000)
            .unwrap(),
        1
    );
    let r1 = store
        .pending_subscribe_coverage_recheck(sub.id)
        .unwrap()
        .unwrap();
    assert!(r1.catalog.is_none());

    // Second deletion replaces recheck_id so late ack of r1 cannot clear r2.
    assert_eq!(
        store
            .delete_observed_subscribe_facts(sub.id, rev, &e2, 2_000)
            .unwrap(),
        1
    );
    let r2 = store
        .pending_subscribe_coverage_recheck(sub.id)
        .unwrap()
        .unwrap();
    assert_ne!(r1.recheck_id, r2.recheck_id);
    assert!(
        !store
            .acknowledge_subscribe_coverage_recheck(&r1, || Ok(()))
            .unwrap()
    );
    assert_eq!(
        store.pending_subscribe_coverage_recheck(sub.id).unwrap(),
        Some(r2)
    );
}

#[test]
fn s1_merge_fence_rolls_back_fact_delete_and_recheck() {
    let (_dir, store, media, path) = setup();
    let sub = make_sub(media, "completed", false);
    store.insert_subscribe(&sub).unwrap();
    let rev = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    seed_fact(&store, sub.id, 1, 1, 100, &path);
    let observed = store.load_subscribe_fact_rows(sub.id).unwrap();

    store
        .with_writer(Db::Subscribe, |conn| {
            conn.execute(
                "INSERT INTO subscribe_merge_fences(media_id, operation_id) VALUES(?1, 'op-1')",
                [media.to_string()],
            )?;
            Ok(())
        })
        .unwrap();

    assert!(
        store
            .delete_observed_subscribe_facts(sub.id, rev, &observed, 5_000)
            .is_err()
    );
    // Fact deletion rolled back together with recheck enqueue.
    assert_eq!(store.load_subscribe_fact_rows(sub.id).unwrap().len(), 1);
    assert!(
        store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn s1_no_recheck_when_nothing_deleted_or_active_or_wash_cut() {
    let (_dir, store, media, path) = setup();
    let active = make_sub(media, "active", false);
    store.insert_subscribe(&active).unwrap();
    seed_fact(&store, active.id, 1, 1, 100, &path);
    let active_rev = store.subscribe_policy_revision(active.id).unwrap().unwrap();
    let active_obs = store.load_subscribe_fact_rows(active.id).unwrap();
    assert_eq!(
        store
            .delete_observed_subscribe_facts(active.id, active_rev, &active_obs, 1_000)
            .unwrap(),
        1
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(active.id)
            .unwrap()
            .is_none()
    );

    let wash = make_sub(media, "completed", true);
    store.insert_subscribe(&wash).unwrap();
    seed_fact(&store, wash.id, 1, 1, 100, &path);
    let wash_rev = store.subscribe_policy_revision(wash.id).unwrap().unwrap();
    let wash_obs = store.load_subscribe_fact_rows(wash.id).unwrap();
    assert_eq!(
        store
            .delete_observed_subscribe_facts(wash.id, wash_rev, &wash_obs, 1_000)
            .unwrap(),
        1
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(wash.id)
            .unwrap()
            .is_none()
    );

    let completed = make_sub(media, "completed", false);
    store.insert_subscribe(&completed).unwrap();
    seed_fact(&store, completed.id, 1, 1, 200, &path);
    let comp_rev = store
        .subscribe_policy_revision(completed.id)
        .unwrap()
        .unwrap();
    // Stale score observation deletes 0 rows -> no recheck.
    let stale = vec![ObservedSubscribeFact {
        season: 1,
        episode: 1,
        score: 100,
        path,
    }];
    assert_eq!(
        store
            .delete_observed_subscribe_facts(completed.id, comp_rev, &stale, 1_000)
            .unwrap(),
        0
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(completed.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn s2_registered_facts_include_whole_movies_and_keep_episode_loader_scoped() {
    let (_dir, store, media, path) = setup();
    let mut movie = make_sub(media, "completed", false);
    movie.coverage = Coverage::Movie;
    store.insert_subscribe(&movie).unwrap();
    let mut facts = SubscribeFacts::default();
    facts.upsert(
        None,
        None,
        QualityFact {
            score: 120,
            path: Some(path.clone()),
        },
    );
    store.save_subscribe_facts(movie.id, &facts).unwrap();
    let path_key = store.recorded_path_key(&path);

    // Episode-only loader must keep excluding whole movies for season cleanup.
    assert!(store.load_subscribe_fact_rows(movie.id).unwrap().is_empty());

    let registered = store
        .load_registered_subscribe_facts(movie.id, &path_key)
        .unwrap();
    assert_eq!(
        registered,
        vec![RegisteredFact {
            unit: (None, None),
            score: 120,
            path: path.clone(),
        }]
    );

    let rev = store.subscribe_policy_revision(movie.id).unwrap().unwrap();
    // Wrong score deletes nothing and enqueues no recheck.
    let stale_score = vec![RegisteredFact {
        unit: (None, None),
        score: 99,
        path: path.clone(),
    }];
    assert_eq!(
        store
            .delete_registered_subscribe_facts(movie.id, media, rev, &stale_score, 1_000)
            .unwrap(),
        0
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(movie.id)
            .unwrap()
            .is_none()
    );

    // Partial unit is rejected before acquiring writer.
    let partial = vec![RegisteredFact {
        unit: (Some(1), None),
        score: 120,
        path: path.clone(),
    }];
    assert!(
        store
            .delete_registered_subscribe_facts(movie.id, media, rev, &partial, 1_000)
            .is_err()
    );

    // Exact match deletes the whole-movie fact and enqueues a coverage recheck.
    assert_eq!(
        store
            .delete_registered_subscribe_facts(movie.id, media, rev, &registered, 2_000)
            .unwrap(),
        1
    );
    assert!(
        store
            .load_registered_subscribe_facts(movie.id, &path_key)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(movie.id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn review_9cc_s1_and_s2_store_guards() {
    let (_dir, store, media, path) = setup();
    let other_media = MediaId::new();
    let sub = make_sub(media, "completed", false);
    store.insert_subscribe(&sub).unwrap();
    seed_fact(&store, sub.id, 1, 1, 100, &path);
    let rev = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    let path_key = store.recorded_path_key(&path);
    let facts = store
        .load_registered_subscribe_facts(sub.id, &path_key)
        .unwrap();
    assert_eq!(facts.len(), 1);

    // S2: wrong expected_media_id returns Conflict without deleting.
    let err = store
        .delete_registered_subscribe_facts(sub.id, other_media, rev, &facts, 1_000)
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
    assert_eq!(store.load_subscribe_fact_rows(sub.id).unwrap().len(), 1);

    // S2: stale policy_revision deletes nothing and enqueues no recheck.
    assert_eq!(
        store
            .delete_registered_subscribe_facts(sub.id, media, rev + 1, &facts, 1_000)
            .unwrap(),
        0
    );
    assert_eq!(store.load_subscribe_fact_rows(sub.id).unwrap().len(), 1);

    // S1: stale policy_revision rejected even when contradicted list is empty.
    let err = store
        .reactivate_missing_search(&sub, rev + 1, &[])
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
    assert_eq!(
        store.get_subscribe(sub.id).unwrap().unwrap().tracking_state,
        "completed"
    );

    // S1: upgraded score on same path rejects reactivation and keeps new fact.
    let mut upgraded = facts.clone();
    upgraded[0].score = 99;
    let err = store
        .reactivate_missing_search(&sub, rev, &upgraded)
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");
    assert_eq!(
        store.load_subscribe_fact_rows(sub.id).unwrap()[0].score,
        100
    );
    assert_eq!(
        store.get_subscribe(sub.id).unwrap().unwrap().tracking_state,
        "completed"
    );

    // S1 & S2: merge fence rejects both operations and rolls back deletion.
    store
        .with_writer(Db::Subscribe, |conn| {
            conn.execute(
                "INSERT INTO subscribe_merge_fences(media_id, operation_id) VALUES(?1, 'op-9cc')",
                [media.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .delete_registered_subscribe_facts(sub.id, media, rev, &facts, 1_000)
            .is_err()
    );
    assert!(store.reactivate_missing_search(&sub, rev, &facts).is_err());
    assert_eq!(store.load_subscribe_fact_rows(sub.id).unwrap().len(), 1);
    store
        .with_writer(Db::Subscribe, |conn| {
            conn.execute("DELETE FROM subscribe_merge_fences", [])?;
            Ok(())
        })
        .unwrap();

    // S1: duplicate contradicted entries deduplicate and reactivate once.
    let dup = vec![facts[0].clone(), facts[0].clone()];
    store.reactivate_missing_search(&sub, rev, &dup).unwrap();
    assert!(store.load_subscribe_fact_rows(sub.id).unwrap().is_empty());
    let after = store.get_subscribe(sub.id).unwrap().unwrap();
    assert_eq!(after.tracking_state, "active");
    let cleanup_id: Option<String> = store
        .with_read(Db::Subscribe, |conn| {
            Ok(conn.query_row(
                "SELECT completion_notice_cleanup_event_id FROM subscribes WHERE id = ?1",
                [sub.id.to_string()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(cleanup_id.is_some());

    // S2 (Task 1): active and paused non-wash-cut subscriptions retire exact
    // contradicted facts without enqueueing coverage rechecks; wash_cut stays untouched.
    seed_fact(&store, sub.id, 1, 1, 100, &path);
    let active_rev = store.subscribe_policy_revision(sub.id).unwrap().unwrap();
    assert_eq!(
        store
            .delete_registered_subscribe_facts(sub.id, media, active_rev, &facts, 2_000)
            .unwrap(),
        1
    );
    assert!(store.load_subscribe_fact_rows(sub.id).unwrap().is_empty());
    assert!(
        store
            .pending_subscribe_coverage_recheck(sub.id)
            .unwrap()
            .is_none()
    );

    let paused = make_sub(media, "paused", false);
    store.insert_subscribe(&paused).unwrap();
    seed_fact(&store, paused.id, 1, 1, 100, &path);
    let paused_rev = store.subscribe_policy_revision(paused.id).unwrap().unwrap();
    assert_eq!(
        store
            .delete_registered_subscribe_facts(paused.id, media, paused_rev, &facts, 2_000)
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .get_subscribe(paused.id)
            .unwrap()
            .unwrap()
            .tracking_state,
        "paused"
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(paused.id)
            .unwrap()
            .is_none()
    );

    let wash = make_sub(media, "active", true);
    store.insert_subscribe(&wash).unwrap();
    seed_fact(&store, wash.id, 1, 1, 100, &path);
    let wash_rev = store.subscribe_policy_revision(wash.id).unwrap().unwrap();
    assert_eq!(
        store
            .delete_registered_subscribe_facts(wash.id, media, wash_rev, &facts, 2_000)
            .unwrap(),
        0
    );
    assert_eq!(store.load_subscribe_fact_rows(wash.id).unwrap().len(), 1);
}
