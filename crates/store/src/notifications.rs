//! Notification channels, user bindings, and delivery logs in `app.db`.

use domain::{
    CategorySubscription, NotificationBindingId, NotificationCategory, NotificationChannelId,
    NotificationChannelStatus, NotificationDeliveryId, NotificationDeliveryStatus,
    NotificationOwnerScope, UserId, redact_notification_text,
};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};

use crate::{Store, StoreError, maps, unix_now_ms};

const DEFAULT_DELIVERY_LOG_LIMIT: usize = 50;
const MAX_DELIVERY_LOG_LIMIT: usize = 200;

const CHANNEL_COLUMNS: &str = "id, kind, name, enabled, interactive_enabled, categories_json, \
    config_json, state_json, owner_scope, owner_user_id, status, last_error, revision, \
    created_at, updated_at";

const BINDING_COLUMNS: &str = "id, channel_id, user_id, platform_user_id, platform_chat_id, \
    platform_thread_id, display_name, receive_notifications, allow_interaction, created_at, \
    updated_at";

const DELIVERY_COLUMNS: &str = "id, event_id, channel_id, category, event_kind, title, status, \
    error_message, attempts, created_at, finished_at";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationChannelRecord {
    pub id: NotificationChannelId,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub interactive_enabled: bool,
    pub categories: CategorySubscription,
    pub config_json: String,
    pub state_json: String,
    pub owner_scope: NotificationOwnerScope,
    pub owner_user_id: Option<UserId>,
    pub status: NotificationChannelStatus,
    pub last_error: Option<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewNotificationChannel {
    pub id: Option<NotificationChannelId>,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub interactive_enabled: bool,
    pub categories: CategorySubscription,
    pub config_json: String,
    pub state_json: Option<String>,
    pub owner_scope: NotificationOwnerScope,
    pub owner_user_id: Option<UserId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateNotificationChannel {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub interactive_enabled: Option<bool>,
    pub categories: Option<CategorySubscription>,
    pub config_json: Option<String>,
    pub state_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationChannelPatchOutcome {
    Updated(Box<NotificationChannelRecord>),
    NotFound,
    RevisionConflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationBindingRecord {
    pub id: NotificationBindingId,
    pub channel_id: NotificationChannelId,
    pub user_id: UserId,
    pub platform_user_id: String,
    pub platform_chat_id: String,
    pub platform_thread_id: Option<String>,
    pub display_name: Option<String>,
    pub receive_notifications: bool,
    pub allow_interaction: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpsertNotificationBinding {
    pub channel_id: NotificationChannelId,
    pub user_id: UserId,
    pub platform_user_id: String,
    pub platform_chat_id: String,
    pub platform_thread_id: Option<String>,
    pub display_name: Option<String>,
    pub receive_notifications: bool,
    pub allow_interaction: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationDeliveryRecord {
    pub id: NotificationDeliveryId,
    pub event_id: String,
    pub channel_id: NotificationChannelId,
    pub category: NotificationCategory,
    pub event_kind: String,
    pub title: String,
    pub status: NotificationDeliveryStatus,
    pub error_message: Option<String>,
    pub attempts: i64,
    pub created_at: i64,
    pub finished_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewNotificationDelivery {
    pub event_id: String,
    pub channel_id: NotificationChannelId,
    pub category: NotificationCategory,
    pub event_kind: String,
    pub title: String,
    pub status: NotificationDeliveryStatus,
    pub error_message: Option<String>,
    pub attempts: i64,
    pub created_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryLogFilter {
    pub channel_id: Option<NotificationChannelId>,
    pub category: Option<NotificationCategory>,
    pub status: Option<NotificationDeliveryStatus>,
    pub limit: Option<usize>,
}

fn validate_json(raw: &str) -> Result<(), StoreError> {
    let _: serde_json::Value = serde_json::from_str(raw)?;
    Ok(())
}

fn map_channel(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationChannelRecord> {
    let categories_raw: String = row.get(5)?;
    let categories: CategorySubscription =
        serde_json::from_str(&categories_raw).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(err))
        })?;
    let owner_scope: String = row.get(8)?;
    let owner_user_id: Option<String> = row.get(9)?;
    let status: String = row.get(10)?;
    Ok(NotificationChannelRecord {
        id: maps::parse_id(row.get(0)?, 0)?,
        kind: row.get(1)?,
        name: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        interactive_enabled: row.get::<_, i64>(4)? != 0,
        categories,
        config_json: row.get(6)?,
        state_json: row.get(7)?,
        owner_scope: maps::parse_token(owner_scope, 8)?,
        owner_user_id: owner_user_id
            .map(|raw| maps::parse_id(raw, 9))
            .transpose()?,
        status: maps::parse_token(status, 10)?,
        last_error: row.get(11)?,
        revision: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
    })
}

fn map_binding(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationBindingRecord> {
    Ok(NotificationBindingRecord {
        id: maps::parse_id(row.get(0)?, 0)?,
        channel_id: maps::parse_id(row.get(1)?, 1)?,
        user_id: maps::parse_id(row.get(2)?, 2)?,
        platform_user_id: row.get(3)?,
        platform_chat_id: row.get(4)?,
        platform_thread_id: row.get(5)?,
        display_name: row.get(6)?,
        receive_notifications: row.get::<_, i64>(7)? != 0,
        allow_interaction: row.get::<_, i64>(8)? != 0,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn map_delivery(row: &rusqlite::Row<'_>) -> rusqlite::Result<NotificationDeliveryRecord> {
    let category: String = row.get(3)?;
    let status: String = row.get(6)?;
    Ok(NotificationDeliveryRecord {
        id: maps::parse_id(row.get(0)?, 0)?,
        event_id: row.get(1)?,
        channel_id: maps::parse_id(row.get(2)?, 2)?,
        category: maps::parse_token(category, 3)?,
        event_kind: row.get(4)?,
        title: row.get(5)?,
        status: maps::parse_token(status, 6)?,
        error_message: row.get(7)?,
        attempts: row.get(8)?,
        created_at: row.get(9)?,
        finished_at: row.get(10)?,
    })
}

fn get_channel_on(
    conn: &Connection,
    id: NotificationChannelId,
) -> Result<Option<NotificationChannelRecord>, StoreError> {
    let sql = format!("SELECT {CHANNEL_COLUMNS} FROM notification_channels WHERE id = ?1");
    conn.query_row(&sql, params![id.to_string()], map_channel)
        .optional()
        .map_err(Into::into)
}

impl Store {
    pub fn create_notification_channel(
        &self,
        input: &NewNotificationChannel,
    ) -> Result<NotificationChannelRecord, StoreError> {
        validate_json(&input.config_json)?;
        let state_json = input.state_json.as_deref().unwrap_or("{}");
        validate_json(state_json)?;
        let categories_json = serde_json::to_string(&input.categories)?;
        let id = input.id.unwrap_or_default();
        let now = unix_now_ms()?;
        let owner_user_id = input.owner_user_id.map(|uid| uid.to_string());

        self.with_app(|app| {
            app.app.execute(
                "INSERT INTO notification_channels(
                    id, kind, name, enabled, interactive_enabled, categories_json,
                    config_json, state_json, owner_scope, owner_user_id, status,
                    last_error, revision, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, 1, ?12, ?12)",
                params![
                    id.to_string(),
                    input.kind,
                    input.name,
                    i64::from(input.enabled),
                    i64::from(input.interactive_enabled),
                    categories_json,
                    input.config_json,
                    state_json,
                    input.owner_scope.as_str(),
                    owner_user_id,
                    NotificationChannelStatus::Active.as_str(),
                    now,
                ],
            )?;
            Ok(NotificationChannelRecord {
                id,
                kind: input.kind.clone(),
                name: input.name.clone(),
                enabled: input.enabled,
                interactive_enabled: input.interactive_enabled,
                categories: input.categories.clone(),
                config_json: input.config_json.clone(),
                state_json: state_json.to_string(),
                owner_scope: input.owner_scope,
                owner_user_id: input.owner_user_id,
                status: NotificationChannelStatus::Active,
                last_error: None,
                revision: 1,
                created_at: now,
                updated_at: now,
            })
        })
    }

    pub fn list_notification_channels(&self) -> Result<Vec<NotificationChannelRecord>, StoreError> {
        let sql = format!(
            "SELECT {CHANNEL_COLUMNS} FROM notification_channels ORDER BY created_at ASC, id ASC"
        );
        self.with_app_read(|app| {
            let mut stmt = app.app.prepare(&sql)?;
            let rows = stmt.query_map([], map_channel)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn get_notification_channel(
        &self,
        id: NotificationChannelId,
    ) -> Result<Option<NotificationChannelRecord>, StoreError> {
        self.with_app_read(|app| get_channel_on(app.app, id))
    }

    pub fn update_notification_channel(
        &self,
        id: NotificationChannelId,
        patch: &UpdateNotificationChannel,
    ) -> Result<Option<NotificationChannelRecord>, StoreError> {
        match self.update_notification_channel_inner(id, None, patch, false)? {
            NotificationChannelPatchOutcome::Updated(rec) => Ok(Some(*rec)),
            NotificationChannelPatchOutcome::NotFound
            | NotificationChannelPatchOutcome::RevisionConflict => Ok(None),
        }
    }

    pub fn update_notification_channel_cas(
        &self,
        id: NotificationChannelId,
        expected_revision: i64,
        patch: &UpdateNotificationChannel,
        reset_status: bool,
    ) -> Result<NotificationChannelPatchOutcome, StoreError> {
        self.update_notification_channel_inner(id, Some(expected_revision), patch, reset_status)
    }

    fn update_notification_channel_inner(
        &self,
        id: NotificationChannelId,
        expected_revision: Option<i64>,
        patch: &UpdateNotificationChannel,
        reset_status: bool,
    ) -> Result<NotificationChannelPatchOutcome, StoreError> {
        if let Some(config_json) = &patch.config_json {
            validate_json(config_json)?;
        }
        if let Some(state_json) = &patch.state_json {
            validate_json(state_json)?;
        }
        let categories_json_patch = patch
            .categories
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let now = unix_now_ms()?;

        self.with_app(|app| {
            let tx = crate::write_tx(app.app)?;
            let Some(mut current) = get_channel_on(&tx, id)? else {
                return Ok(NotificationChannelPatchOutcome::NotFound);
            };
            if let Some(expected) = expected_revision
                && current.revision != expected
            {
                return Ok(NotificationChannelPatchOutcome::RevisionConflict);
            }
            if let Some(name) = &patch.name {
                current.name = name.clone();
            }
            if let Some(enabled) = patch.enabled {
                current.enabled = enabled;
            }
            if let Some(interactive_enabled) = patch.interactive_enabled {
                current.interactive_enabled = interactive_enabled;
            }
            if let Some(categories) = &patch.categories {
                current.categories = categories.clone();
            }
            if let Some(config_json) = &patch.config_json {
                current.config_json = config_json.clone();
            }
            if let Some(state_json) = &patch.state_json {
                current.state_json = state_json.clone();
            }
            if reset_status {
                current.status = NotificationChannelStatus::Active;
                current.last_error = None;
            }
            let categories_json = match categories_json_patch {
                Some(raw) => raw,
                None => serde_json::to_string(&current.categories)?,
            };
            let next_revision = current.revision + 1;
            tx.execute(
                "UPDATE notification_channels
                 SET name = ?1, enabled = ?2, interactive_enabled = ?3, categories_json = ?4,
                     config_json = ?5, state_json = ?6, status = ?7, last_error = ?8,
                     revision = ?9, updated_at = ?10
                 WHERE id = ?11",
                params![
                    current.name,
                    i64::from(current.enabled),
                    i64::from(current.interactive_enabled),
                    categories_json,
                    current.config_json,
                    current.state_json,
                    current.status.as_str(),
                    current.last_error,
                    next_revision,
                    now,
                    id.to_string(),
                ],
            )?;
            tx.commit()?;
            current.revision = next_revision;
            current.updated_at = now;
            Ok(NotificationChannelPatchOutcome::Updated(Box::new(current)))
        })
    }

    pub fn update_notification_channel_state(
        &self,
        id: NotificationChannelId,
        state_json: &str,
    ) -> Result<bool, StoreError> {
        validate_json(state_json)?;
        let now = unix_now_ms()?;
        self.with_app(|app| {
            let changed = app.app.execute(
                "UPDATE notification_channels SET state_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![state_json, now, id.to_string()],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn update_notification_channel_state_for_revision(
        &self,
        id: NotificationChannelId,
        expected_revision: i64,
        state_json: &str,
    ) -> Result<bool, StoreError> {
        validate_json(state_json)?;
        let now = unix_now_ms()?;
        self.with_app(|app| {
            let changed = app.app.execute(
                "UPDATE notification_channels SET state_json = ?1, updated_at = ?2
                 WHERE id = ?3 AND revision = ?4",
                params![state_json, now, id.to_string(), expected_revision],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn set_notification_channel_status(
        &self,
        id: NotificationChannelId,
        status: NotificationChannelStatus,
        last_error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let redacted_error = last_error.map(redact_notification_text);
        let now = unix_now_ms()?;
        self.with_app(|app| {
            let changed = app.app.execute(
                "UPDATE notification_channels
                 SET status = ?1, last_error = ?2, updated_at = ?3
                 WHERE id = ?4",
                params![status.as_str(), redacted_error, now, id.to_string()],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn set_notification_channel_status_for_revision(
        &self,
        id: NotificationChannelId,
        expected_revision: i64,
        status: NotificationChannelStatus,
        last_error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let redacted_error = last_error.map(redact_notification_text);
        let now = unix_now_ms()?;
        self.with_app(|app| {
            let changed = app.app.execute(
                "UPDATE notification_channels
                 SET status = ?1, last_error = ?2, updated_at = ?3
                 WHERE id = ?4 AND revision = ?5",
                params![
                    status.as_str(),
                    redacted_error,
                    now,
                    id.to_string(),
                    expected_revision,
                ],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn delete_notification_channel(
        &self,
        id: NotificationChannelId,
    ) -> Result<bool, StoreError> {
        self.with_app(|app| {
            let changed = app.app.execute(
                "DELETE FROM notification_channels WHERE id = ?1",
                params![id.to_string()],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn upsert_notification_binding(
        &self,
        input: &UpsertNotificationBinding,
    ) -> Result<NotificationBindingRecord, StoreError> {
        let id = NotificationBindingId::new();
        let now = unix_now_ms()?;
        let sql = format!(
            "INSERT INTO notification_channel_bindings(
                id, channel_id, user_id, platform_user_id, platform_chat_id,
                platform_thread_id, display_name, receive_notifications,
                allow_interaction, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
            ON CONFLICT(channel_id, platform_user_id) DO UPDATE SET
                user_id = excluded.user_id,
                platform_chat_id = excluded.platform_chat_id,
                platform_thread_id = excluded.platform_thread_id,
                display_name = excluded.display_name,
                receive_notifications = excluded.receive_notifications,
                allow_interaction = excluded.allow_interaction,
                updated_at = excluded.updated_at
            RETURNING {BINDING_COLUMNS}"
        );
        self.with_app(|app| {
            app.app
                .query_row(
                    &sql,
                    params![
                        id.to_string(),
                        input.channel_id.to_string(),
                        input.user_id.to_string(),
                        input.platform_user_id,
                        input.platform_chat_id,
                        input.platform_thread_id,
                        input.display_name,
                        i64::from(input.receive_notifications),
                        i64::from(input.allow_interaction),
                        now,
                    ],
                    map_binding,
                )
                .map_err(Into::into)
        })
    }

    pub fn list_notification_bindings(
        &self,
        channel_id: NotificationChannelId,
    ) -> Result<Vec<NotificationBindingRecord>, StoreError> {
        let sql = format!(
            "SELECT {BINDING_COLUMNS} FROM notification_channel_bindings
             WHERE channel_id = ?1 ORDER BY created_at ASC, id ASC"
        );
        self.with_app_read(|app| {
            let mut stmt = app.app.prepare(&sql)?;
            let rows = stmt.query_map(params![channel_id.to_string()], map_binding)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn find_notification_binding_by_platform(
        &self,
        channel_id: NotificationChannelId,
        platform_user_id: &str,
    ) -> Result<Option<NotificationBindingRecord>, StoreError> {
        let sql = format!(
            "SELECT {BINDING_COLUMNS} FROM notification_channel_bindings
             WHERE channel_id = ?1 AND platform_user_id = ?2"
        );
        self.with_app_read(|app| {
            app.app
                .query_row(
                    &sql,
                    params![channel_id.to_string(), platform_user_id],
                    map_binding,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn list_notification_bindings_for_user(
        &self,
        user_id: UserId,
    ) -> Result<Vec<NotificationBindingRecord>, StoreError> {
        let sql = format!(
            "SELECT {BINDING_COLUMNS} FROM notification_channel_bindings
             WHERE user_id = ?1 ORDER BY created_at ASC, id ASC"
        );
        self.with_app_read(|app| {
            let mut stmt = app.app.prepare(&sql)?;
            let rows = stmt.query_map(params![user_id.to_string()], map_binding)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn delete_notification_binding(
        &self,
        channel_id: NotificationChannelId,
        binding_id: NotificationBindingId,
    ) -> Result<bool, StoreError> {
        self.with_app(|app| {
            let changed = app.app.execute(
                "DELETE FROM notification_channel_bindings WHERE channel_id = ?1 AND id = ?2",
                params![channel_id.to_string(), binding_id.to_string()],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn record_notification_delivery(
        &self,
        entry: &NewNotificationDelivery,
    ) -> Result<NotificationDeliveryRecord, StoreError> {
        let id = NotificationDeliveryId::new();
        let now = unix_now_ms()?;
        let created_at = entry.created_at.unwrap_or(now);
        let finished_at = entry.finished_at.unwrap_or(created_at);
        let title = redact_notification_text(&entry.title);
        let error_message = entry.error_message.as_deref().map(redact_notification_text);

        self.with_app(|app| {
            app.app.execute(
                "INSERT INTO notification_delivery_logs(
                    id, event_id, channel_id, category, event_kind, title,
                    status, error_message, attempts, created_at, finished_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id.to_string(),
                    entry.event_id,
                    entry.channel_id.to_string(),
                    entry.category.as_str(),
                    entry.event_kind,
                    title,
                    entry.status.as_str(),
                    error_message,
                    entry.attempts,
                    created_at,
                    finished_at,
                ],
            )?;
            Ok(NotificationDeliveryRecord {
                id,
                event_id: entry.event_id.clone(),
                channel_id: entry.channel_id,
                category: entry.category,
                event_kind: entry.event_kind.clone(),
                title,
                status: entry.status,
                error_message,
                attempts: entry.attempts,
                created_at,
                finished_at,
            })
        })
    }

    pub fn list_notification_deliveries(
        &self,
        filter: &DeliveryLogFilter,
    ) -> Result<Vec<NotificationDeliveryRecord>, StoreError> {
        let mut clauses: Vec<&'static str> = Vec::new();
        let mut values: Vec<Value> = Vec::new();

        if let Some(channel_id) = filter.channel_id {
            clauses.push("channel_id = ?");
            values.push(Value::Text(channel_id.to_string()));
        }
        if let Some(category) = filter.category {
            clauses.push("category = ?");
            values.push(Value::Text(category.as_str().to_string()));
        }
        if let Some(status) = filter.status {
            clauses.push("status = ?");
            values.push(Value::Text(status.as_str().to_string()));
        }
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_DELIVERY_LOG_LIMIT)
            .clamp(1, MAX_DELIVERY_LOG_LIMIT);
        values.push(Value::Integer(limit as i64));

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT {DELIVERY_COLUMNS} FROM notification_delivery_logs
             {where_sql}
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?"
        );
        self.with_app_read(|app| {
            let mut stmt = app.app.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(values), map_delivery)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
        })
    }

    pub fn prune_notification_deliveries(
        &self,
        cutoff_ms: i64,
        max_rows: usize,
    ) -> Result<usize, StoreError> {
        self.with_app(|app| {
            let tx = crate::write_tx(app.app)?;
            let by_age = tx.execute(
                "DELETE FROM notification_delivery_logs WHERE created_at < ?1",
                params![cutoff_ms],
            )?;
            let by_count = if max_rows == 0 {
                tx.execute("DELETE FROM notification_delivery_logs", [])?
            } else {
                tx.execute(
                    "DELETE FROM notification_delivery_logs
                     WHERE id NOT IN (
                         SELECT id FROM notification_delivery_logs
                         ORDER BY created_at DESC, rowid DESC
                         LIMIT ?1
                     )",
                    params![max_rows as i64],
                )?
            };
            tx.commit()?;
            Ok(by_age + by_count)
        })
    }
}
