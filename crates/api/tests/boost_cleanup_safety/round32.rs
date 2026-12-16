use super::*;
use store::{DownloadOperationState, DownloadOwnershipState, TransitionDownloadOperationInput};

#[path = "../support/task_handles.rs"]
mod task_handles;

fn assert_blocked(f: &Retained, op: Value) {
    assert_eq!(op["state"], "rejected", "{op}");
    assert_eq!(op["phase"], "protection-denied:shared-path", "{op}");
    assert_eq!(fs::read(&f.first).unwrap(), BYTES);
    assert_eq!(f.fact().retained_bytes, 4096);
    assert!(f.fact().cleanup_progress_json.is_none());
}

#[tokio::test]
async fn round32_enabled_ordinary_sibling_must_match_actual_endpoint() {
    for mode in ["previous", "missing", "conflict", "same"] {
        let f = Retained::new(Layout::SamePath, false).await;
        let payload = f.confirmation().await;
        let store = f.env.state.store();
        let dl = f.fact().downloader_id;
        let current = format!("qbittorrent|{}", f._server.url().trim_end_matches('/'));
        let old = "qbittorrent|http://127.0.0.1:9";
        // The default client is frozen to the loopback server. Its empty list
        // only excludes ordinary tasks that were actually sent there.
        let frozen = match mode {
            "previous" | "conflict" => Some(old.to_string()),
            "same" => Some(current.clone()),
            _ => None,
        };
        let mut owner = support::seed_ordinary_owner_at(&store, f.site, dl, frozen);
        if mode == "conflict" {
            owner.endpoint_fingerprint = Some(current.clone());
            store.record_download_ownership(&owner).unwrap();
        }
        let result = f.confirm(payload).await;
        assert!(!result.to_string().contains(old));
        if mode == "same" {
            assert_eq!(result["state"], "succeeded", "{result}");
            assert_eq!(f.fact().retained_bytes, 0);
            assert!(!f.first.exists());
        } else {
            assert_blocked(&f, result);
        }
    }
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_at_prepare() {
    for missing in [false, true] {
        let f = Retained::new(Layout::SamePath, false).await;
        let id = if missing {
            DownloaderId::new()
        } else {
            f.disabled_downloader(f.first.parent())
        };
        support::seed_ordinary_owner(&f.env.state.store(), f.site, id);
        assert_blocked(&f, f.prepare("r32-block").await);
    }
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_after_preview() {
    let f = Retained::new(Layout::SamePath, false).await;
    let payload = f.confirmation().await;
    support::seed_ordinary_owner(
        &f.env.state.store(),
        f.site,
        f.disabled_downloader(f.first.parent()),
    );
    assert_blocked(&f, f.confirm(payload).await);
}

fn seed_admission(
    f: &Retained,
    dl: DownloaderId,
    endpoint: String,
) -> TransitionDownloadOperationInput {
    let store = f.env.state.store();
    let mut op = support::ordinary_operation(f.site, dl);
    op.endpoint_fingerprint = Some(endpoint);
    op.source_kind = "plugin".into();
    op.plugin_id = Some("org.example.ordinary".into());
    let accepted = store.accept_download_operation(&op).unwrap().operation;
    let mut transition = TransitionDownloadOperationInput {
        operation_id: op.operation_id,
        expected_revision: accepted.revision,
        next_state: DownloadOperationState::Submitting,
        downloader_id: Some(dl),
        endpoint_fingerprint: None,
        session_id: None,
        task_instance_id: None,
        submit_tags: None,
        requested_paused: None,
        info_hash: op.info_hash,
        bytes_digest: op.bytes_digest,
        verified_bytes: op.verified_bytes,
        outcome_code: None,
        error_message: None,
        submitted_at: None,
        now_utc: op.now_utc,
    };
    transition.expected_revision = store
        .transition_download_operation(&transition)
        .unwrap()
        .revision;
    transition
}

#[tokio::test]
async fn round32_enabled_ordinary_sibling_empty_list_does_not_settle_in_flight_admission() {
    for uncertain in [false, true] {
        let f = Retained::new(Layout::UnsettledSibling, false).await;
        let confirmation = f.confirmation().await;
        let endpoint = format!("qbittorrent|{}", f._server.url());
        let mut pending = seed_admission(&f, f.fact().downloader_id, endpoint);
        let store = f.env.state.store();
        if uncertain {
            pending.next_state = DownloadOperationState::Unknown;
            store.transition_download_operation(&pending).unwrap();
        }
        assert_blocked_preview(&f).await;
        assert_blocked(&f, f.confirm(confirmation).await);
        let after = store
            .get_download_operation(&pending.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(after.state, pending.next_state);
    }
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_unsettled_plugin_add_has_no_owner_or_pending() {
    for (final_state, enabled) in [
        (DownloadOperationState::Unknown, false),
        (DownloadOperationState::Submitted, false),
        (DownloadOperationState::Unknown, true),
    ] {
        let f = Retained::new(Layout::SamePath, false).await;
        let dl = if enabled {
            f.fact().downloader_id
        } else {
            f.disabled_downloader(f.first.parent())
        };
        let store = f.env.state.store();
        let mut transition = seed_admission(&f, dl, "qbittorrent|http://127.0.0.1:9".into());
        assert_blocked(&f, f.prepare("r32-submitting").await);
        transition.next_state = final_state;
        transition.submitted_at = Some(transition.now_utc);
        store.transition_download_operation(&transition).unwrap();
        assert_blocked(&f, f.prepare("r32-without-owner").await);
        if enabled {
            continue;
        }
        store
            .retire_deleted_downloader_records(dl, transition.now_utc + 1)
            .unwrap();
        let result = f.confirm(f.confirmation().await).await;
        assert_eq!(result["state"], "succeeded", "{result}");
        assert_eq!(f.fact().retained_bytes, 0);
    }
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_cannot_borrow_another_tasks_disjoint_manifest() {
    let f = Retained::new(Layout::SamePath, false).await;
    let root = f.second.parent().unwrap();
    let id = f.add_disabled_sibling(Some(root));
    stage_original_manifest(&f, &id, root);
    let dl = f
        .env
        .state
        .store()
        .get_boost_task_fact(&id)
        .unwrap()
        .unwrap()
        .downloader_id;
    support::seed_ordinary_owner(&f.env.state.store(), f.site, dl);
    assert_blocked(&f, f.prepare("r32-unknown").await);
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_retired_deleted_and_self_do_not_block() {
    for mode in ["retired", "deleted", "self"] {
        let f = Retained::new(Layout::SamePath, false).await;
        if mode != "self" {
            let store = f.env.state.store();
            let dl = f.disabled_downloader(f.first.parent());
            let mut owner = support::seed_ordinary_owner(&f.env.state.store(), f.site, dl);
            if mode == "retired" {
                store
                    .retire_deleted_downloader_records(dl, owner.now_utc + 1)
                    .unwrap();
            } else {
                owner.ownership_state = DownloadOwnershipState::Deleted;
                store.record_download_ownership(&owner).unwrap();
            }
        }
        let op = f.confirm(f.confirmation().await).await;
        assert_eq!(op["state"], "succeeded", "{mode}: {op}");
        assert!(!f.first.exists());
        assert_eq!(f.fact().retained_bytes, 0);
    }
}

fn add_pending(f: &Retained, dl: Option<DownloaderId>) {
    let store = f.env.state.store();
    let media = domain::Media {
        id: domain::MediaId::new(),
        kind: domain::MediaKind::Movie,
        title: "Pending".into(),
        year: None,
        original_title: None,
        aliases: vec![],
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    };
    store.insert_media(&media).unwrap();
    let sub = domain::Subscribe {
        id: domain::SubscribeId::new(),
        user_id: domain::UserId::new(),
        media_id: media.id,
        coverage: domain::Coverage::Movie,
        fetch_mode: domain::FetchMode::Search,
        filter_id: store.list_filters().unwrap()[0].id,
        wash_cut: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
        keep_old_versions: false,
    };
    store.insert_subscribe(&sub).unwrap();
    let pending = store::PendingDownload {
        torrent: support::boost_plan(
            f.site,
            f.fact().downloader_id,
            "https://pt.example/pending.torrent",
            "Pending",
        )
        .torrent,
        release_override: None,
        downloader_id: dl,
        submitted_at: Some(3),
    };
    if dl.is_some() {
        task_handles::seed_confirmed_action(&store, sub.id, &pending, 3);
    } else {
        store.merge_pending(sub.id, &[(80, pending)]).unwrap();
    }
}

async fn assert_blocked_preview(f: &Retained) {
    let (status, _, body) = f
        .env
        .send(req_json(
            "GET",
            &format!(
                "/api/v1/plugins/cm.boost/brush-cleanup-preview?task_ids={}",
                f.task
            ),
            Some(TOKEN),
            &[],
            None,
        ))
        .await;
    let preview = assert_ok(status, &body, StatusCode::OK);
    assert_eq!(preview["blocked_count"], 1, "{preview}");
    assert_eq!(
        preview["tasks"][0]["blocked_reason"],
        "shared-with-active-task"
    );
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_pending_blocks_preview_and_confirm() {
    for resolved in [true, false] {
        let f = Retained::new(Layout::SamePath, false).await;
        let payload = f.confirmation().await;
        add_pending(
            &f,
            resolved.then(|| f.disabled_downloader(f.first.parent())),
        );
        assert_blocked_preview(&f).await;
        assert_blocked(&f, f.confirm(payload).await);
    }
}

#[tokio::test]
async fn round32_disabled_ordinary_sibling_pending_retired_is_not_an_active_task() {
    let f = Retained::new(Layout::SamePath, false).await;
    let id = f.disabled_downloader(f.first.parent());
    add_pending(&f, Some(id));
    let store = f.env.state.store();
    let rows = store.observe_pending(None).unwrap();
    let (sub, row) = &rows[0];
    // A stale same-hash pending reference must not survive explicit retirement.
    store
        .set_pending_info_hash(*sub, &row.pending.torrent.enclosure, HASH)
        .unwrap();
    store
        .retire_deleted_downloader_records(id, api::job_loop::unix_now())
        .unwrap();
    let op = f.confirm(f.confirmation().await).await;
    assert_eq!(op["state"], "succeeded", "{op}");
    assert!(!f.first.exists());
    assert_eq!(f.fact().retained_bytes, 0);
}
