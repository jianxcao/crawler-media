use super::*;

fn dummy_block(timestamp_ms: u64) -> KeptBlock {
    KeptBlock {
        cluster_ts: timestamp_ms,
        orig_data_start: 0,
        element_id: ID_SIMPLE_BLOCK,
        payload: vec![0; 24],
        frames: 1,
    }
}

fn collector(start_us: i64, codec_delay_ns: u64, bytes: usize, packets: usize) -> BlockCollector {
    let mut collector = BlockCollector::new(start_us, start_us + 100_000, codec_delay_ns, 48_000);
    collector.max_bytes = bytes;
    collector.max_packets = packets;
    collector
}

#[test]
fn preroll_obeys_both_local_packet_proof_limits() {
    // An ordinary two-frame priming interval; a third dummy block still fits
    // the requested phase guard, but not the injected tiny proof budget.
    for (bytes, packets) in [(80, 100), (1_000, 2)] {
        let mut blocks = collector(200_000, 42_666_666, bytes, packets);
        blocks.push(dummy_block(100), 0).unwrap();
        blocks.push(dummy_block(120), 0).unwrap();
        assert!(blocks.push(dummy_block(140), 0).is_err());
    }
}

#[test]
fn trim_frees_budget_and_preserves_the_short_preroll_only_fallback() {
    let mut blocks = collector(200_000, 0, 40, 1);
    for timestamp in [100, 120, 140] {
        blocks.push(dummy_block(timestamp), 0).unwrap();
    }
    let kept = blocks.finish();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].cluster_ts, 140);
}

#[test]
fn transferred_preroll_is_charged_once_and_stays_inside_the_combined_budget() {
    let mut blocks = collector(50_000, 0, 80, 2);
    // The first block straddles the window start and must survive transfer.
    blocks.push(dummy_block(40), 0).unwrap();
    blocks.push(dummy_block(60), 0).unwrap();
    assert!(blocks.push(dummy_block(80), 0).is_err());
    assert_eq!(
        blocks
            .finish()
            .into_iter()
            .map(|b| b.cluster_ts)
            .collect::<Vec<_>>(),
        vec![40, 60]
    );
}
