use domain::{
    CategorySubscription, NotificationCategory, NotificationChannelStatus,
    NotificationDeliveryStatus, NotificationOwnerScope, User, UserId, UserRole,
};
use rusqlite::Connection;
use store::{
    DeliveryLogFilter, NewNotificationChannel, NewNotificationDelivery, Store, StoreError,
    UpdateNotificationChannel, UpsertNotificationBinding,
};

fn seed_user(store: &Store, login: &str, role: UserRole) -> User {
    let user = User {
        id: UserId::new(),
        login: login.to_string(),
        enabled: true,
        role,
    };
    store
        .insert_user_with_password(&user, "StrongTestPass!123")
        .unwrap();
    user
}

fn new_channel(name: &str, kind: &str) -> NewNotificationChannel {
    NewNotificationChannel {
        id: None,
        kind: kind.to_string(),
        name: name.to_string(),
        enabled: true,
        interactive_enabled: true,
        categories: CategorySubscription::default_subscription(),
        config_json: r#"{"bot_token":"123:SECRET"}"#.to_string(),
        state_json: None,
        owner_scope: NotificationOwnerScope::Global,
        owner_user_id: None,
    }
}

fn seed_channel_dependents(
    store: &Store,
    channel_id: domain::NotificationChannelId,
    user_id: UserId,
) {
    store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id,
            user_id,
            platform_user_id: "tg-u1".to_string(),
            platform_chat_id: "tg-c1".to_string(),
            platform_thread_id: None,
            display_name: Some("Admin".to_string()),
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();
    store
        .record_notification_delivery(&NewNotificationDelivery {
            event_id: "evt-cascade".to_string(),
            channel_id,
            category: NotificationCategory::Other,
            event_kind: "other.system".to_string(),
            title: "Test".to_string(),
            status: NotificationDeliveryStatus::Delivered,
            error_message: None,
            attempts: 1,
            created_at: None,
            finished_at: None,
        })
        .unwrap();
}

