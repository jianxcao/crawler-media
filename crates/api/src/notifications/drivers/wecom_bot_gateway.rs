//! Long-connection WebSocket gateway, heartbeat, reconnect backoff, ACK table,
//! and outbound Markdown / chunked media upload flows for `wecom_bot`.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use domain::{NotificationChannelId, NotificationChannelStatus};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use super::url_guard::{validate_base_url_strict, validate_resolved_ips_async};
use super::wecom_bot::WecomBotConfig;
use super::wecom_bot_protocol::{
    RECONNECT_BACKOFF_SECS, SHUTDOWN_CLOSE_BUDGET, WECOM_BOT_MAX_IMAGE_BYTES,
    WECOM_BOT_MAX_MARKDOWN_BYTES, WECOM_BOT_UPLOAD_CHUNK_ATTEMPTS, WECOM_BOT_UPLOAD_CHUNK_BYTES,
    build_image_frame, build_markdown_frame, build_ping_frame, build_subscribe_frame,
    build_upload_chunk_frame, build_upload_finish_frame, build_upload_init_frame, classify_errcode,
    format_markdown_for_send, frame_body_str, frame_errcode, frame_errmsg, frame_req_id,
    is_auth_invalid_errcode, md5_hex, parse_inbound_message, parse_target, redact_wecom_bot,
    split_markdown_utf8,
};
use super::wecom_bot_tls::{AsyncTlsStream, MaybeTlsWsStream};
use crate::notifications::driver::{
    DeliveryOutcome, InboundContext, PosterImage, RenderedOutbound,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const OUTBOUND_QUEUE_CAP: usize = 64;
const INBOUND_DISPATCH_CONCURRENCY: usize = 16;
const MAX_MISSED_PING_ACKS: usize = 2;

type WsStream = WebSocketStream<MaybeTlsWsStream>;

pub(super) struct BotSession {
    tx: Mutex<Option<mpsc::Sender<Value>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    last_target: Mutex<Option<(String, u8)>>,
    pub(super) ack_timeout: Duration,
    pub(super) heartbeat_interval: Duration,
    pub(super) secret: String,
}

enum RequestResult {
    Ack(Value),
    NotConnected(String),
    DroppedAfterSend(String),
}

enum ConnectionOutcome {
    Cancelled,
    AuthInvalid(String),
    Reconnect(String),
}

enum UploadError {
    Retryable(String),
    Fatal(String),
    AuthInvalid(String),
}

impl BotSession {
    pub(super) fn new(secret: String, ack_timeout: Duration, heartbeat_interval: Duration) -> Self {
        Self {
            tx: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            last_target: Mutex::new(None),
            ack_timeout,
            heartbeat_interval,
            secret,
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        self.tx.lock().as_ref().is_some_and(|tx| !tx.is_closed())
    }

    pub(super) fn resolve_target(
        &self,
        explicit: &str,
        default_cfg: Option<&str>,
    ) -> Option<(String, u8)> {
        if let Some(parsed) = parse_target(explicit) {
            return Some(parsed);
        }
        if let Some(cfg_default) = default_cfg.and_then(parse_target) {
            return Some(cfg_default);
        }
        self.last_target.lock().clone()
    }

    fn set_sender(&self, sender: mpsc::Sender<Value>) {
        *self.tx.lock() = Some(sender);
    }

    fn clear_and_drain(&self) {
        *self.tx.lock() = None;
        self.pending.lock().clear();
    }

    fn resolve_ack(&self, req_id: &str, frame: Value) -> bool {
        if let Some(waiter) = self.pending.lock().remove(req_id) {
            let _ = waiter.send(frame);
            return true;
        }
        false
    }

    fn remember_target(&self, target: (String, u8)) {
        *self.last_target.lock() = Some(target);
    }

    async fn request(&self, req_id: String, frame: Value) -> RequestResult {
        let sender = self.tx.lock().clone();
        let Some(sender) = sender else {
            return RequestResult::NotConnected("wecom_bot connection is not ready".to_string());
        };
        let (wait_tx, wait_rx) = oneshot::channel();
        self.pending.lock().insert(req_id.clone(), wait_tx);
        if sender.send(frame).await.is_err() {
            self.pending.lock().remove(&req_id);
            return RequestResult::NotConnected("wecom_bot connection closed".to_string());
        }
        match tokio::time::timeout(self.ack_timeout, wait_rx).await {
            Ok(Ok(reply)) => RequestResult::Ack(reply),
            Ok(Err(_)) => RequestResult::DroppedAfterSend(
                "wecom_bot connection dropped awaiting ACK".to_string(),
            ),
            Err(_) => {
                self.pending.lock().remove(&req_id);
                RequestResult::DroppedAfterSend("wecom_bot ACK timed out".to_string())
            }
        }
    }
}

pub(super) async fn run_gateway_loop(
    ctx: InboundContext,
    channel_id: NotificationChannelId,
    cfg: WecomBotConfig,
    session: Arc<BotSession>,
    interactive_enabled: bool,
    cancel: CancellationToken,
) {
    let mut attempt = 0usize;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let outcome = run_single_connection(
            &ctx,
            channel_id,
            &cfg,
            &session,
            interactive_enabled,
            &cancel,
            &mut attempt,
        )
        .await;
        session.clear_and_drain();
        match outcome {
            ConnectionOutcome::Cancelled => break,
            ConnectionOutcome::AuthInvalid(reason) => {
                tracing::warn!(channel_id = %channel_id, reason = %reason, "wecom_bot auth rejected; marking stale");
                (ctx.on_status_change)(channel_id, NotificationChannelStatus::Stale, Some(reason));
                break;
            }
            ConnectionOutcome::Reconnect(reason) => {
                if cancel.is_cancelled() {
                    break;
                }
                let secs = RECONNECT_BACKOFF_SECS[attempt.min(RECONNECT_BACKOFF_SECS.len() - 1)];
                attempt = attempt.saturating_add(1);
                tracing::warn!(
                    channel_id = %channel_id,
                    backoff_secs = secs,
                    reason = %reason,
                    "wecom_bot disconnected; scheduling reconnect"
                );
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                }
            }
        }
    }
    session.clear_and_drain();
}

