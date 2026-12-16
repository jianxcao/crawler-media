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
