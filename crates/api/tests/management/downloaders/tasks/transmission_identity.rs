use super::*;

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SESSION: &str = "X-Transmission-Session-Id: task-delete-session\r\n";

async fn delete_live_transmission_task(
    id: Option<i64>,
    with_session: bool,
) -> (StatusCode, Value, Vec<Value>) {
    let removes = Arc::new(Mutex::new(Vec::new()));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let removes_server = removes.clone();
    let queries_server = queries.clone();
    let server = crate::lifecycle::FakeServer::start(move |request, stream| {
        let headers = if with_session { SESSION } else { "" };
        if with_session
            && !request
                .raw
                .lines()
                .any(|header| header.eq_ignore_ascii_case(SESSION.trim_end()))
        {
            crate::lifecycle::respond(stream, "409 Conflict", headers, b"");
            return;
        }
        let rpc: Value = serde_json::from_slice(&request.body).unwrap();
        let args = &rpc["arguments"];
        let arguments = match rpc["method"].as_str().unwrap() {
            "session-get" => json!({ "rpc-version": 17, "download-dir": "/stage" }),
            "torrent-get" => {
                queries_server.lock().push(args["ids"].clone());
                json!({
                    "torrents": [{
                        "id": id,
                        "hashString": HASH,
                        "error": 0,
                        "status": 6,
                        "labels": [],
                    }],
                })
            }
            "torrent-remove" => {
                // Record malformed as well as pinned mutations. Neither fake
                // actually removes any task or files.
                removes_server.lock().push(args.clone());
                json!({})
            }
            other => panic!("unexpected Transmission RPC: {other}"),
        };
        let body = json!({ "result": "success", "arguments": arguments }).to_string();
        crate::lifecycle::respond(stream, "200 OK", headers, body.as_bytes());
    });

    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let row = post_dl(
        &app,
        json!({
            "name": "transmission-task-delete",
            "kind": "transmission",
            "url": format!("{}/transmission/rpc", server.url()),
        }),
    )
    .await;
    let downloader_id = row["id"].as_str().unwrap();
    let response = app
        .oneshot(request(
            "DELETE",
            &format!(
                "/api/v1/downloaders/tasks/{HASH}?delete_files=true&downloader_id={downloader_id}"
            ),
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = json_body(response).await;
    assert_eq!(
        queries.lock().first(),
        Some(&json!([HASH])),
        "the preflight must reach the selected live task"
    );
    let removes = removes.lock().clone();
    (status, body, removes)
}

#[tokio::test]
async fn transmission_hash_task_delete_requires_exact_live_instance() {
    for (id, with_session) in [(None, true), (Some(17), false), (Some(0), true)] {
        let (status, body, removes) = delete_live_transmission_task(id, with_session).await;
        assert!(
            removes.is_empty(),
            "a live task without a positive ID and session must not be mutated (id={id:?}, session={with_session}): {removes:?}"
        );
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["error"]["code"], "downloader.error", "{body}");
    }
}

#[tokio::test]
async fn transmission_hash_task_delete_uses_exact_live_instance() {
    let (status, body, removes) = delete_live_transmission_task(Some(17), true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        removes,
        vec![json!({"ids": [17], "delete-local-data": true})]
    );
}

#[tokio::test]
async fn list_tasks_succeeds_without_writing_when_read_only_even_with_stale_absent_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let enclosure = "https://pt.example/download.php?id=readonly-stale";
    let subscribe_id = seed_pending_at(tmp.path(), enclosure, now_secs() - 30 * 60);
    let downloader = Arc::new(MemoryDownloader::new(tmp.path().join("stage")));
    downloader.push_snapshot(downloader::TaskSnapshot {
        tag: downloader::TASK_TAG.into(),
        name: "Other.2026".into(),
        progress: 0.5,
        state: "downloading".into(),
        size_bytes: 100,
        downloaded_bytes: 50,
        uploaded_bytes: 0,
        download_speed: 1,
        upload_speed: 0,
        info_hash: "cccc".into(),
        owned_tags: vec![downloader::ownership_tag("https://pt.example/other")],
        ratio: 0.0,
        seeding_secs: 0,
        added_at: None,
        completed_at: None,
        last_activity_at: None,
        category: None,
        user_tags: Vec::new(),
    });
    let base_state = state(
        tmp.path(),
        Arc::new(Fixtures {
            requests: Mutex::new(Vec::new()),
            bodies: HashMap::new(),
        }),
        downloader,
    );
    let ro_state = base_state.clone().with_instance_writable(false);
    let app = router(ro_state);
    let resp = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/downloaders/tasks",
            Some("management-secret"),
            Value::Null,
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "read-only GET tasks must return 200 OK"
    );
    let store = Store::open(tmp.path().join("data")).unwrap();
    assert_eq!(
        store.load_pending(subscribe_id).unwrap().len(),
        1,
        "read-only GET tasks must not delete stale absent pending row"
    );
}
