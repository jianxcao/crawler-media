//! One-time 6-digit pairing code manager for binding platform accounts to users.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use domain::{NotificationBindingId, NotificationChannelId, UserId, UserRole};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use store::UpsertNotificationBinding;
use uuid::Uuid;

use super::driver::InboundMessage;
use crate::Store;
use crate::http::store_wait::STORE_WRITE_WAIT;
use crate::write_gate::WriteGate;

pub const PAIRING_CODE_TTL_MS: i64 = 10 * 60 * 1000;
pub const PAIRING_MAX_ATTEMPTS: u32 = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingCodeView {
    pub channel_id: NotificationChannelId,
    pub user_id: UserId,
    pub code: String,
    pub expires_at_ms: i64,
    pub max_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingOutcome {
    NotPairing,
    Paired {
        user_id: UserId,
        binding_id: NotificationBindingId,
    },
    InvalidCode {
        remaining_attempts: u32,
    },
    Exhausted,
    Expired,
    UserUnavailable,
}

struct PairingEntry {
    user_id: UserId,
    code: String,
    expires_at_ms: i64,
    attempts: u32,
    max_attempts: u32,
}

type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct PairingManager {
    entries: Mutex<HashMap<NotificationChannelId, PairingEntry>>,
    clock: ClockFn,
}

impl Default for PairingManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingManager {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(now_ms))
    }

    pub fn with_clock(clock: ClockFn) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            clock,
        }
    }

    pub fn issue_code(
        &self,
        channel_id: NotificationChannelId,
        user_id: UserId,
    ) -> PairingCodeView {
        let code = generate_six_digit_code();
        let expires_at_ms = (self.clock)() + PAIRING_CODE_TTL_MS;
        let entry = PairingEntry {
            user_id,
            code: code.clone(),
            expires_at_ms,
            attempts: 0,
            max_attempts: PAIRING_MAX_ATTEMPTS,
        };
        self.entries.lock().insert(channel_id, entry);
        PairingCodeView {
            channel_id,
            user_id,
            code,
            expires_at_ms,
            max_attempts: PAIRING_MAX_ATTEMPTS,
        }
    }

    pub fn active_code_for(&self, channel_id: NotificationChannelId) -> Option<PairingCodeView> {
        let now = (self.clock)();
        let mut guard = self.entries.lock();
        let entry = guard.get(&channel_id)?;
        if now >= entry.expires_at_ms || entry.attempts >= entry.max_attempts {
            guard.remove(&channel_id);
            return None;
        }
        Some(PairingCodeView {
            channel_id,
            user_id: entry.user_id,
            code: entry.code.clone(),
            expires_at_ms: entry.expires_at_ms,
            max_attempts: entry.max_attempts,
        })
    }

    /// Consume a pairing attempt if the inbound message looks like a pairing code.
    ///
    /// Never holds the in-memory mutex while querying or writing SQLite.
    pub fn try_consume(&self, store: &Store, msg: &InboundMessage) -> PairingOutcome {
        self.try_consume_inner(store, None, msg)
    }

    /// Consume a pairing attempt gated on instance writability and maintenance `WriteGate`.
    pub fn try_consume_with_admission(
        &self,
        store: &Store,
        writable: Arc<AtomicBool>,
        write_gate: Arc<WriteGate>,
        msg: &InboundMessage,
    ) -> PairingOutcome {
        self.try_consume_inner(store, Some((writable, write_gate)), msg)
    }

    fn match_pairing_code(
        &self,
        channel_id: NotificationChannelId,
        candidate: &str,
        explicit_pair: bool,
    ) -> Result<UserId, PairingOutcome> {
        let now = (self.clock)();
        let mut guard = self.entries.lock();
        let Some(entry) = guard.get_mut(&channel_id) else {
            return Err(if explicit_pair {
                PairingOutcome::Expired
            } else {
                PairingOutcome::NotPairing
            });
        };
        if now >= entry.expires_at_ms {
            guard.remove(&channel_id);
            return Err(PairingOutcome::Expired);
        }
        if entry.attempts >= entry.max_attempts {
            guard.remove(&channel_id);
            return Err(PairingOutcome::Exhausted);
        }
        if !constant_time_eq(entry.code.as_bytes(), candidate.as_bytes()) {
            entry.attempts += 1;
            if entry.attempts >= entry.max_attempts {
                guard.remove(&channel_id);
                return Err(PairingOutcome::Exhausted);
            }
            return Err(PairingOutcome::InvalidCode {
                remaining_attempts: entry.max_attempts - entry.attempts,
            });
        }
        let uid = entry.user_id;
        guard.remove(&channel_id);
        Ok(uid)
    }

    fn upsert_paired_binding(
        store: &Store,
        admission: Option<(Arc<AtomicBool>, Arc<WriteGate>)>,
        msg: &InboundMessage,
        matched_user_id: UserId,
    ) -> Result<NotificationBindingId, PairingOutcome> {
        let upsert = UpsertNotificationBinding {
            channel_id: msg.channel_id,
            user_id: matched_user_id,
            platform_user_id: msg.platform_user_id.clone(),
            platform_chat_id: msg.chat_id.clone(),
            platform_thread_id: msg.thread_id.clone(),
            display_name: msg.display_name.clone(),
            receive_notifications: true,
            allow_interaction: true,
        };
        let binding_res = match admission {
            Some((writable, write_gate)) => {
                let writers = store.writers();
                let admitted = Arc::new(AtomicBool::new(true));
                let admitted_c = admitted.clone();
                let res = writers.with_write_admission(
                    STORE_WRITE_WAIT,
                    move || {
                        if !writable.load(Ordering::Acquire) || write_gate.is_closed() {
                            admitted_c.store(false, Ordering::Release);
                            return Err(store::StoreError::Protected(
                                "pairing write admission closed".into(),
                            ));
                        }
                        Ok(())
                    },
                    || store.upsert_notification_binding(&upsert),
                );
                if !admitted.load(Ordering::Acquire) {
                    tracing::warn!(
                        channel_id = %msg.channel_id,
                        "pairing write refused at writer admission"
                    );
                    return Err(PairingOutcome::UserUnavailable);
                }
                match res {
                    Ok(Ok(rec)) => Ok(rec),
                    Ok(Err(err)) | Err(err) => Err(err),
                }
            }
            None => store.upsert_notification_binding(&upsert),
        };
        match binding_res {
            Ok(record) => Ok(record.id),
            Err(err) => {
                tracing::error!(
                    channel_id = %msg.channel_id,
                    user_id = %matched_user_id,
                    error = %err,
                    "failed to upsert notification binding during pairing"
                );
                Err(PairingOutcome::UserUnavailable)
            }
        }
    }

    fn try_consume_inner(
        &self,
        store: &Store,
        admission: Option<(Arc<AtomicBool>, Arc<WriteGate>)>,
        msg: &InboundMessage,
    ) -> PairingOutcome {
        if msg.callback.is_some() {
            return PairingOutcome::NotPairing;
        }
        let Some(text) = msg.text.as_deref() else {
            return PairingOutcome::NotPairing;
        };
        let Some((candidate, explicit_pair)) = parse_pairing_input(text) else {
            return PairingOutcome::NotPairing;
        };
        if let Some((writable, write_gate)) = admission.as_ref()
            && (!writable.load(Ordering::Acquire) || write_gate.is_closed())
        {
            tracing::warn!(
                channel_id = %msg.channel_id,
                "pairing rejected because instance is read-only or write gate is closed"
            );
            return PairingOutcome::UserUnavailable;
        }

        let matched_user_id =
            match self.match_pairing_code(msg.channel_id, candidate, explicit_pair) {
                Ok(uid) => uid,
                Err(outcome) => return outcome,
            };

        let user = match store.get_user(matched_user_id) {
            Ok(Some(user)) => user,
            Ok(None) => return PairingOutcome::UserUnavailable,
            Err(err) => {
                tracing::error!(
                    channel_id = %msg.channel_id,
                    user_id = %matched_user_id,
                    error = %err,
                    "failed to verify user during pairing"
                );
                return PairingOutcome::UserUnavailable;
            }
        };
        if !user.enabled || user.role != UserRole::Admin {
            return PairingOutcome::UserUnavailable;
        }

        let binding_id = match Self::upsert_paired_binding(store, admission, msg, matched_user_id) {
            Ok(id) => id,
            Err(outcome) => return outcome,
        };

        tracing::info!(
            channel_id = %msg.channel_id,
            user_id = %matched_user_id,
            binding_id = %binding_id,
            "notification channel account paired"
        );
        PairingOutcome::Paired {
            user_id: matched_user_id,
            binding_id,
        }
    }
}

/// Returns `(code_token, explicit_pair_command)` when input looks like a pairing attempt.
fn parse_pairing_input(raw: &str) -> Option<(&str, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = strip_pair_command(trimmed) {
        let token = rest.split_whitespace().next()?;
        return Some((token, true));
    }
    if is_six_digits(trimmed) {
        return Some((trimmed, false));
    }
    None
}

fn strip_pair_command(trimmed: &str) -> Option<&str> {
    let first_ws = trimmed.find(char::is_whitespace)?;
    let cmd = &trimmed[..first_ws];
    let base = cmd.split('@').next().unwrap_or(cmd);
    if base.eq_ignore_ascii_case("/pair") {
        let rest = trimmed[first_ws..].trim();
        (!rest.is_empty()).then_some(rest)
    } else {
        None
    }
}

fn is_six_digits(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Uniform 6-digit code derived from CSPRNG-backed UUID v4 bytes (no modulo bias).
fn generate_six_digit_code() -> String {
    const LIMIT: u32 = u32::MAX - (u32::MAX % 1_000_000);
    loop {
        let bytes = *Uuid::new_v4().as_bytes();
        let val = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if val < LIMIT {
            return format!("{:06}", val % 1_000_000);
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
