//! Public WeCom callback webhook endpoints (no Bearer auth middleware).

use std::sync::{Arc, LazyLock};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::{NotificationChannelId, NotificationChannelStatus};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::http::store_wait;
use crate::management::ApiState;
use crate::notifications::driver::InboundMessage;
use crate::notifications::drivers::wecom_crypto;

const MAX_WEBHOOK_TIMESTAMP_SKEW_SECS: u64 = 300;
const MAX_CONCURRENT_WEBHOOK_TASKS: usize = 16;

static WEBHOOK_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_WEBHOOK_TASKS)));

struct WecomWebhookCreds {
    corp_id: String,
    callback_token: String,
    encoding_aes_key: String,
}

fn is_valid_timestamp(raw: &str, now_secs: i64) -> bool {
    let Ok(ts) = raw.trim().parse::<i64>() else {
        return false;
    };
    now_secs.abs_diff(ts) <= MAX_WEBHOOK_TIMESTAMP_SKEW_SECS
}

fn deterministic_msg_id(body_xml: &str, fallback_bytes: &[u8]) -> String {
    let payload = roxmltree::Document::parse(body_xml).ok().and_then(|doc| {
        doc.root_element()
            .children()
            .find(|n| n.has_tag_name("Encrypt"))
            .and_then(|n| n.text())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let mut hasher = Sha256::new();
    match payload {
        Some(enc) => hasher.update(enc.as_bytes()),
        None => hasher.update(fallback_bytes),
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("wecom:{hex}")
}

async fn load_wecom_callback_creds(
    state: &ApiState,
    id: NotificationChannelId,
) -> Option<WecomWebhookCreds> {
    let rec = store_wait::store_read(state, &[store::Db::App], move |store| {
        store.get_notification_channel(id)
    })
    .await
    .ok()?
    .ok()??;
    if rec.kind != "wecom_app"
        || !rec.enabled
        || !rec.interactive_enabled
        || rec.status == NotificationChannelStatus::Stale
    {
        return None;
    }
    let cfg: Value = serde_json::from_str(&rec.config_json).ok()?;
    let get = |k: &str| {
        cfg.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Some(WecomWebhookCreds {
        corp_id: get("corp_id")?,
        callback_token: get("callback_token")?,
        encoding_aes_key: get("encoding_aes_key")?,
    })
}

#[derive(Deserialize)]
pub(crate) struct WecomWebhookQuery {
    #[serde(default)]
    msg_signature: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    echostr: String,
}

pub(crate) async fn wecom_webhook_verify(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
    Query(q): Query<WecomWebhookQuery>,
) -> Response {
    let Ok(id) = id_raw.parse::<NotificationChannelId>() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let now_secs = crate::job_loop::unix_now();
    if !is_valid_timestamp(&q.timestamp, now_secs) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(creds) = load_wecom_callback_creds(&state, id).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match wecom_crypto::verify_and_decrypt_echostr(
        &creds.callback_token,
        &creds.encoding_aes_key,
        &creds.corp_id,
        &q.msg_signature,
        &q.timestamp,
        &q.nonce,
        &q.echostr,
    ) {
        Ok(plain) => (StatusCode::OK, plain).into_response(),
        Err(_) => StatusCode::FORBIDDEN.into_response(),
    }
}

fn extract_wecom_inbound_text(parsed: &wecom_crypto::WecomXmlMessage) -> Option<String> {
    if parsed.msg_type == "text" {
        return parsed
            .content
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    if parsed.msg_type == "event"
        && parsed
            .event
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("click"))
    {
        return match parsed.event_key.as_deref().map(str::trim) {
            Some("cmd:/subs" | "/subs") => Some("/subs".to_string()),
            Some("cmd:/jobs" | "/jobs") => Some("/jobs".to_string()),
            Some("cmd:/checkin" | "/checkin") => Some("/checkin".to_string()),
            Some("cmd:/help" | "/help") => Some("/help".to_string()),
            _ => None,
        };
    }
    None
}

pub(crate) async fn wecom_webhook_receive(
    State(state): State<ApiState>,
    Path(id_raw): Path<String>,
    Query(q): Query<WecomWebhookQuery>,
    body: Bytes,
) -> Response {
    let Ok(id) = id_raw.parse::<NotificationChannelId>() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let now_secs = crate::job_loop::unix_now();
    if !is_valid_timestamp(&q.timestamp, now_secs) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(creds) = load_wecom_callback_creds(&state, id).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok(xml) = std::str::from_utf8(&body) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let parsed = match wecom_crypto::verify_and_decrypt_message(
        &creds.callback_token,
        &creds.encoding_aes_key,
        &creds.corp_id,
        &q.msg_signature,
        &q.timestamp,
        &q.nonce,
        xml,
    ) {
        Ok(msg) => msg,
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    let hub = state.notifications().clone();
    if state.instance_writable()
        && !state.write_gate.is_closed()
        && hub.is_channel_active(id)
        && let Some(content) = extract_wecom_inbound_text(&parsed)
    {
        let Ok(permit) = WEBHOOK_PERMITS.clone().try_acquire_owned() else {
            tracing::warn!(channel_id = %id, "wecom webhook concurrency limit reached; dropping inbound message");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let message_id = parsed
            .msg_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| deterministic_msg_id(xml, &body));
        let inbound = InboundMessage {
            channel_id: id,
            message_id,
            platform_user_id: parsed.from_user_name.clone(),
            chat_id: parsed.from_user_name,
            thread_id: None,
            display_name: None,
            text: Some(content),
            callback: None,
            received_at_ms: crate::plugins::events::unix_now_ms_fallback(),
        };
        tokio::spawn(async move {
            let _permit = permit;
            let _ = hub.handle_inbound(inbound).await;
        });
    }
    (StatusCode::OK, "").into_response()
}
