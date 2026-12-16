use super::*;
use store::stats::StatsScope;

#[test]
fn round32_pending_predecessor_check_does_not_scan_unrelated_outbox_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store.relax_sync_for_scale_seed();
    seed_later_only(&store);
    let measure = || {
        let (due, read) = store.with_stats(StatsScope::Library, || {
            store
                .list_due_deliveries(DB, None, NOW, None, Some(1))
                .unwrap()
        });
        let (claimed, write) =
            store.with_stats(StatsScope::Library, || claim_p1(&store, DB, NOW, 6_000));
        assert!(due.items.is_empty() && claimed.is_empty());
        [read.vm_steps, write.vm_steps]
    };
    let small = measure();
    store
        .with_writer(Db::Library, |conn| {
            let tx = conn.unchecked_transaction()?;
            for i in 0..2_000 {
                emit_outbox_event_in_tx(
                    &tx,
                    &sample_event(&format!("other-{i}"), "other", NOW - 1),
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let large = measure();
    println!("list / claim VM steps: 1 pending {small:?}, 2,001 pending {large:?}");
    for (before, after) in small.into_iter().zip(large) {
        assert!(
            before > 0 && after <= before + 100,
            "steps: {small:?} -> {large:?}"
        );
    }
}

#[test]
fn round32_pending_predecessor_check_skips_seeded_history_on_a_hot_entity() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store.relax_sync_for_scale_seed();
    let measure = |id| {
        store
            .emit_outbox_event(DB, &sample_event(id, "same", NOW))
            .unwrap();
        seed(&store, id, &["p1"]);
        let (due, read) = store.with_stats(StatsScope::Library, || {
            store
                .list_due_deliveries(DB, None, NOW, None, Some(1))
                .unwrap()
        });
        let (claimed, write) =
            store.with_stats(StatsScope::Library, || claim_p1(&store, DB, NOW, 6_000));
        assert_eq!(due.items[0].event.event_id, id);
        assert_eq!(claimed[0].event.event_id, id);
        complete(&store, &claimed[0], NOW);
        [read.vm_steps, write.vm_steps]
    };
    let small = measure("initial");
    store
        .with_writer(Db::Library, |conn| {
            let tx = conn.unchecked_transaction()?;
            for i in 0..10_000 {
                let event = sample_event(&format!("seeded-{i}"), "same", NOW);
                emit_outbox_event_in_tx(&tx, &event)?;
                seed_event_fanout_in_tx(
                    &tx,
                    &SeedSubscriberDeliveriesInput {
                        event_id: event.event_id,
                        plugin_ids: vec![],
                        next_attempt_at: NOW,
                        now_ms: NOW,
                    },
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    let empty = measure("empty");
    store
        .emit_outbox_event(DB, &sample_event("z", "other", NOW))
        .unwrap();
    let sparse = measure("sparse");
    println!("list / claim VM steps: baseline {small:?}, empty {empty:?}, sparse {sparse:?}");
    for large in [empty, sparse] {
        for (before, after) in small.into_iter().zip(large) {
            assert!(
                before > 0 && after <= before + 200,
                "steps: {small:?} -> {large:?}"
            );
        }
    }
}

fn seed_mixed_fanout(store: &Store, unrelated: usize, history: usize) {
    store.relax_sync_for_scale_seed();
    store
        .with_writer(Db::Library, |conn| {
            let tx = conn.unchecked_transaction()?;
            for i in 0..unrelated {
                let key = format!("other-{i}");
                emit_outbox_event_in_tx(&tx, &sample_event(&key, &key, NOW))?;
            }
            for i in 0..history {
                let event = sample_event(&format!("history-{i}"), "hot", NOW);
                emit_outbox_event_in_tx(&tx, &event)?;
                seed_event_fanout_in_tx(
                    &tx,
                    &SeedSubscriberDeliveriesInput {
                        event_id: event.event_id,
                        plugin_ids: vec![],
                        next_attempt_at: NOW,
                        now_ms: NOW,
                    },
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    for id in ["z-earlier", "a-later"] {
        store
            .emit_outbox_event(DB, &sample_event(id, "hot", NOW))
            .unwrap();
    }
}

#[test]
fn a_large_unrelated_backlog_does_not_get_copied_for_one_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_mixed_fanout(&store, 10_000, 1_000);
    seed(&store, "a-later", &["p1"]);
    assert!(claim_p1(&store, DB, NOW, 6_000).is_empty());
    seed(&store, "z-earlier", &[]);
    let (due, read) = store.with_stats(StatsScope::Library, || {
        store
            .list_due_deliveries(DB, None, NOW, None, Some(1))
            .unwrap()
    });
    let (claimed, write) =
        store.with_stats(StatsScope::Library, || claim_p1(&store, DB, NOW, 6_000));
    assert_eq!(due.items[0].event.event_id, "a-later");
    assert_eq!(claimed[0].event.event_id, "a-later");
    let steps = [read.vm_steps, write.vm_steps];
    println!("large unrelated backlog list / claim VM steps: {steps:?}");
    assert!(
        steps.into_iter().all(|count| count > 0 && count < 50_000),
        "{steps:?}"
    );
}

#[test]
fn mixed_pending_fanout_does_not_rescan_hot_history_for_each_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    seed_mixed_fanout(&store, 64, 10_000);
    let plugins: Vec<_> = (0..32).map(|i| format!("p-{i}")).collect();
    seed(
        &store,
        "a-later",
        &plugins.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let claim = || {
        store
            .claim_due_deliveries(
                DB,
                &ClaimDueDeliveriesInput {
                    plugin_id: None,
                    now_ms: NOW,
                    lease_duration_ms: 6_000,
                    limit: Some(32),
                },
            )
            .unwrap()
    };
    // No shortcut may overlook the pending predecessor among the unrelated rows.
    assert!(
        store
            .list_due_deliveries(DB, None, NOW, None, Some(32))
            .unwrap()
            .items
            .is_empty()
    );
    assert!(claim().is_empty());
    seed(&store, "z-earlier", &[]);
    let (due, read) = store.with_stats(StatsScope::Library, || {
        store
            .list_due_deliveries(DB, None, NOW, None, Some(32))
            .unwrap()
    });
    let (claimed, write) = store.with_stats(StatsScope::Library, claim);
    assert_eq!(due.items.len(), 32);
    assert_eq!(claimed.len(), 32);
    let steps = [read.vm_steps, write.vm_steps];
    println!("mixed pending list / claim VM steps: {steps:?}");
    // Even walking just one VM step per historical event per delivery
    // would take 320k steps. The claim budget includes all 32 writes.
    assert!(
        steps.into_iter().all(|count| count > 0 && count < 100_000),
        "{steps:?}"
    );
}
