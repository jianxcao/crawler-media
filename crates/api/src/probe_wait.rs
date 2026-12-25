//! Review N-1: a wash-cut arrival whose source cannot be probed waits a
//! bounded number of rounds (and at most 24 hours); then it is rejected and
//! the user is notified, so the slot never stays occupied forever.

use crate::ApiState;

const DEFAULT_MAX_ATTEMPTS: i64 = 6;
const MAX_WAIT_SECS: i64 = 24 * 60 * 60;

fn max_attempts(state: &ApiState) -> i64 {
    state
        .store
        .get_setting(crate::settings_keys::SUBSCRIBE_PROBE_WAIT_MAX_ATTEMPTS)
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_ATTEMPTS)
}

/// Record one more waiting round for each awaiting enclosure and return the
/// ones actually rejected after exhausting their wait. Contains only DB work;
/// the caller may hold its Subscribe decision guard.
pub(crate) fn exhausted_probe_waits<'a>(
    state: &ApiState,
    subscribe_id: domain::SubscribeId,
    awaiting: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<String> {
    let mut awaiting = awaiting.into_iter().peekable();
    if awaiting.peek().is_none() {
        return Vec::new();
    }
    let limit = max_attempts(state);
    let now = crate::job_loop::unix_now();
    let mut exhausted = Vec::new();
    for (enclosure, owner) in awaiting {
        let noted = state
            .store
            .note_probe_wait(subscribe_id, enclosure, owner, now);
        match noted {
            Ok(Some((attempts, since))) if attempts >= limit || now - since >= MAX_WAIT_SECS => {
                match state
                    .store
                    .settle_pending_collection(subscribe_id, enclosure, owner, true)
                {
                    Ok(true) => {
                        tracing::warn!(%subscribe_id, %enclosure, attempts, "源文件多次 probe 失败，放弃替换并标记为 rejected");
                        exhausted.push(enclosure.to_owned());
                    }
                    Ok(false) => {}
                    Err(error) => tracing::error!(%subscribe_id, %error, "结束 probe 等待失败"),
                }
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%subscribe_id, %error, "记录 probe 等待次数失败"),
        }
    }
    exhausted
}

/// Notify exhausted probe waits enriched with the owning user and media details.
pub(crate) fn notify_exhausted_probe_waits_for(
    state: &ApiState,
    subscribe_id: domain::SubscribeId,
    exhausted: &[String],
) {
    if exhausted.is_empty() {
        return;
    }
    let (owner_user_id, media_id, media_title) = match state.store.get_subscribe(subscribe_id) {
        Ok(Some(sub)) => {
            let title = state
                .store
                .get_media(sub.media_id)
                .ok()
                .flatten()
                .map(|m| m.title);
            (Some(sub.user_id), Some(sub.media_id), title)
        }
        _ => (None, None, None),
    };
    for enclosure in exhausted {
        state
            .notifications()
            .publish(crate::notifications::events::subscribe_probe_exhausted(
                enclosure,
                owner_user_id,
                media_id,
                media_title.as_deref(),
            ));
    }
}
