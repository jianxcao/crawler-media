use super::*;

#[test]
fn transmission_malformed_targeted_lookup_is_not_authoritative_absence() {
    let capture = Capture::new();
    let (url, _server) = serve(capture.clone(), "/downloads".into());
    let dl = TransmissionDownloader::connect(TransmissionConfig {
        url,
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let payload = sample_payload();
    let expected = payload.info_hash();
    let options = default_options();
    for malformed in [
        serde_json::json!({}),
        serde_json::json!({"torrents": {}}),
        serde_json::json!({"torrents": [{"id": 4, "status": 6}]}),
        serde_json::json!({"torrents": [{"id": 5, "hashString": "ffffffffffffffffffffffffffffffffffffffff"}]}),
        serde_json::json!({"torrents": [{"id": 4, "hashString": expected}, {"id": 5, "hashString": expected}]}),
        serde_json::json!({"torrents": [{"id": 4, "hashString": expected}, {"id": 5}]}),
    ] {
        *capture.injected_torrents.lock() =
            Some(serde_json::json!({"result":"success", "arguments":malformed}).to_string());
        assert!(
            dl.query_task_status(expected, &options.ownership_tag)
                .is_err(),
            "malformed or ambiguous lookup must preserve unknown status: {malformed}"
        );
        assert!(
            dl.submit_verified(&payload, &options).is_err(),
            "an inconclusive lookup cannot authorize a fresh submission"
        );
    }
    assert!(
        !capture
            .methods
            .lock()
            .iter()
            .any(|method| method == "torrent-add")
    );

    *capture.injected_torrents.lock() =
        Some(r#"{"result":"success","arguments":{"torrents":[]}}"#.into());
    assert!(
        !dl.query_task_status(expected, &options.ownership_tag)
            .unwrap()
            .exists
    );
    *capture.injected_torrents.lock() = None;
    let live = dl
        .query_task_status(expected, &options.ownership_tag)
        .unwrap();
    assert!(
        live.exists && live.owned_by_tag,
        "normal lookup must still prove ownership"
    );
    assert_eq!(live.task_instance_id.as_deref(), Some("1"));
}
