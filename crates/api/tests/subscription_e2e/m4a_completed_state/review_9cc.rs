use super::*;

#[tokio::test]
async fn review_9cc_manual() {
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    cancel_queued_search_jobs(&h, id);
    tick_followups_at(&h, now + 60).await;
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
async fn review_9cc_merge_during_tick() {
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
    tick_followups_at(&h, api::job_loop::unix_now() + 10).await;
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
async fn review_9cc_merge_reverse() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    tick_followups_at(&h, api::job_loop::unix_now() + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let b = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    s.reassign_files(
        &store::library_write::ReassignFiles {
            files: vec![(file.file_id, file.version.clone())],
            from: file.media_id,
            to: b,
            expected_media_revision: s.media_revision(file.media_id).unwrap().unwrap(),
        },
        990,
    )
    .unwrap();
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c1".into(),
                survivor: b,
                loser: file.media_id,
                survivor_revision: s.media_revision(b).unwrap().unwrap(),
                loser_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
    assert_eq!(state_of(&h, id), "completed");
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, api::job_loop::unix_now() + 60).await;
    assert_eq!(
        (
            s.load_subscribe_fact_rows(id).unwrap().len(),
            state_of(&h, id),
            search_def_enabled(&h, id)
        ),
        (1, "completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_9cc_manual_frozen_media_conflicts() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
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
    let other = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    let _op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c9".into(),
                survivor: file.media_id,
                loser: other,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(other).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/missing-resource-searches"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_9cc_merge_during_tick_unrelated_path_and_unfreeze() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    h.set_search_rows(&[]);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let b = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: b,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let frozen_key = s.recorded_path_key(&file.path.display().to_string());
    let frozen_before = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == frozen_key)
        .unwrap();

    // Unrelated path registered for an unfrozen media C in the same batch.
    let c = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "C");
    let unrelated = file.path.parent().unwrap().join("unrelated.mkv");
    std::fs::copy(&file.path, &unrelated).unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: c,
            path: unrelated.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let unrelated_key = s.recorded_path_key(&unrelated.display().to_string());

    let _op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000ca".into(),
                survivor: file.media_id,
                loser: b,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(b).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    tick_followups_at(&h, now + 10).await;

    // Frozen path stays queued and A keeps its saved fact; unrelated path is consumed.
    let due_after = s.due_path_registration_reviews(i64::MAX, 10).unwrap();
    assert!(due_after.iter().any(|r| r.path_key == frozen_key));
    assert!(due_after.iter().all(|r| r.path_key != unrelated_key));
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert_eq!(state_of(&h, id), "completed");

    // Once unfrozen (simulating merge cancellation), a stale generation still
    // cannot acknowledge a newer registration, and the real conflict is retired.
    s.with_writer(store::Db::Library, |conn| {
        conn.execute(
            "UPDATE media SET identity_state = 'confirmed' WHERE media_id IN (?1, ?2)",
            rusqlite::params![file.media_id.to_string(), b.to_string()],
        )?;
        Ok(())
    })
    .unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: b,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !s.acknowledge_path_registration_review(&frozen_key, frozen_before.generation)
            .unwrap()
    );
    tick_followups_at(&h, now + 60).await;
    assert!(s.load_subscribe_fact_rows(id).unwrap().is_empty());
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_1d_regular_search() {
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/subscriptions/{id}/search"),
            Some(TOKEN),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    cancel_queued_search_jobs(&h, id);
    tick_followups_at(&h, now + 60).await;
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
async fn review_1d_patched_active() {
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"active"}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    cancel_queued_search_jobs(&h, id);
    tick_followups_at(&h, now + 60).await;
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
async fn review_1d_frozen() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let other = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let _op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000c9".into(),
                survivor: file.media_id,
                loser: other,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(other).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    h.set_search_rows(&[]);
    let _ = h.scheduled_search(id).await;
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_1d_return() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let season = file.path.parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "show",
        &[season.parent().unwrap().to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();
    assert_ne!(
        s.list_file_coverage().unwrap()[0].file.library_id,
        file.library_id
    );
    s.insert_library_root(domain::MediaKind::Tv, season.to_str().unwrap())
        .unwrap();
    s.drain_root_reassignments().unwrap();
    assert_eq!(
        s.list_file_coverage().unwrap()[0].file.library_id,
        file.library_id
    );
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, now + 60).await;
    assert_eq!(
        (
            s.load_subscribe_fact_rows(id).unwrap().len(),
            state_of(&h, id),
            search_def_enabled(&h, id)
        ),
        (1, "completed".into(), Some(false))
    );
}

#[tokio::test]
async fn review_1d_paused() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"paused"}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tick_followups_at(&h, now + 60).await;
    assert_eq!(state_of(&h, id), "paused");
    assert!(
        s.load_subscribe_fact_rows(id).unwrap().is_empty(),
        "contradicted fact must be retired even when paused"
    );
    assert!(
        s.pending_subscribe_coverage_recheck(id).unwrap().is_none(),
        "paused subscription must not enqueue coverage recheck"
    );
    assert_eq!(search_def_enabled(&h, id), Some(false));
}

