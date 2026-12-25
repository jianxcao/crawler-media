//! Single-flight QR scan binding state machine for Personal WeChat iLink (`weixin_ilink`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use domain::{NotificationChannelId, redact_notification_text};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::url_guard::{
    is_public_url, next_poll_backoff, normalize_redirect_origin, validate_base_url_strict,
    validate_remote_url,
};
pub(crate) use super::weixin_ilink_protocol::DEFAULT_BASE_URL;
use super::weixin_ilink_protocol::{
    DEFAULT_POLL_TIMEOUT, QrPollOutcome, fetch_qrcode_sync, poll_qr_status_sync,
};
use crate::notifications::driver::{BoxFuture, ChannelConfigError};
use crate::notifications::hub::NotificationError;

pub const BINDING_TTL: Duration = Duration::from_secs(5 * 60);
pub const MAX_QR_REFRESH: usize = 3;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingFlowStatus {
    Pending,
    Scanned,
    NeedInput,
    Confirmed,
    AlreadyBound,
    Expired,
    Failed,
}

impl BindingFlowStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Confirmed | Self::AlreadyBound | Self::Expired | Self::Failed
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingFlowSnapshot {
    pub flow_id: String,
    pub status: BindingFlowStatus,
    pub message: String,
    pub qr_content: Option<String>,
    pub input_label: Option<String>,
    pub channel_id: Option<NotificationChannelId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WeixinBindingResult {
    pub bot_id: String,
    pub bot_token: String,
    pub user_id: String,
    pub base_url: String,
    pub initiator: Option<domain::UserId>,
}

pub type BindingConfirmedCallback = Arc<
    dyn Fn(WeixinBindingResult) -> BoxFuture<'static, Result<NotificationChannelId, String>>
        + Send
        + Sync,
>;

struct FlowEntry {
    snapshot: BindingFlowSnapshot,
    started_at: Instant,
    verify_code: Option<String>,
    code_notify: Arc<Notify>,
    cancel: CancellationToken,
}

pub struct WeixinBindingManager {
    on_confirmed: BindingConfirmedCallback,
    begin_lock: tokio::sync::Mutex<()>,
    shutting_down: AtomicBool,
    flows: Arc<Mutex<HashMap<String, FlowEntry>>>,
    tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    poll_interval: Duration,
    poll_timeout: Duration,
    self_listen: Option<SocketAddr>,
}

impl WeixinBindingManager {
    pub fn new(on_confirmed: BindingConfirmedCallback) -> Self {
        Self {
            on_confirmed,
            begin_lock: tokio::sync::Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            flows: Arc::new(Mutex::new(HashMap::new())),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            poll_interval: DEFAULT_POLL_INTERVAL,
            poll_timeout: DEFAULT_POLL_TIMEOUT,
            self_listen: None,
        }
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn with_poll_timeout(mut self, timeout: Duration) -> Self {
        self.poll_timeout = timeout;
        self
    }

    #[allow(dead_code)]
    pub fn with_self_listen(mut self, self_listen: Option<SocketAddr>) -> Self {
        self.self_listen = self_listen;
        self
    }

    /// Starts a new single-flight QR binding flow, cancelling any previously active flow.
    pub async fn begin_flow(
        &self,
        base_url_override: Option<String>,
        existing_tokens: Vec<String>,
        initiator: Option<domain::UserId>,
    ) -> Result<BindingFlowSnapshot, NotificationError> {
        let _begin_guard = self.begin_lock.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(NotificationError::Internal(
                "weixin binding manager is shutting down".to_string(),
            ));
        }
        let base_url = self.normalize_base_url(base_url_override.as_deref())?;
        self.cancel_active_flows();

        let qr_base = base_url.clone();
        let qr_tokens = existing_tokens.clone();
        let self_listen = self.self_listen;
        let (qrcode, qr_content) = tokio::task::spawn_blocking(move || {
            fetch_qrcode_sync(&qr_base, &qr_tokens, self_listen)
        })
        .await
        .map_err(|err| NotificationError::Internal(err.to_string()))?
        .map_err(NotificationError::Internal)?;

        self.cancel_active_flows();
        let flow_id = uuid::Uuid::new_v4().simple().to_string();
        let snapshot = BindingFlowSnapshot {
            flow_id: flow_id.clone(),
            status: BindingFlowStatus::Pending,
            message: "请用手机微信扫描二维码".to_string(),
            qr_content: Some(qr_content),
            input_label: None,
            channel_id: None,
        };
        let cancel = CancellationToken::new();
        let code_notify = Arc::new(Notify::new());
        let entry = FlowEntry {
            snapshot: snapshot.clone(),
            started_at: Instant::now(),
            verify_code: None,
            code_notify: code_notify.clone(),
            cancel: cancel.clone(),
        };
        let flows_arc = self.flows.clone();
        let on_confirmed = self.on_confirmed.clone();
        let poll_interval = self.poll_interval;
        let poll_timeout = self.poll_timeout;
        let self_listen = self.self_listen;
        let task_flow_id = flow_id.clone();
        {
            let mut flows = self.flows.lock();
            let mut tasks = self.tasks.lock();
            if self.shutting_down.load(Ordering::Acquire) {
                return Err(NotificationError::Internal(
                    "weixin binding manager is shutting down".to_string(),
                ));
            }
            flows.insert(flow_id.clone(), entry);
            let task = tokio::spawn(async move {
                drive_binding_flow(
                    task_flow_id,
                    base_url,
                    qrcode,
                    existing_tokens,
                    initiator,
                    flows_arc,
                    on_confirmed,
                    code_notify,
                    cancel,
                    poll_interval,
                    poll_timeout,
                    self_listen,
                )
                .await;
            });
            tasks.insert(flow_id, task);
        }
        Ok(snapshot)
    }

    /// Returns a pure in-memory snapshot of the requested binding flow.
    pub fn get_flow(&self, flow_id: &str) -> Option<BindingFlowSnapshot> {
        self.flows
            .lock()
            .get(flow_id)
            .map(|entry| entry.snapshot.clone())
    }

    /// Submits pairing digits when the flow is awaiting `NeedInput`.
    pub fn submit_input(
        &self,
        flow_id: &str,
        code: &str,
    ) -> Result<BindingFlowSnapshot, NotificationError> {
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Err(NotificationError::Config(
                ChannelConfigError::MissingField {
                    field: "code".to_string(),
                },
            ));
        }
        let mut flows = self.flows.lock();
        let entry = flows.get_mut(flow_id).ok_or_else(|| {
            NotificationError::Internal(format!("binding flow '{flow_id}' not found"))
        })?;
        if entry.snapshot.status.is_terminal() {
            return Err(NotificationError::Internal(
                "binding flow has already ended".to_string(),
            ));
        }
        if entry.snapshot.status != BindingFlowStatus::NeedInput {
            return Err(NotificationError::Internal(
                "binding flow is not awaiting verification input".to_string(),
            ));
        }
        entry.verify_code = Some(trimmed.to_string());
        entry.snapshot.status = BindingFlowStatus::Scanned;
        entry.snapshot.input_label = None;
        entry.snapshot.message = "正在校验配对码…".to_string();
        let notify = entry.code_notify.clone();
        let snapshot = entry.snapshot.clone();
        drop(flows);
        notify.notify_one();
        Ok(snapshot)
    }

    pub async fn shutdown(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut flows = self.flows.lock();
            self.shutting_down.store(true, Ordering::Release);
            for entry in flows.values_mut() {
                entry.cancel.cancel();
            }
            self.tasks.lock().drain().map(|(_, h)| h).collect()
        };
        for handle in tasks {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn normalize_base_url(&self, raw: Option<&str>) -> Result<String, NotificationError> {
        let candidate = raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BASE_URL);
        let parsed =
            validate_base_url_strict(candidate, self.self_listen, true, &["http", "https"])
                .map_err(|msg| NotificationError::InvalidUrl {
                    field: "base_url".to_string(),
                    message: msg,
                })?;
        Ok(parsed.to_string().trim_end_matches('/').to_string())
    }

    fn cancel_active_flows(&self) {
        let mut stale_ids = Vec::new();
        let mut finished_ids = Vec::new();
        let now = Instant::now();
        {
            let mut flows = self.flows.lock();
            for (id, entry) in flows.iter_mut() {
                if !entry.snapshot.status.is_terminal() {
                    entry.snapshot.status = BindingFlowStatus::Expired;
                    entry.snapshot.input_label = None;
                    entry.snapshot.message = "已发起新的绑定，本流程终止".to_string();
                    entry.cancel.cancel();
                    stale_ids.push(id.clone());
                } else if now.duration_since(entry.started_at) > BINDING_TTL {
                    finished_ids.push(id.clone());
                }
            }
            for id in &finished_ids {
                flows.remove(id);
            }
        }
        let mut tasks = self.tasks.lock();
        for id in stale_ids.into_iter().chain(finished_ids) {
            if let Some(handle) = tasks.remove(&id) {
                handle.abort();
            }
        }
    }
}