async fn run_single_connection(
    ctx: &InboundContext,
    channel_id: NotificationChannelId,
    cfg: &WecomBotConfig,
    session: &Arc<BotSession>,
    interactive_enabled: bool,
    cancel: &CancellationToken,
    attempt: &mut usize,
) -> ConnectionOutcome {
    let ws = match tokio::select! {
        _ = cancel.cancelled() => return ConnectionOutcome::Cancelled,
        res = connect_ws(&cfg.ws_url, ctx.self_listen, &cfg.bot_secret) => res,
    } {
        Ok(stream) => stream,
        Err(reason) => return ConnectionOutcome::Reconnect(reason),
    };
    let (mut ws_tx, mut ws_rx) = ws.split();

    let (sub_req_id, sub_frame) = build_subscribe_frame(&cfg.bot_id, &cfg.bot_secret);
    if let Err(err) = send_ws_msg(&mut ws_tx, Message::Text(sub_frame.to_string().into())).await {
        return ConnectionOutcome::Reconnect(redact_wecom_bot(
            &format!("subscribe send failed: {err}"),
            &cfg.bot_secret,
        ));
    }
    match await_subscribe_ack(&mut ws_tx, &mut ws_rx, &sub_req_id, session, cancel).await {
        Ok(()) => {}
        Err(outcome) => return outcome,
    }

    *attempt = 0;
    tracing::info!(channel_id = %channel_id, interactive_enabled, "wecom_bot long-connection subscribed");

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(OUTBOUND_QUEUE_CAP);
    session.set_sender(outbound_tx);

    let mut heartbeat = tokio::time::interval(session.heartbeat_interval);
    heartbeat.tick().await;
    let mut pending_pings: HashSet<String> = HashSet::new();
    let inbound_sem = Arc::new(Semaphore::new(INBOUND_DISPATCH_CONCURRENCY));
    let conn_cancel = cancel.child_token();

    let close_reason = loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                conn_cancel.cancel();
                let _ = tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, ws_tx.send(Message::Close(None))).await;
                return ConnectionOutcome::Cancelled;
            }
            _ = heartbeat.tick() => {
                if pending_pings.len() >= MAX_MISSED_PING_ACKS {
                    break "heartbeat ping ACK missed twice; forcing reconnect".to_string();
                }
                let (ping_id, ping) = build_ping_frame();
                pending_pings.insert(ping_id);
                if let Err(err) = send_ws_msg(&mut ws_tx, Message::Text(ping.to_string().into())).await {
                    break format!("heartbeat send failed: {err}");
                }
            }
            Some(frame) = outbound_rx.recv() => {
                if let Err(err) = send_ws_msg(&mut ws_tx, Message::Text(frame.to_string().into())).await {
                    break format!("outbound send failed: {err}");
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        handle_incoming_text(
                            ctx,
                            channel_id,
                            session,
                            interactive_enabled,
                            &mut pending_pings,
                            &inbound_sem,
                            &conn_cancel,
                            &text,
                        );
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = send_ws_msg(&mut ws_tx, Message::Pong(payload)).await {
                            break format!("pong send failed: {err}");
                        }
                    }
                    Some(Ok(Message::Close(_))) => break "server closed connection".to_string(),
                    Some(Ok(_)) => {}
                    Some(Err(err)) => break format!("websocket read error: {err}"),
                    None => break "websocket stream ended".to_string(),
                }
            }
        }
    };
    conn_cancel.cancel();
    ConnectionOutcome::Reconnect(redact_wecom_bot(&close_reason, &cfg.bot_secret))
}