#[tokio::test]
async fn review_1d_new_fact() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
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
    let r = h
        .app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/subscriptions/{id}"),
            Some(TOKEN),
            json!({"tracking_state":"active"}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let new_path = file.path.parent().unwrap().join("S01E01-new.mkv");
    std::fs::copy(&file.path, &new_path).unwrap();
    let mut facts = s.load_subscribe_facts(id).unwrap();
    facts.upsert(
        Some(1),
        Some(1),
        domain::QualityFact {
            score: 250,
            path: Some(new_path.display().to_string()),
        },
    );
    s.save_subscribe_facts(id, &facts).unwrap();
    let replacement = s.load_subscribe_fact_rows(id).unwrap();
    tick_followups_at(&h, now + 60).await;
    let saved = s.load_subscribe_fact_rows(id).unwrap();
    assert_eq!(saved, replacement);
    assert_eq!(state_of(&h, id), "active");
}

#[tokio::test]
async fn review_1d_after_merge() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let file = s.list_file_coverage().unwrap().remove(0).file;
    remove_ledger(&h, &file.path, false).await;
    let other = new_tv_media(&s, &s.get_media(file.media_id).unwrap().unwrap(), "B");
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id: other,
            path: file.path.display().to_string(),
            season: Some(1),
            episode: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let op = s
        .begin_media_merge(
            &store::playback::MediaMergeRequest {
                request_id: "00000000-0000-0000-0001-0000000000d1".into(),
                survivor: file.media_id,
                loser: other,
                survivor_revision: s.media_revision(file.media_id).unwrap().unwrap(),
                loser_revision: s.media_revision(other).unwrap().unwrap(),
                refresh_targets: Default::default(),
            },
            1000,
        )
        .unwrap();
    h.set_search_rows(&[]);
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    let facts = s.load_subscribe_fact_rows(id).unwrap();
    assert_eq!(facts.len(), 1);

    // Once merge completes and coverage is back on A, search keeps completed.
    assert_eq!(s.advance_media_merge(&op, 1200).unwrap().state, "succeeded");
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "completed");
    assert_eq!(search_def_enabled(&h, id), Some(false));
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap().len(), 1);

    // When the file is genuinely gone after merge, search reactivates.
    remove_ledger(&h, &file.path, true).await;
    h.scheduled_search(id).await.unwrap();
    assert_eq!(state_of(&h, id), "active");
    assert_eq!(search_def_enabled(&h, id), Some(true));
}

#[tokio::test]
async fn review_1d_return_other_unit() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let s = h.state.store();
    let file = s.list_file_coverage().unwrap().remove(0).file;
    let season = file.path.parent().unwrap();
    s.create_library(
        domain::MediaKind::Tv,
        "show",
        &[season.parent().unwrap().to_str().unwrap()],
        "everyone",
        true,
        &[],
    )
    .unwrap();
    s.drain_root_reassignments().unwrap();
    // Replace the file's published unit with E02 before returning it to A.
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
    s.insert_library_root(domain::MediaKind::Tv, season.to_str().unwrap())
        .unwrap();
    s.drain_root_reassignments().unwrap();
    assert_eq!(
        s.list_file_coverage().unwrap()[0].file.library_id,
        file.library_id
    );
    remove_ledger(&h, &file.path, false).await;
    tick_followups_at(&h, now + 60).await;
    let saved = s.load_subscribe_fact_rows(id).unwrap();
    assert!(
        !saved.iter().any(|r| r.episode == 1),
        "returning only E02 coverage to A must not keep E01 fact: {saved:?}"
    );
    assert_eq!(
        (state_of(&h, id), search_def_enabled(&h, id)),
        ("active".into(), Some(true))
    );
}

#[tokio::test]
async fn review_b0_organize() {
    let (h, id) = completed_default_fixture().await;
    cancel_queued_search_jobs(&h, id);
    let s = h.state.store();
    let now = api::job_loop::unix_now();
    tick_followups_at(&h, now + 1).await;
    let a = s.default_library(domain::MediaKind::Tv).unwrap().unwrap();
    let from = h.library_files()[0].clone();
    let to = a.root_paths[0].join("The Long Watch S01E01 renamed.mkv");
    let media_id = s.get_subscribe(id).unwrap().unwrap().media_id;
    std::fs::write(&to, b"prior episode").unwrap();
    publish_fixture_file(
        &s,
        &FixtureFile {
            media_id,
            path: to.display().to_string(),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let to_key = s.recorded_path_key(&to.display().to_string());
    let old = s
        .due_path_registration_reviews(i64::MAX, 10)
        .unwrap()
        .into_iter()
        .find(|r| r.path_key == to_key)
        .unwrap();
    remove_ledger(&h, &to, true).await;
    assert!(!to.exists());
    let r = h
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/libraries/{}/organize", a.id),
            Some(TOKEN),
            json!({"renames":[{"from":from,"to":to}]}),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(
        !s.acknowledge_path_registration_review(&old.path_key, old.generation)
            .unwrap()
    );
    let originals = s.load_subscribe_fact_rows(id).unwrap();
    assert_eq!(originals[0].path, to.display().to_string());
    remove_ledger(&h, &to, false).await;
    tick_followups_at(&h, now + 60).await;
    assert!(to.exists());
    assert_eq!(s.load_subscribe_fact_rows(id).unwrap()[0].episode, 1);
    assert_eq!(
        (
            s.load_subscribe_fact_rows(id).unwrap().len(),
            state_of(&h, id),
            search_def_enabled(&h, id)
        ),
        (1, "completed".into(), Some(false))
    );
}

#[path = "review_b0_events.rs"]
mod review_b0_events;
