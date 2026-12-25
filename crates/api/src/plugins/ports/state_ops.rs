//! Lifecycle and runtime `PluginState` (KV/Blob) helpers for `StoreHostPorts`.

use plugin_api::{ApiError, EntryPage, ErrorCode, GuestRole, PageRequest};
use plugin_host::{HostPorts, Invocation};
use store::plugins::{PluginStateEntry, PluginStateKind};

use super::ops_and_errors::{parse_etag, state_entry_dto};
use super::{ActiveAuth, ActiveInvocation, HostDeps, StoreHostPorts, api_err, map_store_error};
use crate::plugins::effect::PluginInvocationRole;
use store::plugins::{PluginCommandCause, PluginSubject};

impl StoreHostPorts {
    pub(super) fn state_get(
        &self,
        inv: &Invocation,
        kind: PluginStateKind,
        key: &str,
    ) -> Result<Option<PluginStateEntry>, ApiError> {
        let ctx = self.lookup(inv)?;
        let authority = self.runtime_authority(&ctx)?;
        if !self.authorized(inv, kind.capability()) {
            return Err(api_err(ErrorCode::PermissionDenied, "permission denied"));
        }
        ctx.deps
            .store
            .plugin_state_get(authority, kind, key)
            .map_err(map_store_error)
    }

    pub(super) fn state_list(
        &self,
        inv: &Invocation,
        kind: PluginStateKind,
        prefix: &str,
        page: PageRequest,
    ) -> Result<EntryPage, ApiError> {
        let ctx = self.lookup(inv)?;
        let authority = self.runtime_authority(&ctx)?;
        if !self.authorized(inv, kind.capability()) {
            return Err(api_err(ErrorCode::PermissionDenied, "permission denied"));
        }
        let limit = (page.limit.max(1) as usize).min(100);
        let entries = ctx
            .deps
            .store
            .plugin_state_list_entries(authority, kind, prefix, page.cursor.as_deref(), Some(limit))
            .map_err(map_store_error)?;
        let cap = if kind == PluginStateKind::Blob {
            limit.min(32)
        } else {
            limit
        };
        let next_cursor = if entries.len() == cap {
            entries.last().map(|entry| entry.key.clone())
        } else {
            None
        };
        Ok(EntryPage {
            items: entries.into_iter().map(state_entry_dto).collect(),
            next_cursor,
        })
    }

    fn check_state_write_role(
        inv_role: GuestRole,
        ctx_role: PluginInvocationRole,
        kind: PluginStateKind,
    ) -> Result<(), ApiError> {
        let role_forbidden = matches!(
            inv_role,
            GuestRole::Lifecycle | GuestRole::Filter | GuestRole::Gate | GuestRole::Notify
        ) || matches!(
            ctx_role,
            PluginInvocationRole::Lifecycle
                | PluginInvocationRole::Filter
                | PluginInvocationRole::Gate
                | PluginInvocationRole::Notify
                | PluginInvocationRole::ReadOnlyEndpoint
        ) || (kind == PluginStateKind::Blob
            && (!matches!(inv_role, GuestRole::Task | GuestRole::Endpoint)
                || !matches!(
                    ctx_role,
                    PluginInvocationRole::Task | PluginInvocationRole::Endpoint
                )));
        if role_forbidden {
            return Err(api_err(
                ErrorCode::WrongContext,
                "state writes are forbidden in this role",
            ));
        }
        Ok(())
    }

    pub(super) fn state_put(
        &self,
        inv: &Invocation,
        kind: PluginStateKind,
        key: &str,
        value: &[u8],
        if_match: Option<&str>,
    ) -> Result<String, ApiError> {
        if matches!(
            inv.role,
            GuestRole::Lifecycle | GuestRole::Filter | GuestRole::Gate | GuestRole::Notify
        ) || (kind == PluginStateKind::Blob
            && !matches!(inv.role, GuestRole::Task | GuestRole::Endpoint))
        {
            return Err(api_err(
                ErrorCode::WrongContext,
                "state writes are forbidden in this role",
            ));
        }
        let ctx = self.lookup(inv)?;
        Self::check_state_write_role(inv.role, ctx.role, kind)?;
        ctx.deps.ensure_write_admitted()?;
        let authority = self.runtime_authority(&ctx)?;
        if !self.authorized(inv, kind.capability()) {
            return Err(api_err(ErrorCode::PermissionDenied, "permission denied"));
        }
        let expected = match if_match {
            Some(tag) => parse_etag(tag, true)?,
            None => ctx
                .deps
                .store
                .plugin_state_get(authority, kind, key)
                .map_err(map_store_error)?
                .map_or(0, |entry| entry.revision),
        };
        let entry = ctx
            .deps
            .store
            .plugin_state_put(authority, kind, key, value, expected)
            .map_err(map_store_error)?;
        Ok(entry.revision.to_string())
    }

    pub(super) fn state_delete(
        &self,
        inv: &Invocation,
        kind: PluginStateKind,
        key: &str,
        if_match: Option<&str>,
    ) -> Result<(), ApiError> {
        if matches!(
            inv.role,
            GuestRole::Lifecycle | GuestRole::Filter | GuestRole::Gate | GuestRole::Notify
        ) || (kind == PluginStateKind::Blob
            && !matches!(inv.role, GuestRole::Task | GuestRole::Endpoint))
        {
            return Err(api_err(
                ErrorCode::WrongContext,
                "state writes are forbidden in this role",
            ));
        }
        let ctx = self.lookup(inv)?;
        Self::check_state_write_role(inv.role, ctx.role, kind)?;
        ctx.deps.ensure_write_admitted()?;
        let authority = self.runtime_authority(&ctx)?;
        if !self.authorized(inv, kind.capability()) {
            return Err(api_err(ErrorCode::PermissionDenied, "permission denied"));
        }
        let expected = match if_match {
            Some(tag) => parse_etag(tag, false)?,
            None => {
                ctx.deps
                    .store
                    .plugin_state_get(authority, kind, key)
                    .map_err(map_store_error)?
                    .ok_or_else(|| api_err(ErrorCode::NotFound, "missing state entry"))?
                    .revision
            }
        };
        ctx.deps
            .store
            .plugin_state_delete(authority, kind, key, expected)
            .map_err(map_store_error)
    }

    pub(super) fn begin_lifecycle_invocation(
        &self,
        deps: HostDeps,
        inv: &Invocation,
    ) -> Result<Option<Box<dyn std::any::Any + Send + Sync>>, ApiError> {
        let config = deps
            .store
            .get_plugin_config(&inv.plugin_id)
            .map_err(map_store_error)?;
        let guard = self.register(
            inv.id().to_string(),
            ActiveInvocation {
                deps,
                auth: ActiveAuth::Lifecycle {
                    plugin_id: inv.plugin_id.clone(),
                    config,
                },
                subject: PluginSubject::Task {
                    plugin_id: inv.plugin_id.clone(),
                    task_id: "lifecycle".into(),
                },
                cause: PluginCommandCause::root(inv.cause_id.clone()),
                role: PluginInvocationRole::Lifecycle,
                manifest_http: std::sync::Arc::new(Vec::new()),
                max_response_bytes: None,
                max_io_ms: None,
                delivered_event_id: None,
            },
        );
        Ok(Some(Box::new(guard)))
    }
}