async fn await_subscribe_ack(
    ws_tx: &mut futures_util::stream::SplitSink<WsStream, Message>,
    ws_rx: &mut futures_util::stream::SplitStream<WsStream>,
    expected_req_id: &str,
    session: &BotSession,
    cancel: &CancellationToken,
) -> Result<(), ConnectionOutcome> {
    let wait = tokio::time::timeout(session.ack_timeout, async {
        while let Some(item) = ws_rx.next().await {
            match item {
                Ok(Message::Text(text)) => {
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if frame_req_id(&val) == Some(expected_req_id) {
                        let code = frame_errcode(&val);
                        if code == 0 {
                            return Ok(());
                        }
                        let reason = redact_wecom_bot(
                            &format!("subscribe failed ({code}): {}", frame_errmsg(&val)),
                            &session.secret,
                        );
                        return if is_auth_invalid_errcode(code) {
                            Err(ConnectionOutcome::AuthInvalid(reason))
                        } else {
                            Err(ConnectionOutcome::Reconnect(reason))
                        };
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = send_ws_msg(ws_tx, Message::Pong(payload)).await;
                }
                Ok(Message::Close(_)) => {
                    return Err(ConnectionOutcome::Reconnect(
                        "connection closed before subscribe ACK".to_string(),
                    ));
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(ConnectionOutcome::Reconnect(redact_wecom_bot(
                        &format!("subscribe ACK read error: {err}"),
                        &session.secret,
                    )));
                }
            }
        }
        Err(ConnectionOutcome::Reconnect(
            "stream ended before subscribe ACK".to_string(),
        ))
    });
    tokio::select! {
        _ = cancel.cancelled() => {
            let _ = tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, ws_tx.send(Message::Close(None))).await;
            Err(ConnectionOutcome::Cancelled)
        }
        res = wait => res.unwrap_or_else(|_| {
            Err(ConnectionOutcome::Reconnect("subscribe ACK timed out".to_string()))
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_text(
    ctx: &InboundContext,
    channel_id: NotificationChannelId,
    session: &BotSession,
    interactive_enabled: bool,
    pending_pings: &mut HashSet<String>,
    inbound_sem: &Arc<Semaphore>,
    conn_cancel: &CancellationToken,
    text: &str,
) {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        tracing::debug!(channel_id = %channel_id, "wecom_bot ignored non-JSON frame");
        return;
    };
    if let Some(req_id) = frame_req_id(&frame) {
        if pending_pings.remove(req_id) {
            pending_pings.clear();
            return;
        }
        if session.resolve_ack(req_id, frame.clone()) {
            return;
        }
    }
    if !interactive_enabled {
        return;
    }
    if let Some((inbound, target)) = parse_inbound_message(channel_id, &frame) {
        session.remember_target(target);
        let Ok(permit) = inbound_sem.clone().try_acquire_owned() else {
            tracing::warn!(channel_id = %channel_id, "wecom_bot inbound dispatch queue full; dropping event");
            return;
        };
        let on_inbound = ctx.on_inbound.clone();
        let cancel = conn_cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = (on_inbound)(inbound) => {}
            }
        });
    }
}

