use super::*;
mod scale;

const DB: OutboxDb = OutboxDb::Library;
const NOW: i64 = 100;

fn seed(store: &Store, event_id: &str, subscribers: &[&str]) {
    store
        .seed_event_fanout(
            DB,
            &SeedSubscriberDeliveriesInput {
                event_id: event_id.into(),
                plugin_ids: subscribers.iter().map(|&id| id.into()).collect(),
                next_attempt_at: NOW,
                now_ms: NOW,
            },
        )
        .unwrap();
}

fn seed_later_only(store: &Store) {
    // Equal timestamps: the fanout cursor sees "a" first, despite its higher sequence.
    for id in ["z", "a"] {
        store
            .emit_outbox_event(DB, &sample_event(id, "same", NOW))
            .unwrap();
    }
    seed(store, "a", &["p1"]);
}

fn complete(store: &Store, delivery: &store::plugin_events::ClaimedOutboxDelivery, now_ms: i64) {
    store
        .mark_delivered(
            DB,
            &MarkDeliveredInput {
                event_id: delivery.event.event_id.clone(),
                plugin_id: "p1".into(),
                claim_nonce: delivery.claim_nonce.clone(),
                now_ms,
            },
        )
        .unwrap();
}

#[test]
fn round32_pending_predecessor_blocks_until_its_subscriber_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_later_only(&store);
    let due = store
        .list_due_deliveries(DB, Some("p1"), NOW, None, Some(10))
        .unwrap();
    let claimed = claim_p1(&store, DB, NOW, 6_000);
    assert!(
        due.items.is_empty() && claimed.is_empty(),
        "{due:?} {claimed:?}"
    );

    seed(&store, "z", &["p1"]);
    let first = claim_p1(&store, DB, NOW, 6_000);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].event.event_id, "z");
    complete(&store, &first[0], NOW);
    assert_eq!(claim_p1(&store, DB, NOW, 6_000)[0].event.event_id, "a");
}

#[test]
fn round32_pending_predecessor_without_subscribers_releases_next_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_later_only(&store);
    assert!(claim_p1(&store, DB, NOW, 6_000).is_empty());
    seed(&store, "z", &[]);
    let next = claim_p1(&store, DB, NOW, 6_000);
    assert_eq!(next[0].event.event_id, "a");
    assert_eq!(next[0].delivery.attempt_count, 1);
}

#[test]
fn round32_pending_predecessor_is_entity_scoped_and_filtered_before_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_later_only(&store);
    let mut other_type = sample_event("c", "same", NOW);
    other_type.entity_type = "transfer".into();
    for event in [sample_event("b", "other", NOW), other_type] {
        store.emit_outbox_event(DB, &event).unwrap();
        seed(&store, &event.event_id, &["p1"]);
    }
    let first = store
        .list_due_deliveries(DB, None, NOW, None, Some(1))
        .unwrap();
    assert_eq!(first.items[0].event.event_id, "b");
    assert!(first.next_cursor.is_some());
    let cursor = DeliveryDueCursor {
        next_attempt_at: NOW,
        event_id: "b".into(),
        plugin_id: "p1".into(),
    };
    let second = store
        .list_due_deliveries(DB, None, NOW, Some(&cursor), Some(1))
        .unwrap();
    assert_eq!(second.items[0].event.event_id, "c");
    assert!(second.next_cursor.is_none());
    let claim_one = || {
        store
            .claim_due_deliveries(
                DB,
                &ClaimDueDeliveriesInput {
                    plugin_id: None,
                    now_ms: NOW,
                    lease_duration_ms: 6_000,
                    limit: Some(1),
                },
            )
            .unwrap()
    };
    assert_eq!(claim_one()[0].event.event_id, "b");
    assert_eq!(claim_one()[0].event.event_id, "c");
    assert!(claim_one().is_empty());
}

#[test]
fn round32_pending_predecessor_does_not_strand_an_existing_expired_lease() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_later_only(&store);
    seed(&store, "z", &[]);
    let old = claim_p1(&store, DB, NOW, 6_000);
    // Recreate an inversion persisted by the old dispatcher: z still unseeded
    // and a already in flight. New claims cannot create this state.
    store
        .with_writer(Db::Library, |conn| {
            conn.execute(
                "UPDATE plugin_event_outbox SET fanout_state='pending' WHERE event_id='z'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let expired = NOW + 6_000;
    assert!(claim_p1(&store, DB, expired, 6_000).is_empty());
    seed(&store, "z", &["p1"]);
    let reclaimed = claim_p1(&store, DB, expired, 6_000);
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].event.event_id, "a");
    assert_ne!(reclaimed[0].claim_nonce, old[0].claim_nonce);
    complete(&store, &reclaimed[0], expired);
    assert_eq!(claim_p1(&store, DB, expired, 6_000)[0].event.event_id, "z");
}