struct FlowDriverState {
    flow_id: String,
    initial_base_url: String,
    poll_base_url: String,
    qrcode: String,
    verify_code: Option<String>,
    qr_refresh_count: usize,
    existing_tokens: Vec<String>,
    initiator: Option<domain::UserId>,
    flows: Arc<Mutex<HashMap<String, FlowEntry>>>,
    on_confirmed: BindingConfirmedCallback,
    code_notify: Arc<Notify>,
    cancel: CancellationToken,
    deadline: Instant,
    self_listen: Option<SocketAddr>,
}

enum StepAction {
    Continue,
    Backoff(Duration),
    PollNow,
    Stop,
}

#[allow(clippy::too_many_arguments)]
async fn drive_binding_flow(
    flow_id: String,
    initial_base_url: String,
    initial_qrcode: String,
    existing_tokens: Vec<String>,
    initiator: Option<domain::UserId>,
    flows: Arc<Mutex<HashMap<String, FlowEntry>>>,
    on_confirmed: BindingConfirmedCallback,
    code_notify: Arc<Notify>,
    cancel: CancellationToken,
    poll_interval: Duration,
    poll_timeout: Duration,
    self_listen: Option<SocketAddr>,
) {
    let mut state = FlowDriverState {
        flow_id,
        poll_base_url: initial_base_url.clone(),
        initial_base_url,
        qrcode: initial_qrcode,
        verify_code: None,
        qr_refresh_count: 0,
        existing_tokens,
        initiator,
        flows,
        on_confirmed,
        code_notify,
        cancel,
        deadline: Instant::now() + BINDING_TTL,
        self_listen,
    };
    let mut consecutive_errors: u32 = 0;

    while Instant::now() < state.deadline {
        if state.cancel.is_cancelled() {
            return;
        }
        let req_base = state.poll_base_url.clone();
        let req_qr = state.qrcode.clone();
        let req_code = state.verify_code.clone();
        let req_listen = state.self_listen;
        let req_allow_private = !is_public_url(&state.initial_base_url);
        let outcome = tokio::select! {
            _ = state.cancel.cancelled() => return,
            joined = tokio::task::spawn_blocking(move || {
                poll_qr_status_sync(
                    &req_base,
                    &req_qr,
                    req_code.as_deref(),
                    poll_timeout,
                    req_listen,
                    req_allow_private,
                )
            }) => match joined {
                Ok(res) => res,
                Err(_) => return,
            }
        };
        if state.cancel.is_cancelled() {
            return;
        }
        let action = match outcome {
            QrPollOutcome::Wait => {
                consecutive_errors = 0;
                StepAction::Continue
            }
            QrPollOutcome::Retry(reason) => {
                let wait = next_poll_backoff(consecutive_errors);
                consecutive_errors = consecutive_errors.saturating_add(1);
                tracing::warn!(flow_id = %state.flow_id, backoff_secs = wait.as_secs(), reason = %reason, "weixin_ilink qr status poll failed; backing off");
                StepAction::Backoff(wait)
            }
            QrPollOutcome::Payload(payload) => {
                consecutive_errors = 0;
                handle_qr_status(&mut state, &payload).await
            }
        };
        match action {
            StepAction::Stop => return,
            StepAction::PollNow => continue,
            StepAction::Continue => {
                if sleep_or_cancel(poll_interval, &state.cancel).await {
                    return;
                }
            }
            StepAction::Backoff(wait) => {
                if sleep_or_cancel(wait, &state.cancel).await {
                    return;
                }
            }
        }
    }

    if !state.cancel.is_cancelled() {
        mark_expired(&state.flows, &state.flow_id, "绑定超时，请重新发起");
    }
}