pub(super) async fn send_one_shot(
    cfg: &WecomBotConfig,
    self_listen: Option<SocketAddr>,
    ack_timeout: Duration,
    heartbeat_interval: Duration,
    channel_id: NotificationChannelId,
    target: (String, u8),
    msg: &RenderedOutbound,
) -> DeliveryOutcome {
    let ws = match connect_ws(&cfg.ws_url, self_listen, &cfg.bot_secret).await {
        Ok(s) => s,
        Err(reason) => {
            return DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            };
        }
    };
    let (mut ws_tx, mut ws_rx) = ws.split();
    let session = Arc::new(BotSession::new(
        cfg.bot_secret.clone(),
        ack_timeout,
        heartbeat_interval,
    ));
    let cancel = CancellationToken::new();
    let (sub_req_id, sub_frame) = build_subscribe_frame(&cfg.bot_id, &cfg.bot_secret);
    if let Err(err) = send_ws_msg(&mut ws_tx, Message::Text(sub_frame.to_string().into())).await {
        return DeliveryOutcome::Retryable {
            retry_after_ms: None,
            reason: redact_wecom_bot(&format!("subscribe send failed: {err}"), &cfg.bot_secret),
        };
    }
    match await_subscribe_ack(&mut ws_tx, &mut ws_rx, &sub_req_id, &session, &cancel).await {
        Ok(()) => {}
        Err(ConnectionOutcome::AuthInvalid(reason)) => {
            let _ =
                tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, ws_tx.send(Message::Close(None))).await;
            return DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            };
        }
        Err(ConnectionOutcome::Reconnect(reason)) => {
            let _ =
                tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, ws_tx.send(Message::Close(None))).await;
            return DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason,
            };
        }
        Err(ConnectionOutcome::Cancelled) => {
            return DeliveryOutcome::Retryable {
                retry_after_ms: None,
                reason: "wecom_bot one-shot cancelled".to_string(),
            };
        }
    }

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(OUTBOUND_QUEUE_CAP);
    session.set_sender(outbound_tx);
    let pump_session = session.clone();
    let pump_cancel = cancel.clone();
    let pump = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = pump_cancel.cancelled() => {
                    let _ = tokio::time::timeout(
                        SHUTDOWN_CLOSE_BUDGET,
                        ws_tx.send(Message::Close(None)),
                    ).await;
                    break;
                }
                Some(frame) = outbound_rx.recv() => {
                    if send_ws_msg(&mut ws_tx, Message::Text(frame.to_string().into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws_rx.next() => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame) = serde_json::from_str::<Value>(&text)
                            && let Some(req_id) = frame_req_id(&frame)
                        {
                            pump_session.resolve_ack(req_id, frame.clone());
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if send_ws_msg(&mut ws_tx, Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        pump_session.clear_and_drain();
    });

    let outcome = send_via_session(
        &session,
        channel_id,
        &target.0,
        target.1,
        &msg.title,
        &msg.body,
        msg.deep_link.as_deref(),
        msg.poster.as_ref(),
    )
    .await;
    cancel.cancel();
    let _ = tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, pump).await;
    outcome
}

async fn send_ws_msg(
    ws_tx: &mut futures_util::stream::SplitSink<WsStream, Message>,
    msg: Message,
) -> Result<(), String> {
    tokio::time::timeout(CONNECT_TIMEOUT, ws_tx.send(msg))
        .await
        .map_err(|_| "websocket write timed out".to_string())?
        .map_err(|err| err.to_string())
}

