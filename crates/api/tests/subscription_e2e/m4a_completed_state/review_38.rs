use super::*;

#[path = "review_9cc.rs"]
mod review_9cc;

pub(super) async fn remove_ledger(
    h: &crate::m4a_completed_state::Harness,
    path: &std::path::Path,
    files: bool,
) {
    let row = h
        .state
        .store()
        .file_coverage_by_path(&path.display().to_string())
        .unwrap()
        .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/ledger/{}?delete_file={files}", row.file.file_id),
            Some(TOKEN),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(path.exists(), !files);
}

#[tokio::test]
async fn review_38_offline_root() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    let file = h.state.store().list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, now + 60).await;
    assert_eq!(state_of(&h, id), "completed");
    let store = h.state.store();
    let root = store
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap()
        .root_paths[0]
        .clone();
    let offline = root.with_extension("offline");
    assert!(file.path.starts_with(&root));
    std::fs::rename(&root, &offline).unwrap();
    tick_followups_at(&h, now + 86400).await;
    std::fs::rename(&offline, &root).unwrap();
    assert!(file.path.exists());
    let count = store.load_subscribe_fact_rows(id).unwrap().len();
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id), count),
        ("completed".into(), Some(false), 1)
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_some()
    );
    tick_followups_at(&h, now + 86460).await;
    assert_eq!(state_of(&h, id), "completed");
}