async fn handle_qr_status(state: &mut FlowDriverState, payload: &Value) -> StepAction {
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("wait");

    match status {
        "scaned" => {
            state.verify_code = None;
            update_flow(&state.flows, &state.flow_id, |s| {
                s.status = BindingFlowStatus::Scanned;
                s.input_label = None;
                s.message = "已扫码，请在手机上确认".to_string();
            });
            StepAction::Continue
        }
        "need_verify_code" | "need_verifycode" => {
            let rejected = state.verify_code.take().is_some();
            match wait_for_verify_code(
                &state.flows,
                &state.flow_id,
                &state.code_notify,
                &state.cancel,
                state.deadline,
                rejected,
            )
            .await
            {
                Some(code) => {
                    state.verify_code = Some(code);
                    StepAction::PollNow
                }
                None => {
                    if !state.cancel.is_cancelled() {
                        mark_expired(&state.flows, &state.flow_id, "绑定超时，请重新发起");
                    }
                    StepAction::Stop
                }
            }
        }
        "verify_code_blocked" => {
            mark_failed(
                &state.flows,
                &state.flow_id,
                "配对码错误次数过多，请稍后重新发起绑定",
            );
            StepAction::Stop
        }
        "expired" => refresh_flow_qrcode(state).await,
        "scaned_but_redirect" => {
            if let Some(host) = payload
                .get("redirect_host")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let base_url = state.initial_base_url.clone();
                let host_owned = host.to_string();
                let self_listen = state.self_listen;
                if let Ok(Ok(origin)) = tokio::task::spawn_blocking(move || {
                    normalize_redirect_origin(&host_owned, &base_url, self_listen)
                })
                .await
                {
                    state.poll_base_url = origin;
                }
            }
            StepAction::Continue
        }
        "binded_redirect" => {
            mark_already_bound(&state.flows, &state.flow_id);
            StepAction::Stop
        }
        "confirmed" => {
            handle_confirmed(
                &state.flows,
                &state.flow_id,
                payload,
                &state.initial_base_url,
                &state.existing_tokens,
                state.initiator,
                &state.on_confirmed,
                &state.cancel,
                state.self_listen,
            )
            .await;
            StepAction::Stop
        }
        _ => StepAction::Continue,
    }
}