async fn connect_ws(
    ws_url: &str,
    self_listen: Option<SocketAddr>,
    secret: &str,
) -> Result<WsStream, String> {
    let parsed = validate_base_url_strict(ws_url, self_listen, true, &["ws", "wss"])
        .map_err(|msg| redact_wecom_bot(&msg, secret))?;
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| "ws_url missing host".to_string())?;
    let host = raw_host.trim_start_matches('[').trim_end_matches(']');
    let is_tls = parsed.scheme() == "wss";
    let addrs = tokio::time::timeout(
        CONNECT_TIMEOUT,
        validate_resolved_ips_async(&parsed, self_listen, true),
    )
    .await
    .map_err(|_| redact_wecom_bot("wecom_bot DNS lookup timed out", secret))?
    .map_err(|msg| redact_wecom_bot(&msg, secret))?;
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addrs.as_slice()))
        .await
        .map_err(|_| redact_wecom_bot("wecom_bot TCP connect timed out", secret))?
        .map_err(|err| redact_wecom_bot(&format!("wecom_bot TCP connect failed: {err}"), secret))?;
    let stream = if is_tls {
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, AsyncTlsStream::connect(tcp, host))
            .await
            .map_err(|_| redact_wecom_bot("wecom_bot TLS handshake timed out", secret))?
            .map_err(|err| redact_wecom_bot(&err, secret))?;
        MaybeTlsWsStream::Tls(Box::new(tls))
    } else {
        MaybeTlsWsStream::Plain(tcp)
    };
    let (ws, _) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::client_async(ws_url, stream),
    )
    .await
    .map_err(|_| redact_wecom_bot("wecom_bot WebSocket handshake timed out", secret))?
    .map_err(|err| {
        redact_wecom_bot(
            &format!("wecom_bot WebSocket handshake failed: {err}"),
            secret,
        )
    })?;
    Ok(ws)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_via_session(
    session: &BotSession,
    channel_id: NotificationChannelId,
    chat_id: &str,
    chat_type: u8,
    title: &str,
    body: &str,
    deep_link: Option<&str>,
    poster: Option<&PosterImage>,
) -> DeliveryOutcome {
    let markdown = format_markdown_for_send(title, body, deep_link);
    let mut prior_delivered = false;
    if let Some(photo) = poster {
        match upload_media_chunked(session, photo).await {
            Ok(media_id) => {
                let (req_id, frame) = build_image_frame(chat_id, chat_type, &media_id);
                let img_out = send_ack_request(session, req_id, frame).await;
                if img_out != DeliveryOutcome::Delivered {
                    return img_out;
                }
                prior_delivered = true;
                if markdown.is_empty() {
                    return DeliveryOutcome::Delivered;
                }
            }
            Err(UploadError::AuthInvalid(reason)) => {
                return DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                };
            }
            Err(UploadError::Retryable(reason) | UploadError::Fatal(reason)) => {
                tracing::warn!(
                    channel_id = %channel_id,
                    reason = %reason,
                    "wecom_bot media upload failed; falling back to markdown delivery"
                );
            }
        }
    }
    send_markdown_flow(session, chat_id, chat_type, &markdown, prior_delivered).await
}

async fn send_markdown_flow(
    session: &BotSession,
    chat_id: &str,
    chat_type: u8,
    markdown: &str,
    prior_delivered: bool,
) -> DeliveryOutcome {
    let chunks = split_markdown_utf8(markdown, WECOM_BOT_MAX_MARKDOWN_BYTES);
    if chunks.is_empty() {
        return DeliveryOutcome::Permanent {
            reason: "wecom_bot message text is empty".to_string(),
            auth_invalid: false,
        };
    }
    let total = chunks.len();
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let (req_id, frame) = build_markdown_frame(chat_id, chat_type, &chunk);
        let outcome = send_ack_request(session, req_id, frame).await;
        match outcome {
            DeliveryOutcome::Delivered => {}
            DeliveryOutcome::Permanent {
                reason,
                auth_invalid: true,
            } => {
                return DeliveryOutcome::Permanent {
                    reason,
                    auth_invalid: true,
                };
            }
            other if idx > 0 || prior_delivered => {
                let reason = match other {
                    DeliveryOutcome::Retryable { reason, .. }
                    | DeliveryOutcome::Permanent { reason, .. }
                    | DeliveryOutcome::Unknown { reason } => reason,
                    DeliveryOutcome::Delivered => unreachable!(),
                };
                return DeliveryOutcome::Unknown {
                    reason: format!(
                        "chunk {}/{total} failed after prior content delivered: {reason}",
                        idx + 1
                    ),
                };
            }
            other => return other,
        }
    }
    DeliveryOutcome::Delivered
}

