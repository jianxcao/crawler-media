use std::collections::HashMap;
use std::time::{Duration, Instant};

use domain::UserId;
use parking_lot::{Condvar, Mutex};
use uuid::Uuid;

use super::reauth::{MAX_TOKENS, mint_random_token, now_unix, sha256_token};
use super::types::{PluginServiceError, format_rfc3339};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CleanupTokenBinding {
    pub actor_user_id: UserId,
    pub plugin_id: String,
    pub package_hash: String,
    pub generation: i64,
    pub plan_handle: String,
    pub revision: i64,
    pub plan_digest: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CleanupTokenEntry {
    binding: CleanupTokenBinding,
    bound_operation_id: Option<Uuid>,
    idempotency: Option<(String, [u8; 32])>,
    confirmed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReserveOutcome {
    Reserved(Uuid),
    SameRequest(Uuid),
}

#[derive(Default)]
struct CleanupTokenState {
    entries: HashMap<[u8; 32], CleanupTokenEntry>,
    by_operation: HashMap<Uuid, [u8; 32]>,
}

impl CleanupTokenState {
    fn prune_expired(&mut self, now: i64) {
        self.entries.retain(|_, e| e.binding.expires_at >= now);
        self.by_operation
            .retain(|_, digest| self.entries.contains_key(digest));
    }
}

#[derive(Default)]
pub(crate) struct CleanupTokenStore {
    state: Mutex<CleanupTokenState>,
    settled: Condvar,
}

impl CleanupTokenStore {
    pub(crate) fn mint(&self, binding: CleanupTokenBinding) -> (String, String) {
        let now = now_unix();
        let (token, digest) = mint_random_token();
        let exp = binding.expires_at;
        let mut guard = self.state.lock();
        guard.prune_expired(now);
        if guard.entries.len() >= MAX_TOKENS
            && let Some(oldest) = guard
                .entries
                .iter()
                .min_by_key(|(_, e)| e.binding.expires_at)
                .map(|(k, _)| *k)
            && let Some(removed) = guard.entries.remove(&oldest)
            && let Some(op_id) = removed.bound_operation_id
        {
            guard.by_operation.remove(&op_id);
        }
        guard.entries.insert(
            digest,
            CleanupTokenEntry {
                binding,
                bound_operation_id: None,
                idempotency: None,
                confirmed: false,
            },
        );
        (token, format_rfc3339(exp))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify(
        &self,
        actor_user_id: Option<UserId>,
        plugin_id: &str,
        package_hash: &str,
        generation: i64,
        plan_handle: &str,
        revision: i64,
        plan_digest: &str,
        token: &str,
        consume: bool,
    ) -> Result<(), PluginServiceError> {
        if token.trim().is_empty() {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_required",
                "confirmation_token is required",
            ));
        }
        let now = now_unix();
        let digest = sha256_token(token);
        let mut guard = self.state.lock();
        guard.prune_expired(now);
        let Some(entry) = guard.entries.get(&digest) else {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_invalid",
                "confirmation_token missing or expired",
            ));
        };
        if entry.bound_operation_id.is_some() {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_invalid",
                "confirmation_token already bound to an operation",
            ));
        }
        Self::check_binding(
            &entry.binding,
            actor_user_id,
            plugin_id,
            package_hash,
            generation,
            plan_handle,
            revision,
            plan_digest,
            now,
        )?;
        if consume {
            guard.entries.remove(&digest);
        }
        Ok(())
    }

    /// Atomically validate and reserve a confirmation token for a host-allocated
    /// `operation_id` before publishing the command to SQLite.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reserve_operation(
        &self,
        operation_id: Uuid,
        actor_user_id: UserId,
        plugin_id: &str,
        package_hash: &str,
        generation: i64,
        plan_handle: &str,
        revision: i64,
        plan_digest: &str,
        token: &str,
        idempotency_key: &str,
        body_digest: [u8; 32],
    ) -> Result<ReserveOutcome, PluginServiceError> {
        if token.trim().is_empty() {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_required",
                "confirmation_token is required",
            ));
        }
        let now = now_unix();
        let digest = sha256_token(token);
        let mut guard = self.state.lock();
        guard.prune_expired(now);
        let Some(entry) = guard.entries.get_mut(&digest) else {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_invalid",
                "confirmation_token missing or expired",
            ));
        };
        Self::check_binding(
            &entry.binding,
            Some(actor_user_id),
            plugin_id,
            package_hash,
            generation,
            plan_handle,
            revision,
            plan_digest,
            now,
        )?;
        if let Some(existing_op) = entry.bound_operation_id {
            if entry
                .idempotency
                .as_ref()
                .is_some_and(|(k, d)| k == idempotency_key && *d == body_digest)
            {
                return Ok(ReserveOutcome::SameRequest(existing_op));
            }
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_token_invalid",
                "confirmation_token already bound to an operation",
            ));
        }
        entry.bound_operation_id = Some(operation_id);
        entry.idempotency = Some((idempotency_key.to_owned(), body_digest));
        entry.confirmed = false;
        guard.by_operation.insert(operation_id, digest);
        Ok(ReserveOutcome::Reserved(operation_id))
    }

    /// Mark an in-flight reservation as committed in SQLite.
    pub(crate) fn confirm_reservation(&self, operation_id: Uuid) {
        let mut guard = self.state.lock();
        if let Some(&digest) = guard.by_operation.get(&operation_id)
            && let Some(entry) = guard.entries.get_mut(&digest)
            && entry.bound_operation_id == Some(operation_id)
        {
            entry.confirmed = true;
            self.settled.notify_all();
        }
    }

    /// Release an uncommitted reservation after DB rollback or replay mismatch.
    pub(crate) fn release_reservation(&self, operation_id: Uuid) {
        let mut guard = self.state.lock();
        if let Some(digest) = guard.by_operation.remove(&operation_id)
            && let Some(entry) = guard.entries.get_mut(&digest)
            && entry.bound_operation_id == Some(operation_id)
            && !entry.confirmed
        {
            entry.bound_operation_id = None;
            entry.idempotency = None;
        }
        self.settled.notify_all();
    }

    /// Wait briefly (releasing the mutex) until a concurrent same-request
    /// reservation finishes committing or rolls back. Returns `true` if confirmed.
    pub(crate) fn wait_for_reservation(&self, operation_id: Uuid, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock();
        loop {
            let Some(&digest) = guard.by_operation.get(&operation_id) else {
                return false;
            };
            let Some(entry) = guard.entries.get(&digest) else {
                guard.by_operation.remove(&operation_id);
                return false;
            };
            if entry.bound_operation_id != Some(operation_id) {
                return false;
            }
            if entry.confirmed {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            self.settled.wait_for(&mut guard, deadline - now);
        }
    }

    /// Verify (and optionally consume) the in-memory confirmation binding for `operation_id`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_for_operation(
        &self,
        operation_id: Uuid,
        actor_user_id: UserId,
        plugin_id: &str,
        package_hash: &str,
        generation: i64,
        plan_handle: &str,
        revision: i64,
        plan_digest: &str,
        consume: bool,
    ) -> Result<(), PluginServiceError> {
        let now = now_unix();
        let mut guard = self.state.lock();
        guard.prune_expired(now);
        let Some(&digest) = guard.by_operation.get(&operation_id) else {
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_reconfirm_required",
                "confirmation binding missing or expired; re-preview and re-confirm",
            ));
        };
        let Some(entry) = guard.entries.get(&digest) else {
            guard.by_operation.remove(&operation_id);
            return Err(PluginServiceError::forbidden(
                "plugin.cleanup_reconfirm_required",
                "confirmation binding missing or expired; re-preview and re-confirm",
            ));
        };
        Self::check_binding(
            &entry.binding,
            Some(actor_user_id),
            plugin_id,
            package_hash,
            generation,
            plan_handle,
            revision,
            plan_digest,
            now,
        )?;
        if consume {
            guard.by_operation.remove(&operation_id);
            guard.entries.remove(&digest);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_binding(
        entry: &CleanupTokenBinding,
        actor_user_id: Option<UserId>,
        plugin_id: &str,
        package_hash: &str,
        generation: i64,
        plan_handle: &str,
        revision: i64,
        plan_digest: &str,
        now: i64,
    ) -> Result<(), PluginServiceError> {
        if actor_user_id.is_some_and(|u| u != entry.actor_user_id)
            || entry.plugin_id != plugin_id
            || entry.package_hash != package_hash
            || entry.generation != generation
            || entry.plan_handle != plan_handle
            || entry.revision != revision
            || entry.plan_digest != plan_digest
            || entry.expires_at < now
        {
            return Err(PluginServiceError::conflict(
                "plugin.cleanup_token_mismatch",
                "confirmation_token does not match plan or plugin generation",
            ));
        }
        Ok(())
    }
}
