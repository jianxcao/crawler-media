use super::*;

async fn round39_open_subscription_for_auto_delete(h: &Harness) -> domain::SubscribeId {
    h.create_site().await;
    let id = tv_subscribe(
        h,
        json!({ "kind": "tv", "season": 1, "episode_from": 1, "episode_to": null }),
        json!({ "follow_future": false }),
    )
    .await;
    round35_import_first_two(h, id).await;
    assert_eq!(state_of(h, id), "active");
    let toggle = h
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/api/v1/subscriptions/settings",
            Some(TOKEN),
            json!({ "auto_delete_completed": true }),
        ))
        .await
        .unwrap();
    assert_eq!(toggle.status(), StatusCode::OK);
    id
}

#[tokio::test]
async fn partial_season_counts_cannot_hide_a_contradiction() {
    let catalog = round39_catalog();
    let h = Harness::with_catalog(catalog.clone());
    let id = round39_open_subscription_for_auto_delete(&h).await;
    catalog.set_status(Some("Ended"));
    *catalog.series_counts.lock() = (Some(3), Some(3));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(2)), (3, None)];
    h.scheduled_search(id).await.unwrap();
    round39_assert_still_tracking(&h, id);

    for (seasons, rows) in [
        (Some(3), vec![(1, Some(2)), (2, Some(2))]),
        (Some(3), vec![(3, None), (1, Some(2)), (2, Some(2))]),
        (None, vec![(1, Some(2)), (2, Some(2)), (3, None)]),
    ] {
        *catalog.series_counts.lock() = (seasons, Some(3));
        *catalog.season_counts.lock() = rows;
        h.scheduled_search(id).await.unwrap();
        round39_assert_still_tracking(&h, id);
    }
    *catalog.series_counts.lock() = (Some(3), Some(7));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(2)), (3, Some(2))];
    h.scheduled_search(id).await.unwrap();
    round39_assert_still_tracking(&h, id);

    // An unknown non-target season doesn't prevent valid target completion.
    *catalog.series_counts.lock() = (Some(3), Some(6));
    *catalog.season_counts.lock() = vec![(1, Some(2)), (2, Some(2)), (3, None)];
    h.scheduled_search(id).await.unwrap();
    assert!(h.state.store().get_subscribe(id).unwrap().is_none());
    assert_eq!(h.library_files().len(), 2);
}

fn round39_catalog() -> std::sync::Arc<FakeCatalog> {
    let yesterday = date_in(-1);
    let catalog =
        FakeCatalog::with_episodes(&[(1, 1, Some(yesterday.clone())), (1, 2, Some(yesterday))]);
    catalog.set_status(Some("Returning Series"));
    *catalog.series_counts.lock() = (Some(1), Some(2));
    catalog
}

fn round39_assert_still_tracking(h: &Harness, id: domain::SubscribeId) {
    assert!(
        h.state.store().get_subscribe(id).unwrap().is_some(),
        "uncertain catalog completion must not delete the Subscribe"
    );
    assert_eq!(state_of(h, id), "active");
    assert_eq!(search_def_enabled(h, id), Some(true));
    assert_eq!(
        h.state
            .store()
            .get_setting(&format!("subscribe.completed:{id}"))
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn completion_rejects_retargeted_media() {
    let catalog = round39_catalog();
    let h = Harness::with_catalog(catalog.clone());
    let id = round39_open_subscription_for_auto_delete(&h).await;
    catalog.set_status(Some("Ended"));
    *catalog.completion_missing_id.lock() = Some("200".into());
    let store = h.state.store();
    let media_id = store.get_subscribe(id).unwrap().unwrap().media_id;
    *catalog.on_completion.lock() = Some((
        1,
        Box::new(move |observed, season| {
            assert_eq!((observed, season), ("100", 1));
            super::super::fake_catalog::retarget_tv_catalog(&store, media_id, "200");
        }),
    ));
    h.scheduled_search(id).await.unwrap();
    round39_assert_still_tracking(&h, id);

    *catalog.completion_missing_id.lock() = None;
    h.scheduled_search(id).await.unwrap();
    assert!(h.state.store().get_subscribe(id).unwrap().is_none());
    assert_eq!(h.library_files().len(), 2);
}