async fn upload_media_chunked(
    session: &BotSession,
    photo: &PosterImage,
) -> Result<String, UploadError> {
    if photo.bytes.is_empty() || photo.bytes.len() > WECOM_BOT_MAX_IMAGE_BYTES {
        return Err(UploadError::Fatal(
            "poster size out of WeCom 10 MiB limit".to_string(),
        ));
    }
    let total_size = photo.bytes.len();
    let total_chunks = total_size.div_ceil(WECOM_BOT_UPLOAD_CHUNK_BYTES);
    let md5 = md5_hex(&photo.bytes);
    let filename = if photo.filename.trim().is_empty() {
        "poster.jpg"
    } else {
        photo.filename.trim()
    };

    let (init_id, init_frame) = build_upload_init_frame(filename, total_size, total_chunks, &md5);
    let init_reply = send_upload_frame(session, init_id, init_frame).await?;
    let upload_id = frame_body_str(&init_reply, "upload_id")
        .ok_or_else(|| UploadError::Fatal("aibot_upload_media_init missing upload_id".into()))?;

    for (idx, chunk) in photo.bytes.chunks(WECOM_BOT_UPLOAD_CHUNK_BYTES).enumerate() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(chunk);
        upload_single_chunk(session, &upload_id, idx, total_chunks, &encoded).await?;
    }

    let (fin_id, fin_frame) = build_upload_finish_frame(&upload_id);
    let fin_reply = send_upload_frame(session, fin_id, fin_frame).await?;
    frame_body_str(&fin_reply, "media_id")
        .ok_or_else(|| UploadError::Fatal("aibot_upload_media_finish missing media_id".into()))
}

async fn upload_single_chunk(
    session: &BotSession,
    upload_id: &str,
    chunk_index: usize,
    total_chunks: usize,
    encoded: &str,
) -> Result<(), UploadError> {
    let mut last_err = String::new();
    for _ in 0..WECOM_BOT_UPLOAD_CHUNK_ATTEMPTS {
        let (cid, cframe) = build_upload_chunk_frame(upload_id, chunk_index, encoded);
        match send_upload_frame(session, cid, cframe).await {
            Ok(_) => return Ok(()),
            Err(UploadError::Retryable(err)) => last_err = err,
            Err(fatal_or_auth) => return Err(fatal_or_auth),
        }
    }
    Err(UploadError::Retryable(format!(
        "chunk {chunk_index}/{total_chunks} failed: {last_err}"
    )))
}

async fn send_upload_frame(
    session: &BotSession,
    req_id: String,
    frame: Value,
) -> Result<Value, UploadError> {
    match session.request(req_id, frame).await {
        RequestResult::Ack(reply) => {
            let code = frame_errcode(&reply);
            if code == 0 {
                return Ok(reply);
            }
            let reason = redact_wecom_bot(
                &format!("errcode {code}: {}", frame_errmsg(&reply)),
                &session.secret,
            );
            if is_auth_invalid_errcode(code) {
                Err(UploadError::AuthInvalid(reason))
            } else if matches!(code, -1 | 45009 | 45011) {
                Err(UploadError::Retryable(reason))
            } else {
                Err(UploadError::Fatal(reason))
            }
        }
        RequestResult::NotConnected(reason) | RequestResult::DroppedAfterSend(reason) => Err(
            UploadError::Fatal(redact_wecom_bot(&reason, &session.secret)),
        ),
    }
}

async fn send_ack_request(session: &BotSession, req_id: String, frame: Value) -> DeliveryOutcome {
    match session.request(req_id, frame).await {
        RequestResult::Ack(reply) => {
            let code = frame_errcode(&reply);
            if code == 0 {
                DeliveryOutcome::Delivered
            } else {
                classify_errcode(code, &reply, &session.secret)
            }
        }
        RequestResult::NotConnected(reason) => DeliveryOutcome::Retryable {
            retry_after_ms: Some(1_000),
            reason: redact_wecom_bot(&reason, &session.secret),
        },
        RequestResult::DroppedAfterSend(reason) => DeliveryOutcome::Unknown {
            reason: redact_wecom_bot(&reason, &session.secret),
        },
    }
}
