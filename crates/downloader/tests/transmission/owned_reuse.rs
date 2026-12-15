use super::*;

#[derive(Clone, Copy)]
enum RequestedEffect {
    Label,
    Resume,
}

impl RequestedEffect {
    fn method(self) -> &'static str {
        match self {
            Self::Label => "torrent-set",
            Self::Resume => "torrent-start",
        }
    }
}

#[derive(Debug)]
struct Mutation {
    method: String,
    session: String,
    ids: serde_json::Value,
    labels: serde_json::Value,
    applied: bool,
}

fn reuse_with_optional_session_rollover(effect: RequestedEffect, rollover: bool) {
    use serde_json::{Value, json};
    let payload = sample_payload();
    let hash = payload.info_hash().to_owned();
    let mut options = default_options();
    if matches!(effect, RequestedEffect::Label) {
        options.extra_tags.push("plugin:fixture:label".into());
    }
    let owned_tag = options.ownership_tag.clone();
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let received = mutations.clone();
    let replaced = Mutex::new(false);
    let fake = FakeServer::start(move |request, stream| {
        let rpc: Value = serde_json::from_slice(&request.body).unwrap();
        let method = rpc["method"].as_str().unwrap();
        let mut replaced = replaced.lock();
        let session = if *replaced { "replacement" } else { "original" };
        let mut status = "200 OK";
        let mut result = "success";
        let arguments = match method {
            "session-get" => json!({ "rpc-version": 17 }),
            "torrent-get" => {
                let row = json!({
                    "id": if *replaced { 18 } else { 17 },
                    "hashString": hash,
                    "error": 0,
                    "status": if matches!(effect, RequestedEffect::Resume) { 0 } else { 6 },
                    "labels": if *replaced { vec!["foreign"] } else { vec!["crawler-media", &owned_tag] },
                });
                // The discovery response identifies the original task. From
                // the moment it leaves, the replacement is on a new session.
                *replaced |= rollover;
                json!({ "torrents": [row] })
            }
            "torrent-set" | "torrent-start" => {
                let token = request
                    .raw
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("X-Transmission-Session-Id")
                            .then(|| value.trim())
                    })
                    .unwrap_or("");
                let ids = rpc["arguments"]["ids"].clone();
                let targeted = ids.as_array().is_some_and(|ids| {
                    ids.iter().any(|value| {
                        value.as_i64() == Some(if *replaced { 18 } else { 17 })
                            || value.as_str() == Some(&hash)
                    })
                });
                received.lock().push(Mutation {
                    method: method.to_owned(),
                    session: token.to_owned(),
                    ids,
                    labels: rpc["arguments"]["labels"].clone(),
                    applied: token == session && targeted,
                });
                if token != session {
                    status = "409 Conflict";
                }
                json!({})
            }
            _ => {
                result = "unexpected method";
                json!({})
            }
        };
        let body = json!({ "result": result, "arguments": arguments }).to_string();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nX-Transmission-Session-Id: {session}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).unwrap();
    });
    let client = TransmissionDownloader::connect(TransmissionConfig {
        url: format!("{}/transmission/rpc", fake.url()),
        username: None,
        password: None,
        path_maps: vec![],
    })
    .unwrap();
    let result = client.submit_verified(&payload, &options);
    if rollover {
        assert!(
            result.is_err(),
            "rollover may not acknowledge reuse of a changed task: {result:?}"
        );
    } else {
        let ClientSubmitResult::Added {
            already_owned: true,
            receipt: Some(receipt),
            ..
        } = result.unwrap()
        else {
            panic!("unreplaced existing task should perform requested effect with its receipt");
        };
        assert_eq!(receipt.endpoint, client.endpoint());
        assert_eq!(receipt.session_id.as_deref(), Some("original"));
        assert_eq!(receipt.task_instance_id.as_deref(), Some("17"));
    }
    let attempts = mutations.lock();
    assert_eq!(
        attempts.len(),
        1,
        "no hash retry in a new session: {attempts:?}"
    );
    assert_eq!(attempts[0].method, effect.method());
    assert_eq!(attempts[0].session, "original");
    assert_eq!(attempts[0].ids, json!([17]));
    assert_eq!(attempts[0].applied, !rollover);
    if matches!(effect, RequestedEffect::Label) {
        let labels = attempts[0]
            .labels
            .as_array()
            .expect("label update arguments");
        for required in [
            downloader::TASK_TAG,
            options.ownership_tag.as_str(),
            "plugin:fixture:label",
        ] {
            assert!(
                labels.iter().any(|label| label.as_str() == Some(required)),
                "label merge must preserve and add the requested labels: {labels:?}"
            );
        }
    }
}

#[test]
fn transmission_owned_reuse_label_update_pins_the_original_session() {
    reuse_with_optional_session_rollover(RequestedEffect::Label, true);
    reuse_with_optional_session_rollover(RequestedEffect::Label, false);
}

#[test]
fn transmission_owned_reuse_resume_pins_the_original_session() {
    reuse_with_optional_session_rollover(RequestedEffect::Resume, true);
    reuse_with_optional_session_rollover(RequestedEffect::Resume, false);
}
