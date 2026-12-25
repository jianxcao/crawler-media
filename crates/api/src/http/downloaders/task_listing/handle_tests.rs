//! The list projection is read-only; no task action is dispatched by this fixture.
use super::*;
use domain::{
    Coverage, FetchMode, Filter, FilterId, MediaId, Subscribe, SubscribeId, User, UserRole,
};
use store::{
    AcceptDownloadOperationInput, DownloadOperationState, PendingDownload, ReplayedPendingInput,
    ReplayedPendingOutcome, TransitionDownloadOperationInput,
};

const HASH: &str = "e3a2af68d0a2610382a01b0afc111631c934b4b3";

fn confirmed(
    store: &store::Store,
    subscribe: &Subscribe,
    pending: &PendingDownload,
    operation_id: &str,
) {
    let operation = store
        .accept_download_operation(&AcceptDownloadOperationInput {
            operation_id: operation_id.to_owned(),
            idempotency_key: operation_id.to_owned(),
            source_kind: "subscribe".into(),
            subscribe_id: Some(subscribe.id),
            plugin_id: None,
            subject: subscribe.id.to_string(),
            cause_id: "projection".into(),
            site_id: Some(pending.torrent.site_id),
            downloader_id: pending.downloader_id,
            endpoint_fingerprint: None,
            enclosure: pending.torrent.enclosure.clone(),
            ownership_tag: format!("cm-op:{operation_id}"),
            info_hash: Some(HASH.into()),
            bytes_digest: None,
            verified_bytes: Some(100),
            request_digest: "fixture".into(),
            now_utc: 10,
        })
        .unwrap()
        .operation;
    let mut transition = TransitionDownloadOperationInput {
        operation_id: operation.operation_id,
        expected_revision: operation.revision,
        next_state: DownloadOperationState::Submitting,
        downloader_id: None,
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        submit_tags: None,
        requested_paused: None,
        info_hash: None,
        bytes_digest: None,
        verified_bytes: None,
        outcome_code: None,
        error_message: None,
        submitted_at: None,
        now_utc: 11,
    };
    let operation = store.transition_download_operation(&transition).unwrap();
    transition.expected_revision = operation.revision;
    transition.next_state = DownloadOperationState::Submitted;
    transition.submitted_at = Some(12);
    transition.now_utc = 12;
    store.transition_download_operation(&transition).unwrap();
    assert_eq!(
        store
            .ensure_replayed_pending_submission(&ReplayedPendingInput {
                subscribe_id: subscribe.id,
                score: 80,
                pending,
                info_hash: Some(HASH),
                operation_id: Some(operation_id),
                is_unknown: false,
                submitted_at: 12,
            })
            .unwrap(),
        ReplayedPendingOutcome::Inserted,
    );
}

fn list_snapshot(
    id: SubscribeId,
    input: &domain::Torrent,
    operation_id: Option<&str>,
    role: UserRole,
) -> (Value, store::Store, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = store::Store::open(directory.path()).unwrap();
    let user = User {
        id: domain::UserId::new(),
        login: "fixture".into(),
        enabled: true,
        role,
    };
    store.insert_user(&user).unwrap();
    let filter = Filter {
        id: FilterId::new(),
        name: "fixture".into(),
        atoms: Vec::new(),
        keep_old_versions: false,
    };
    store.insert_filter(&filter).unwrap();
    let sub = Subscribe {
        id,
        user_id: user.id,
        media_id: MediaId::new(),
        coverage: Coverage::Movie,
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut: false,
        keep_old_versions: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    };
    store
        .insert_media(&domain::Media {
            id: sub.media_id,
            kind: domain::MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2026),
            original_title: None,
            aliases: vec![],
            tmdb_id: None,
            douban_id: None,
            tvdb_id: None,
            bangumi_id: None,
            anilist_id: None,
        })
        .unwrap();
    store.insert_subscribe(&sub).unwrap();
    let pending = PendingDownload {
        torrent: input.clone(),
        release_override: None,
        downloader_id: Some(DownloaderId::from_uuid(uuid::Uuid::nil())),
        submitted_at: Some(12),
    };
    if let Some(operation_id) = operation_id {
        confirmed(&store, &sub, &pending, operation_id);
    } else {
        store.merge_pending(id, &[(80, pending)]).unwrap();
    }
    let rows = store.observe_pending(Some(id)).unwrap();
    let mut projected = map_task_rows(&store, &rows, &HashMap::new(), &HashMap::new(), user.id);
    assert_eq!(projected.len(), 1);
    (projected.pop().unwrap(), store, directory)
}

#[test]
fn round30_task_listing_distinguishes_confirmed_deliveries_in_the_same_slot() {
    let id = SubscribeId::new();
    let torrent = super::tests::torrent("https://task-fixture.invalid/download");
    let (a, _, _) = list_snapshot(id, &torrent, Some("first-fixture"), UserRole::Admin);
    let (b, store, _directory) =
        list_snapshot(id, &torrent, Some("second-fixture"), UserRole::Admin);
    assert_eq!(a["name"], b["name"]);
    assert_ne!(a["id"], b["id"]);
    assert_eq!(a["actionable"], true);
    assert_eq!(b["actionable"], true);
    // Check the same read-only proof the action routes use against this
    // snapshot; never submit an old confirmation to a mutating endpoint.
    assert!(
        store
            .observe_confirmed_pending_operation(id, "first-fixture")
            .unwrap()
            .is_none()
    );
    let active = store
        .observe_confirmed_pending_operation(id, "second-fixture")
        .unwrap()
        .expect("the currently listed delivery is actionable");
    assert_eq!(active.pending.torrent.enclosure, torrent.enclosure);
    assert!(
        store
            .observed_pending_action_is_current(id, &active)
            .unwrap()
    );
}

#[test]
fn round30_task_listing_is_display_only_without_a_confirmed_operator_delivery() {
    let id = SubscribeId::new();
    let torrent = super::tests::torrent("https://task-fixture.invalid/download");
    for item in [
        list_snapshot(id, &torrent, None, UserRole::Admin).0,
        list_snapshot(id, &torrent, Some("confirmed-fixture"), UserRole::Member).0,
    ] {
        assert_eq!(item["name"], torrent.title);
        assert_eq!(item["actionable"], false);
        assert!(!item["id"].as_str().unwrap().contains(&torrent.enclosure));
    }
}