#[test]
fn notification_channel_crud_updates_revision_state_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let admin = seed_user(&store, "notify-admin", UserRole::Admin);

    let created = store
        .create_notification_channel(&new_channel("Main Telegram", "telegram"))
        .unwrap();
    assert_eq!(created.revision, 1);
    assert_eq!(created.status, NotificationChannelStatus::Active);
    assert_eq!(created.state_json, "{}");
    assert_eq!(created.last_error, None);
    assert_eq!(created.owner_scope, NotificationOwnerScope::Global);
    assert_eq!(created.owner_user_id, None);
    assert!(created.enabled && created.interactive_enabled);
    assert_eq!(
        store.get_notification_channel(created.id).unwrap(),
        Some(created.clone())
    );
    assert_eq!(store.list_notification_channels().unwrap().len(), 1);

    let updated = store
        .update_notification_channel(
            created.id,
            &UpdateNotificationChannel {
                name: Some("Updated Telegram".to_string()),
                enabled: Some(false),
                interactive_enabled: None,
                categories: Some(CategorySubscription {
                    categories: vec![NotificationCategory::Subscribe, NotificationCategory::Other],
                    plugin_ids: Some(vec!["cm.checkin".to_string()]),
                }),
                config_json: Some(r#"{"bot_token":"456:NEW"}"#.to_string()),
                state_json: None,
            },
        )
        .unwrap()
        .expect("updated channel should exist");
    assert_eq!(updated.revision, 2);
    assert_eq!(updated.name, "Updated Telegram");
    assert!(!updated.enabled && updated.interactive_enabled);
    assert_eq!(
        updated.categories.categories,
        vec![NotificationCategory::Subscribe, NotificationCategory::Other]
    );
    assert_eq!(
        updated.categories.plugin_ids,
        Some(vec!["cm.checkin".to_string()])
    );
    assert_eq!(updated.config_json, r#"{"bot_token":"456:NEW"}"#);
    assert!(updated.updated_at >= created.updated_at);

    // State update must not bump revision.
    assert!(
        store
            .update_notification_channel_state(created.id, r#"{"update_offset":42}"#)
            .unwrap()
    );
    let after_state = store.get_notification_channel(created.id).unwrap().unwrap();
    assert_eq!(after_state.revision, 2);
    assert_eq!(after_state.state_json, r#"{"update_offset":42}"#);

    // Status update redacts secret-bearing error messages.
    assert!(
        store
            .set_notification_channel_status(
                created.id,
                NotificationChannelStatus::Stale,
                Some("GET https://api.telegram.org/bot12345:AASECRET/getMe failed Bearer tok_999"),
            )
            .unwrap()
    );
    let after_status = store.get_notification_channel(created.id).unwrap().unwrap();
    assert_eq!(after_status.status, NotificationChannelStatus::Stale);
    let err_msg = after_status.last_error.expect("last_error should be set");
    assert!(!err_msg.contains("12345:AASECRET") && !err_msg.contains("tok_999"));
    assert!(err_msg.contains("[REDACTED]"));

    seed_channel_dependents(&store, created.id, admin.id);
    assert!(store.delete_notification_channel(created.id).unwrap());
    assert!(!store.delete_notification_channel(created.id).unwrap());
    assert!(
        store
            .get_notification_channel(created.id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .list_notification_bindings(created.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .list_notification_deliveries(&DeliveryLogFilter {
                channel_id: Some(created.id),
                ..Default::default()
            })
            .unwrap()
            .is_empty()
    );
}

#[test]
fn notification_binding_enforces_unique_platform_user_and_cascades_on_user_delete() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let admin = seed_user(&store, "bind-admin", UserRole::Admin);
    let member = seed_user(&store, "bind-member", UserRole::Member);

    let ch = store
        .create_notification_channel(&new_channel("WeCom Bot", "wecom_bot"))
        .unwrap();

    let first = store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id: ch.id,
            user_id: admin.id,
            platform_user_id: "plat-1".to_string(),
            platform_chat_id: "chat-1".to_string(),
            platform_thread_id: Some("thread-1".to_string()),
            display_name: Some("First Name".to_string()),
            receive_notifications: true,
            allow_interaction: true,
        })
        .unwrap();

    // Same (channel_id, platform_user_id) updates in place instead of inserting a duplicate.
    let updated = store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id: ch.id,
            user_id: member.id,
            platform_user_id: "plat-1".to_string(),
            platform_chat_id: "chat-2".to_string(),
            platform_thread_id: None,
            display_name: Some("Updated Name".to_string()),
            receive_notifications: false,
            allow_interaction: true,
        })
        .unwrap();
    assert_eq!(updated.id, first.id);
    assert_eq!(updated.user_id, member.id);
    assert_eq!(updated.platform_chat_id, "chat-2");
    assert_eq!(updated.platform_thread_id, None);
    assert_eq!(updated.display_name.as_deref(), Some("Updated Name"));
    assert!(!updated.receive_notifications);
    assert!(updated.allow_interaction);

    assert_eq!(store.list_notification_bindings(ch.id).unwrap().len(), 1);
    assert!(
        store
            .list_notification_bindings_for_user(admin.id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .list_notification_bindings_for_user(member.id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .find_notification_binding_by_platform(ch.id, "plat-1")
            .unwrap()
            .unwrap()
            .id,
        first.id
    );

    // Deleting the bound user cascades to remove their binding row.
    assert!(store.delete_user(member.id).unwrap());
    assert!(
        store
            .find_notification_binding_by_platform(ch.id, "plat-1")
            .unwrap()
            .is_none()
    );
    assert!(store.list_notification_bindings(ch.id).unwrap().is_empty());

    // Explicit delete returns true once, then false.
    let extra = store
        .upsert_notification_binding(&UpsertNotificationBinding {
            channel_id: ch.id,
            user_id: admin.id,
            platform_user_id: "plat-2".to_string(),
            platform_chat_id: "chat-2".to_string(),
            platform_thread_id: None,
            display_name: None,
            receive_notifications: true,
            allow_interaction: false,
        })
        .unwrap();
    assert!(store.delete_notification_binding(ch.id, extra.id).unwrap());
    assert!(!store.delete_notification_binding(ch.id, extra.id).unwrap());
}

#[test]
fn notification_delivery_logs_filter_and_prune_by_age_and_count() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let ch_a = store
        .create_notification_channel(&new_channel("Channel A", "notify"))
        .unwrap();
    let ch_b = store
        .create_notification_channel(&new_channel("Channel B", "telegram"))
        .unwrap();

    let entries = [
        (
            ch_a.id,
            NotificationCategory::Subscribe,
            "subscribe.completed",
            NotificationDeliveryStatus::Delivered,
            Some("token=secret_title_1"),
            None,
            1_000,
        ),
        (
            ch_a.id,
            NotificationCategory::Plugin,
            "plugin.message",
            NotificationDeliveryStatus::Failed,
            Some("Plugin Alert"),
            Some("Authorization: Bearer raw_bearer_secret"),
            2_000,
        ),
        (
            ch_b.id,
            NotificationCategory::Other,
            "other.system",
            NotificationDeliveryStatus::Unknown,
            Some("Timeout Event"),
            Some("timeout"),
            3_000,
        ),
        (
            ch_b.id,
            NotificationCategory::Other,
            "other.system",
            NotificationDeliveryStatus::Delivered,
            Some("Newest Event"),
            None,
            4_000,
        ),
    ];

    for (i, (channel_id, category, kind, status, title, err, ts)) in entries.into_iter().enumerate()
    {
        store
            .record_notification_delivery(&NewNotificationDelivery {
                event_id: format!("evt-{i}"),
                channel_id,
                category,
                event_kind: kind.to_string(),
                title: title.unwrap().to_string(),
                status,
                error_message: err.map(ToString::to_string),
                attempts: 1,
                created_at: Some(ts),
                finished_at: Some(ts + 10),
            })
            .unwrap();
    }

    let all = store
        .list_notification_deliveries(&DeliveryLogFilter::default())
        .unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all[0].event_id, "evt-3");
    assert_eq!(all[3].event_id, "evt-0");
    assert!(!all[3].title.contains("secret_title_1"));
    assert!(all[3].title.contains("[REDACTED]"));
    assert!(
        !all[2]
            .error_message
            .as_deref()
            .unwrap()
            .contains("raw_bearer_secret")
    );

    let ch_a_plugin_failed = store
        .list_notification_deliveries(&DeliveryLogFilter {
            channel_id: Some(ch_a.id),
            category: Some(NotificationCategory::Plugin),
            status: Some(NotificationDeliveryStatus::Failed),
            limit: Some(10),
        })
        .unwrap();
    assert_eq!(ch_a_plugin_failed.len(), 1);
    assert_eq!(ch_a_plugin_failed[0].event_id, "evt-1");

    // Prune older than 2_000 deletes evt-0, then max_rows=2 deletes evt-1 keeping evt-3, evt-2.
    let pruned = store.prune_notification_deliveries(2_000, 2).unwrap();
    assert_eq!(pruned, 2);

    let remaining = store
        .list_notification_deliveries(&DeliveryLogFilter::default())
        .unwrap();
    let ids: Vec<&str> = remaining.iter().map(|r| r.event_id.as_str()).collect();
    assert_eq!(ids, vec!["evt-3", "evt-2"]);
}

