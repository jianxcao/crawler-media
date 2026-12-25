use super::*;
use downloader::{DownloaderError, TransmissionConfig, TransmissionDownloader};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

fn stale_session_error(hash: &str) -> DownloaderError {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&socket);
        let mut len = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap().to_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(raw) = line.strip_prefix("content-length:") {
                len = raw.trim().parse::<usize>().unwrap();
            }
        }
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["method"],
            "session-get"
        );
        let body = r#"{"result":"success","arguments":{"rpc-version":15}}"#;
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nX-Transmission-Session-Id: session-B\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let tr = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("http://{addr}/transmission/rpc"),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    server.join().unwrap();
    tr.delete_task_instance(hash, "7", Some("session-A"), false)
        .unwrap_err()
}

#[tokio::test]
async fn review_b0_stale_session() {
    let env = BrushEnv::new(4096);
    let store = env.http.state.store();
    let (tid, hash, file) = seed_original_seeding(&env, "stale-session", api::job_loop::unix_now());
    let refusal = stale_session_error(&hash);
    *env.dl.rejected_delete.lock().unwrap() = Some(refusal);
    let (id, op) = submit_cmd(
        &env,
        "stale-session",
        json!({"kind":"downloader.delete-task","payload":{"task_id":tid}}),
    )
    .await;
    let _ = api::run_plugin_command_for_test(&env.http.state, op);
    for _ in 0..2 {
        reconcile_round(&env.http.state, op);
    }
    let result = store
        .get_plugin_operation_admin(id)
        .unwrap()
        .unwrap()
        .operation;
    assert!(env.dl.task_files_by_hash(&hash).unwrap().is_some());
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 4096]);
    assert!(
        result.state.is_terminal()
            && result.effect == store::plugins::PluginEffectObservation::NoEffect,
        "{result:?}"
    );
}
