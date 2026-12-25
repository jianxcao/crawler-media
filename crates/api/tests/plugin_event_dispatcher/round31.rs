//! Exercise unavailable readers and independent writer contention during dispatch.
use super::*;
use store::plugin_events::{OutboxDeliveryRecord, SeedSubscriberDeliveriesInput};

const NOTIFIER: &str = "org.example.evtread";
const EVENT_ID: &str = "ev-dl-read";
const DB: OutboxDb = OutboxDb::Subscribe;

async fn download_event(seed: bool, enable: bool) -> (HttpEnv, WebhookStub, i64) {
    let env = HttpEnv::new().await;
    env.enable_dev_mode().await;
    let srv = WebhookStub::start(false);
    install_notify_plugin(
        &env,
        NOTIFIER,
        "download.after",
        &["hooks:download.after", "events:download.after", "http"],
        Some(srv.addr),
        enable,
    )
    .await;
    let now_ms = store::unix_now_ms().unwrap();
    env.state
        .store()
        .emit_outbox_event(
            DB,
            &EmitOutboxEventInput {
                event_id: EVENT_ID.into(),
                schema_version: 1,
                event_domain: "download".into(),
                event_kind: "download.after".into(),
                entity_type: "download_operation".into(),
                entity_id: "op-read".into(),
                entity_sequence: None,
                entity_revision: 1,
                cause_id: "cause-read".into(),
                subject: "system".into(),
                site_id: None,
                subscribe_id: None,
                library_id: None,
                handles_json: "[\"op-read\"]".into(),
                payload_json: serde_json::to_string(&DownloadAfterEvent {
                    operation_id: "op-read".into(),
                    downloader_id: Some("dl-1".into()),
                    info_hash: Some("hash-1".into()),
                    outcome: "submitted".into(),
                    verified_total_bytes: Some(2048),
                })
                .unwrap(),
                occurred_at: now_ms,
                created_at: now_ms,
            },
        )
        .unwrap();
    if seed {
        env.state
            .store()
            .seed_event_fanout(
                DB,
                &SeedSubscriberDeliveriesInput {
                    event_id: EVENT_ID.into(),
                    plugin_ids: vec![NOTIFIER.into()],
                    next_attempt_at: now_ms,
                    now_ms,
                },
            )
            .unwrap();
    }
    (env, srv, now_ms)
}

fn receipt(state: &api::ApiState) -> OutboxDeliveryRecord {
    state
        .store()
        .get_delivery_receipt(DB, EVENT_ID, NOTIFIER)
        .unwrap()
        .unwrap()
}

async fn drain_with_busy_writer(state: &api::ApiState, db: store::Db, now: i64) -> bool {
    let store = state.store();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        store
            .with_writer(db, |_| {
                held_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                Ok(())
            })
            .unwrap();
    });
    held_rx.await.unwrap();
    let retry = api::drain_plugin_events_for_test(state, now).await;
    release_tx.send(()).unwrap();
    writer.join().unwrap();
    retry
}

async fn check_subscribe_delivered_despite_busy_writer(db: store::Db) {
    let (env, srv, now) = download_event(true, true).await;
    assert!(drain_with_busy_writer(&env.state, db, now).await);
    let delivered = receipt(&env.state);
    assert_eq!(delivered.status, OutboxDeliveryStatus::Delivered);
    assert_eq!(delivered.attempt_count, 1);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);

    assert!(!api::drain_plugin_events_for_test(&env.state, now + 10_000).await);
    assert_eq!(receipt(&env.state), delivered);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn round32_partial_claim_keeps_earlier_batch_when_library_is_busy() {
    check_subscribe_delivered_despite_busy_writer(store::Db::Library).await;
}

#[tokio::test]
async fn round32_partial_claim_still_visits_subscribe_when_app_is_busy() {
    check_subscribe_delivered_despite_busy_writer(store::Db::App).await;
}