async fn refresh_flow_qrcode(state: &mut FlowDriverState) -> StepAction {
    state.qr_refresh_count += 1;
    if state.qr_refresh_count > MAX_QR_REFRESH {
        mark_expired(
            &state.flows,
            &state.flow_id,
            "二维码多次过期，请重新发起绑定",
        );
        return StepAction::Stop;
    }
    let refresh_base = state.initial_base_url.clone();
    let refresh_tokens = state.existing_tokens.clone();
    let refresh_listen = state.self_listen;
    match tokio::task::spawn_blocking(move || {
        fetch_qrcode_sync(&refresh_base, &refresh_tokens, refresh_listen)
    })
    .await
    {
        Ok(Ok((next_qr, next_content))) => {
            state.qrcode = next_qr;
            state.verify_code = None;
            update_flow(&state.flows, &state.flow_id, |s| {
                s.status = BindingFlowStatus::Pending;
                s.qr_content = Some(next_content);
                s.input_label = None;
                s.message = "二维码已刷新，请重新扫描".to_string();
            });
            StepAction::Continue
        }
        _ => {
            mark_failed(
                &state.flows,
                &state.flow_id,
                "刷新微信二维码失败，请重新发起绑定",
            );
            StepAction::Stop
        }
    }
}

async fn wait_for_verify_code(
    flows: &Arc<Mutex<HashMap<String, FlowEntry>>>,
    flow_id: &str,
    code_notify: &Arc<Notify>,
    cancel: &CancellationToken,
    deadline: Instant,
    rejected: bool,
) -> Option<String> {
    {
        let mut guard = flows.lock();
        let entry = guard.get_mut(flow_id)?;
        if entry.snapshot.status.is_terminal() {
            return None;
        }
        entry.verify_code = None;
        entry.snapshot.status = BindingFlowStatus::NeedInput;
        entry.snapshot.input_label = Some("手机微信配对数字".to_string());
        entry.snapshot.message = if rejected {
            "配对码不正确，请重新输入".to_string()
        } else {
            "请输入手机微信上显示的数字".to_string()
        };
    }

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        tokio::select! {
            _ = cancel.cancelled() => return None,
            _ = tokio::time::sleep(remaining) => return None,
            _ = code_notify.notified() => {
                let mut guard = flows.lock();
                let entry = guard.get_mut(flow_id)?;
                if let Some(code) = entry.verify_code.take() {
                    return Some(code);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_confirmed(
    flows: &Arc<Mutex<HashMap<String, FlowEntry>>>,
    flow_id: &str,
    payload: &Value,
    fallback_base_url: &str,
    existing_tokens: &[String],
    initiator: Option<domain::UserId>,
    on_confirmed: &BindingConfirmedCallback,
    cancel: &CancellationToken,
    self_listen: Option<SocketAddr>,
) {
    let bot_id = payload
        .get("ilink_bot_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bot_token = payload
        .get("bot_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (Some(bot_id), Some(bot_token)) = (bot_id, bot_token) else {
        mark_failed(flows, flow_id, "绑定失败：服务端未返回完整凭据");
        return;
    };
    if existing_tokens.iter().any(|t| t == &bot_token) {
        mark_already_bound(flows, flow_id);
        return;
    }
    let user_id = payload
        .get("ilink_user_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let raw_base = payload
        .get("baseurl")
        .and_then(Value::as_str)
        .map(str::to_string);
    let fb_base = fallback_base_url.to_string();
    let base_url = tokio::task::spawn_blocking(move || {
        resolve_confirmed_base_url(raw_base.as_deref(), &fb_base, self_listen)
    })
    .await
    .unwrap_or_else(|_| fallback_base_url.to_string());

    let result = WeixinBindingResult {
        bot_id,
        bot_token,
        user_id,
        base_url,
        initiator,
    };
    match (on_confirmed)(result).await {
        Ok(channel_id) => {
            if cancel.is_cancelled() {
                return;
            }
            update_flow(flows, flow_id, |s| {
                s.status = BindingFlowStatus::Confirmed;
                s.channel_id = Some(channel_id);
                s.input_label = None;
                s.message =
                    "绑定完成，微信通道已启动（请先在微信向机器人发一条消息以激活主动通知）"
                        .to_string();
            });
        }
        Err(err) => {
            let safe = redact_notification_text(&err);
            mark_failed(flows, flow_id, &format!("绑定成功但保存/启动失败：{safe}"));
        }
    }
}

fn resolve_confirmed_base_url(
    raw: Option<&str>,
    fallback_base_url: &str,
    self_listen: Option<SocketAddr>,
) -> String {
    let Some(candidate) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback_base_url.to_string();
    };
    match validate_remote_url(candidate, fallback_base_url, self_listen, false) {
        Ok(parsed) => parsed.to_string().trim_end_matches('/').to_string(),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "weixin_ilink confirmed baseurl failed validation; falling back"
            );
            fallback_base_url.to_string()
        }
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

fn update_flow(
    flows: &Arc<Mutex<HashMap<String, FlowEntry>>>,
    flow_id: &str,
    mutate: impl FnOnce(&mut BindingFlowSnapshot),
) {
    if let Some(entry) = flows.lock().get_mut(flow_id)
        && !entry.snapshot.status.is_terminal()
    {
        mutate(&mut entry.snapshot);
    }
}

fn mark_already_bound(flows: &Arc<Mutex<HashMap<String, FlowEntry>>>, flow_id: &str) {
    update_flow(flows, flow_id, |s| {
        s.status = BindingFlowStatus::AlreadyBound;
        s.input_label = None;
        s.message = "该微信已绑定过本实例，无需重复绑定".to_string();
    });
}

fn mark_expired(flows: &Arc<Mutex<HashMap<String, FlowEntry>>>, flow_id: &str, msg: &str) {
    update_flow(flows, flow_id, |s| {
        s.status = BindingFlowStatus::Expired;
        s.input_label = None;
        s.message = msg.to_string();
    });
}

fn mark_failed(flows: &Arc<Mutex<HashMap<String, FlowEntry>>>, flow_id: &str, msg: &str) {
    update_flow(flows, flow_id, |s| {
        s.status = BindingFlowStatus::Failed;
        s.input_label = None;
        s.message = msg.to_string();
    });
}
