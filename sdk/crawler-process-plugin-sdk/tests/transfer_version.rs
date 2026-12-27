//! The same wire sample must survive both managed-process SDKs unchanged.
use crawler_process_plugin_sdk::{HostEvent, PendingActionsResponse};
use serde_json::{Value, json};

#[test]
fn managed_transfer_and_replace_round_trip_the_same_file_version() {
    let event = json!({
        "event_kind":"transfer.completed", "event_id":"e42", "schema_version":1,
        "occurred_at":1700000000, "library_id":"library", "root_id":"root", "media_id":"media",
        "file_id":"b242ba65-7fa9-41c6-9e43-4b22f8b18ca4", "file_revision":11,
        "source_version":"version-1", "relative_path":"demo.mkv", "total_bytes":11,
        "file_count":1, "is_strm":false
    });
    let round_trip = |wire: Value| {
        serde_json::to_value(serde_json::from_value::<HostEvent>(wire).unwrap()).unwrap()
    };
    assert_eq!(round_trip(event.clone()), event);
    let page = json!({"items":[{
        "kind":"replace_with_strm", "action_id":"replace:42", "library_id":"library",
        "root_id":"root", "relative_path":"demo.mkv", "delete_local":true,
        "file_id":event["file_id"], "file_revision":11, "source_version":"version-1",
        "strm_url":"https://example.test/demo", "expected_size_bytes":11
    }], "next_cursor":"42"});
    let decoded: PendingActionsResponse = serde_json::from_value(page.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), page);
}