#[test]
fn app_db_rejects_old_user_version_layout() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());

    let app_path = dir.path().join("app.db");
    let conn = Connection::open(&app_path).unwrap();
    conn.pragma_update(None, "user_version", 1_i64).unwrap();
    drop(conn);

    let err = Store::open(dir.path()).expect_err("app.db with user_version = 1 must be rejected");
    match err {
        StoreError::LayoutMismatch(msg) => {
            assert!(msg.contains("app"), "missing db name: {msg}");
            assert!(
                msg.contains("user_version 2"),
                "missing expected version: {msg}"
            );
        }
        other => panic!("expected StoreError::LayoutMismatch, got {other:?}"),
    }
}

#[test]
fn update_notification_channel_cas_enforces_revision_and_resets_status_atomically() {
    use store::NotificationChannelPatchOutcome;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let ch = store
        .create_notification_channel(&new_channel("CAS Test", "telegram"))
        .unwrap();
    store
        .set_notification_channel_status(
            ch.id,
            NotificationChannelStatus::Stale,
            Some("auth failed"),
        )
        .unwrap();

    let conflict = store
        .update_notification_channel_cas(
            ch.id,
            ch.revision + 1,
            &UpdateNotificationChannel {
                name: Some("Wrong Rev".to_string()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    assert_eq!(conflict, NotificationChannelPatchOutcome::RevisionConflict);

    let updated = store
        .update_notification_channel_cas(
            ch.id,
            ch.revision,
            &UpdateNotificationChannel {
                config_json: Some(r#"{"bot_token":"789:FRESH"}"#.to_string()),
                state_json: Some("{}".to_string()),
                ..Default::default()
            },
            true,
        )
        .unwrap();
    let NotificationChannelPatchOutcome::Updated(rec) = updated else {
        panic!("expected Updated, got {updated:?}");
    };
    assert_eq!(rec.revision, ch.revision + 1);
    assert_eq!(rec.status, NotificationChannelStatus::Active);
    assert_eq!(rec.last_error, None);
    assert_eq!(rec.state_json, "{}");
    assert_eq!(rec.config_json, r#"{"bot_token":"789:FRESH"}"#);
}

#[test]
fn revision_fenced_state_and_status_updates_reject_stale_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let ch = store
        .create_notification_channel(&new_channel("Fenced", "telegram"))
        .unwrap();
    assert_eq!(ch.revision, 1);

    // Matching revision succeeds and preserves revision number.
    assert!(
        store
            .update_notification_channel_state_for_revision(
                ch.id,
                ch.revision,
                r#"{"update_offset":10}"#,
            )
            .unwrap()
    );
    assert!(
        store
            .set_notification_channel_status_for_revision(
                ch.id,
                ch.revision,
                NotificationChannelStatus::Error,
                Some("temp error Bearer secret_tok"),
            )
            .unwrap()
    );
    let rev1 = store.get_notification_channel(ch.id).unwrap().unwrap();
    assert_eq!(rev1.revision, 1);
    assert_eq!(rev1.state_json, r#"{"update_offset":10}"#);
    assert_eq!(rev1.status, NotificationChannelStatus::Error);
    assert!(
        rev1.last_error
            .as_deref()
            .is_some_and(|e| e.contains("[REDACTED]") && !e.contains("secret_tok"))
    );

    // Bump revision to 2 with fresh state and Active status.
    let bumped = store
        .update_notification_channel_cas(
            ch.id,
            ch.revision,
            &UpdateNotificationChannel {
                config_json: Some(r#"{"bot_token":"new:TOKEN"}"#.to_string()),
                state_json: Some("{}".to_string()),
                ..Default::default()
            },
            true,
        )
        .unwrap();
    let store::NotificationChannelPatchOutcome::Updated(rev2) = bumped else {
        panic!("expected Updated, got {bumped:?}");
    };
    assert_eq!(rev2.revision, 2);

    // Stale revision 1 must return Ok(false) and leave revision 2 untouched.
    assert!(
        !store
            .update_notification_channel_state_for_revision(ch.id, 1, r#"{"update_offset":999}"#,)
            .unwrap()
    );
    assert!(
        !store
            .set_notification_channel_status_for_revision(
                ch.id,
                1,
                NotificationChannelStatus::Stale,
                Some("stale error"),
            )
            .unwrap()
    );

    let after = store.get_notification_channel(ch.id).unwrap().unwrap();
    assert_eq!(after.revision, 2);
    assert_eq!(after.state_json, "{}");
    assert_eq!(after.status, NotificationChannelStatus::Active);
    assert_eq!(after.last_error, None);
}