#[tokio::test]
async fn round32_partial_claim_empty_batch_retries_without_spending_an_attempt() {
    let (env, srv, now) = download_event(true, true).await;
    let pending = receipt(&env.state);
    assert!(drain_with_busy_writer(&env.state, store::Db::Subscribe, now).await);
    assert_eq!(receipt(&env.state), pending);
    assert_eq!(pending.attempt_count, 0);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);

    assert!(!api::drain_plugin_events_for_test(&env.state, now + 250).await);
    assert_eq!(receipt(&env.state).status, OutboxDeliveryStatus::Delivered);
    assert_eq!(receipt(&env.state).attempt_count, 1);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
}

async fn restart_and_deliver_once(env: HttpEnv, srv: &WebhookStub, now: i64) {
    drop(env.app);
    drop(env.state);
    let state = plugin_http_support::build_state(env._dir.path());
    api::drain_plugin_events_for_test(&state, now).await;
    api::drain_plugin_events_for_test(&state, now + 10_000).await;
    assert_eq!(receipt(&state).status, OutboxDeliveryStatus::Delivered);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unavailable_subscriber_snapshot_keeps_fanout_pending_until_recovery() {
    let (env, srv, now) = download_event(false, true).await;
    env.state.store().reader_pool(store::Db::App).close();
    api::drain_plugin_events_for_test(&env.state, now).await;
    let pending = env
        .state
        .store()
        .list_pending_fanout_events(DB, None, None)
        .unwrap();
    assert!(pending.items.iter().any(|event| event.event_id == EVENT_ID));
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
    restart_and_deliver_once(env, &srv, now + 100).await;
}

#[tokio::test]
async fn unavailable_authority_reschedules_claim_and_delivers_once_after_recovery() {
    let (env, srv, now) = download_event(true, true).await;
    env.state.store().reader_pool(store::Db::App).close();
    api::drain_plugin_events_for_test(&env.state, now).await;
    let retry = receipt(&env.state);
    assert_eq!(retry.status, OutboxDeliveryStatus::Pending);
    assert_eq!(retry.attempt_count, 1);
    assert!(retry.next_attempt_at > now);
    assert!(retry.claim_nonce.is_none());
    api::drain_plugin_events_for_test(&env.state, retry.next_attempt_at - 1).await;
    assert_eq!(receipt(&env.state), retry);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
    restart_and_deliver_once(env, &srv, retry.next_attempt_at).await;
}

#[tokio::test]
async fn confirmed_disabled_plugin_is_rejected_without_retry() {
    let (env, srv, now) = download_event(true, false).await;
    api::drain_plugin_events_for_test(&env.state, now).await;
    let rejected = receipt(&env.state);
    assert_eq!(rejected.status, OutboxDeliveryStatus::DeadLetter);
    assert_eq!(rejected.attempt_count, 1);
    assert!(rejected.last_error.unwrap().contains("disabled"));
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn repeated_transient_reads_respect_delivery_attempt_limit() {
    let (env, srv, mut now) = download_event(true, true).await;
    env.state.store().reader_pool(store::Db::App).close();
    for attempt in 1..5 {
        api::drain_plugin_events_for_test(&env.state, now).await;
        let retry = receipt(&env.state);
        assert_eq!(retry.status, OutboxDeliveryStatus::Pending);
        assert_eq!(retry.attempt_count, attempt);
        now = retry.next_attempt_at;
    }
    api::drain_plugin_events_for_test(&env.state, now).await;
    let final_receipt = receipt(&env.state);
    assert_eq!(final_receipt.status, OutboxDeliveryStatus::DeadLetter);
    assert_eq!(final_receipt.attempt_count, 5);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn confirmed_event_grant_revocation_rejects_an_already_seeded_delivery() {
    let (env, srv, now) = download_event(true, true).await;
    let store = env.state.store();
    let mut grants = store.get_plugin_grants(NOTIFIER).unwrap();
    grants.retain(|grant| grant.capability != "events:download.after");
    plugin_http_support::plugins_fixture::replace_grants_and_enable_store(
        &store, NOTIFIER, &grants,
    );
    api::drain_plugin_events_for_test(&env.state, now).await;
    let rejected = receipt(&env.state);
    assert_eq!(rejected.status, OutboxDeliveryStatus::DeadLetter);
    assert_eq!(rejected.attempt_count, 1);
    assert!(rejected.last_error.unwrap().contains("missing scoped"));
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
}