#[tokio::test]
async fn review_38_two_roots() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    let store = h.state.store();
    let original = store
        .default_library(domain::MediaKind::Tv)
        .unwrap()
        .unwrap();
    let root1 = original.root_paths[0].clone();
    let root2_parent = tempfile::tempdir().unwrap();
    let root2 = root2_parent.path().join("tv2");
    std::fs::create_dir_all(&root2).unwrap();
    let root1_str = root1.to_str().unwrap();
    let root2_str = root2.to_str().unwrap();
    store
        .update_library(&original.id, None, Some(&[root1_str, root2_str]), None)
        .unwrap();
    store.drain_root_reassignments().unwrap();

    let orig_file = store.list_file_coverage().unwrap().remove(0).file;
    let file2 = root2.join("S01E01-root2.mkv");
    std::fs::copy(&orig_file.path, &file2).unwrap();
    publish_fixture_file(
        &store,
        &FixtureFile {
            media_id: orig_file.media_id,
            path: file2.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let score = store
        .load_subscribe_fact_rows(id)
        .unwrap()
        .first()
        .unwrap()
        .score;
    let mut facts = domain::SubscribeFacts::default();
    facts.upsert(
        Some(1),
        Some(1),
        domain::QualityFact {
            score,
            path: Some(file2.display().to_string()),
        },
    );
    store.save_subscribe_facts(id, &facts).unwrap();
    remove_ledger(&h, &orig_file.path, true).await;
    remove_ledger(&h, &file2, false).await;
    tick_followups_at(&h, now + 60).await;
    assert_eq!(state_of(&h, id), "completed");

    let offline2 = root2.with_extension("offline");
    std::fs::rename(&root2, &offline2).unwrap();
    assert!(root1.exists(), "first root must stay online");
    tick_followups_at(&h, now + 86400).await;
    std::fs::rename(&offline2, &root2).unwrap();
    assert!(file2.exists());
    assert_eq!(store.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(
        store
            .pending_subscribe_coverage_recheck(id)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn review_38_due_registration() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    tick_followups_at(&h, now + 86400).await;
    assert_eq!(state_of(&h, id), "active");
    let old = s.load_subscribe_fact_rows(id).unwrap().len();
    remove_ledger(&h, &file.path, false).await;
    h.scheduled_search(id).await.unwrap();
    assert_eq!(
        (old, state_of(&h, id), search_def_enabled(&h, id)),
        (0, "active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_38_registration_first() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    // Before periodic coverage_due_ms, tick consumes path registration first.
    tick_followups_at(&h, now + 60).await;
    assert!(s.load_subscribe_fact_rows(id).unwrap().is_empty());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

async fn setup_cleaned_pending_recheck() -> (
    crate::m4a_completed_state::Harness,
    domain::SubscribeId,
    domain::MediaId,
) {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    assert!(file.path.exists());
    remove_ledger(&h, &file.path, false).await;
    assert!(s.file_coverage_by_id(file.file_id).unwrap().is_none());
    assert!(file.path.exists());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    std::fs::remove_file(&file.path).unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/season-cleanup"),
            Some(TOKEN),
            json!({"seasons":[1],"delete_library_files":true,"delete_torrents":false}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());
    (h, id, file.media_id)
}

#[tokio::test]
async fn review_38_merge_pending() {
    let (h, id, loser) = setup_cleaned_pending_recheck().await;
    let s = h.state.store();
    let survivor = new_tv_media(&s, &s.get_media(loser).unwrap().unwrap(), "B");
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c2".into(),
                survivor,
                loser,
                survivor_revision: s.media_revision(survivor).unwrap().unwrap(),
                loser_revision: s.media_revision(loser).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
    let now = api::job_loop::unix_now();
    h.set_search_rows(&[]);
    for gap in [86400, 172800] {
        tick_followups_at(&h, now + gap).await;
    }
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_38_merge_deferred() {
    let (h, id, loser) = setup_cleaned_pending_recheck().await;
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    let old = s.pending_subscribe_coverage_recheck(id).unwrap().unwrap();
    let deferred_at_ms = (now + 120) * 1000;
    assert!(
        s.defer_subscribe_coverage_recheck(&old, deferred_at_ms, || true)
            .unwrap()
    );

    let survivor = new_tv_media(&s, &s.get_media(loser).unwrap().unwrap(), "B");
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c3".into(),
                survivor,
                loser,
                survivor_revision: s.media_revision(survivor).unwrap().unwrap(),
                loser_revision: s.media_revision(loser).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
    // Re-driving recovery is idempotent.
    assert_eq!(s.advance_media_merge(&op, 1300).unwrap().state, "succeeded");

    let new = s.pending_subscribe_coverage_recheck(id).unwrap().unwrap();
    assert_ne!(old.recheck_id, new.recheck_id);
    assert_eq!(new.media_id, survivor);
    // Old recheck_id cannot acknowledge or defer the remapped entry.
    assert!(
        !s.acknowledge_subscribe_coverage_recheck(&old, || Ok(()))
            .unwrap()
    );
    assert!(
        !s.defer_subscribe_coverage_recheck(&old, deferred_at_ms + 999_000, || true)
            .unwrap()
    );
    assert_eq!(
        s.pending_subscribe_coverage_recheck(id)
            .unwrap()
            .unwrap()
            .recheck_id,
        new.recheck_id
    );

    // Before backoff expires, recheck does not run.
    h.set_search_rows(&[]);
    tick_followups_at(&h, now + 60).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
    assert!(s.pending_subscribe_coverage_recheck(id).unwrap().is_some());

    // After backoff expires, recheck restores search once.
    tick_followups_at(&h, now + 121).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
    let identity = jobs::JobIdentity::subscribe_search(id);
    let enabled_defs = h
        .state
        .jobs
        .acquire()
        .unwrap()
        .list_defs()
        .unwrap()
        .into_iter()
        .filter(|d| d.scope == identity.scope && d.kind == identity.kind && d.enabled)
        .count();
    assert_eq!(enabled_defs, 1, "expected exactly one enabled search job");
}

#[tokio::test]
async fn review_38_merge_before_tick() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    let b = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    for (path, media_id) in [(&copy, file.media_id), (&file.path, b)] {
        publish_fixture_file(
            &s,
            &FixtureFile {
                media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c1".into(),
                survivor: file.media_id,
                loser: b,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(b).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
    assert_eq!(state_of(&h, id), "completed");
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert!(
        s.load_subscribe_fact_rows(id)
            .unwrap()
            .iter()
            .any(|fact| fact.season == 1
                && fact.episode == 1
                && fact.path == file.path.display().to_string()),
        "A must retain saved fact P after reassign B -> A"
    );
    assert!(
        s.list_file_coverage()
            .unwrap()
            .iter()
            .all(|r| r.file.media_id != b),
        "B must have no coverage"
    );
    remove_ledger(&h, &copy, true).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 120).await;
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_38_merge_late_publication() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let copy = file.path.parent().unwrap().join("S01E01-alt.mkv");
    std::fs::copy(&file.path, &copy).unwrap();
    let b = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    for (path, media_id) in [(&copy, file.media_id), (&file.path, b)] {
        publish_fixture_file(
            &s,
            &FixtureFile {
                media_id,
                path: path.display().to_string(),
                season: Some(1),
                episode: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let path_key = s.recorded_path_key(&file.path.display().to_string());
    let before_merge = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == path_key)
        .unwrap();
    assert_eq!(
        before_merge.published_coverage.as_ref().unwrap().media_id,
        b
    );

    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c4".into(),
                survivor: file.media_id,
                loser: b,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(b).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");

    // Pre-merge generation must not acknowledge or overwrite post-merge snapshot.
    assert!(
        !s.acknowledge_path_registration_review(&path_key, before_merge.generation)
            .unwrap()
    );
    let after_merge = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == path_key)
        .unwrap();
    assert!(after_merge.generation > before_merge.generation);
    assert_eq!(
        after_merge.published_coverage.as_ref().unwrap().media_id,
        file.media_id
    );

    // Late publication as E02 before the row is consumed bumps generation again;
    // the stale post-merge generation cannot acknowledge or clobber E02.
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: file.media_id,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !s.acknowledge_path_registration_review(&path_key, after_merge.generation)
            .unwrap()
    );
    let after_e02 = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == path_key)
        .unwrap();
    assert!(after_e02.generation > after_merge.generation);
    assert_eq!(
        after_e02.published_coverage.as_ref().unwrap().units,
        vec![domain::UnitKey::new(1, 2)]
    );
    // Consuming E02 retires the contradicted E01 fact for P while Q keeps A completed.
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(state_of(&h, id), "completed");
}
