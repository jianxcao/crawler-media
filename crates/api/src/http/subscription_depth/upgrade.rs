use super::*;
use crate::http::subscriptions::{resolve_subscribe, resolve_subscribe_on};

pub(crate) async fn run_upgrade(
    State(state): State<ApiState>,
    axum::Extension(user_id): axum::Extension<domain::UserId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let reactivated_id = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let reactivated_slot = reactivated_id.clone();
    let blocking = state.clone();
    let worker_state = state.clone();
    let response = crate::http::subscriptions::guarded_blocking(&blocking, move || {
        upgrade_blocking(worker_state, user_id, id, body, &reactivated_slot)
    })
    .await;
    let reactivated = *reactivated_id.lock();
    if let Some(sub_id) = reactivated {
        crate::http::subscriptions::finish_reactivated_subscribe(&state, sub_id).await;
    }
    response
}

struct Snapshot {
    subscribe: Subscribe,
    media: domain::Media,
    facts: domain::SubscribeFacts,
    pending: Vec<(i32, crate::store::PendingDownload)>,
    history: std::collections::HashMap<(Option<u32>, Option<u32>), crate::store::WantedHistory>,
    target_score: i32,
    target_label: String,
    reactivated: bool,
}

fn capture(
    state: &ApiState,
    id: &str,
    user: domain::UserId,
    body: axum::body::Bytes,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Result<Snapshot, Response> {
    crate::http::store_wait::with_foreground_store(state, |store| {
        state.require_writable()?;
        state.require_write_admitted()?;
        let (mut subscribe, media) = resolve_subscribe_on(store, id, user)?;
        let (input, has_body): (RunUpgradeInput, bool) =
            if body.is_empty() || body.as_ref() == b"null" {
                (RunUpgradeInput::default(), false)
            } else {
                (
                    serde_json::from_slice(&body).map_err(|error| {
                        err(
                            StatusCode::BAD_REQUEST,
                            "subscription.invalid",
                            &error.to_string(),
                        )
                    })?,
                    true,
                )
            };
        let mut dirty = false;
        if let Some(raw_filter_id) = input.filter_id {
            let filter = raw_filter_id
                .trim()
                .parse::<domain::FilterId>()
                .map_err(|_| {
                    err(
                        StatusCode::BAD_REQUEST,
                        "subscription.invalid",
                        "filter_id 无效",
                    )
                })?;
            if store.get_filter(filter).map_err(store_error)?.is_none() {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "subscription.invalid",
                    "引用的规则组不存在",
                ));
            }
            subscribe.wash_cut_filter_id = Some(filter);
            dirty = true;
        }
        if has_body && input.wash_cut.unwrap_or(true) && !subscribe.wash_cut {
            subscribe.wash_cut = true;
            dirty = true;
        }
        let mut reactivated = false;
        if subscribe.tracking_state == crate::completion::COMPLETED && subscribe.wash_cut {
            subscribe.tracking_state = "active".into();
            dirty = true;
            reactivated = true;
        }
        if dirty {
            store.update_subscribe(&subscribe).map_err(store_error)?;
            if reactivated {
                *reactivated_slot.lock() = Some(subscribe.id);
            }
        }
        let (target_score, target_label) = wash_target(store, &subscribe);
        Ok(Snapshot {
            facts: store
                .load_subscribe_facts(subscribe.id)
                .map_err(store_error)?,
            pending: store.load_pending(subscribe.id).map_err(store_error)?,
            history: store
                .load_wanted_history(subscribe.id)
                .map_err(store_error)?,
            subscribe,
            media,
            target_score,
            target_label,
            reactivated,
        })
    })?
}

fn upgrade_blocking(
    state: ApiState,
    user: domain::UserId,
    id: String,
    body: axum::body::Bytes,
    reactivated_slot: &parking_lot::Mutex<Option<domain::SubscribeId>>,
) -> Response {
    let (initial, _) = match resolve_subscribe(&state, &id, user) {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let guard = state.subscribe_guard(initial.id);
    let Some(_lease) = guard.try_lock_for(crate::http::store_wait::STORE_WRITE_WAIT) else {
        return crate::http::store_wait::busy_response();
    };
    if state.subscribe_is_deleting(initial.id) {
        return err(
            StatusCode::CONFLICT,
            "subscription.deleting",
            "订阅正在删除，无法修改",
        );
    }
    let snapshot = match capture(&state, &id, user, body, reactivated_slot) {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let evaluation = evaluate(&snapshot);
    if evaluation.counts["upgradable"].as_i64().unwrap_or(0) > 0
        || evaluation.counts["missing"].as_i64().unwrap_or(0) > 0
    {
        let queue = match state.jobs.acquire() {
            Ok(queue) => queue,
            Err(error) => return crate::http::jobs::jobs_acquire_response(error),
        };
        if let Err(response) = state
            .require_writable()
            .and_then(|_| state.require_write_admitted())
        {
            return response;
        }
        let seed_res = if snapshot.reactivated {
            crate::jobs_api::enable_and_seed_subscribe_search(
                &queue,
                &snapshot.subscribe,
                Some(&snapshot.media.title),
            )
        } else {
            crate::jobs_api::seed_subscribe_search(
                &queue,
                snapshot.subscribe.id,
                Some(&snapshot.media.title),
            )
        };
        if let Err(error) = seed_res {
            tracing::error!(%error, subscribe_id=%snapshot.subscribe.id, "Subscribe upgrade queue failed");
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "job.seed_failed",
                &error.to_string(),
            );
        }
    }
    tracing::info!(subscribe_id=%snapshot.subscribe.id, units=evaluation.units.len(), "Subscribe upgrade evaluation completed");
    ok(json!({"summary":evaluation.summary, "target_label":snapshot.target_label,
        "filter_id":snapshot.subscribe.wash_cut_filter_id.or(Some(snapshot.subscribe.filter_id)).map(|id| id.to_string()),
        "counts":evaluation.counts, "units":evaluation.units})).into_response()
}

struct Evaluation {
    summary: String,
    counts: Value,
    units: Vec<Value>,
}

fn evaluate(snapshot: &Snapshot) -> Evaluation {
    let Snapshot {
        subscribe,
        media,
        facts,
        pending,
        history,
        target_score,
        target_label,
        reactivated: _,
    } = snapshot;
    let mut units: Vec<Value> = Vec::new();
    let mut counts: std::collections::HashMap<&str, i64> = [
        ("upgradable", 0),
        ("at_cutoff", 0),
        ("in_flight", 0),
        ("not_comparable", 0),
        ("missing", 0),
    ]
    .into_iter()
    .collect();
    let requested = crate::open_coverage::units(&subscribe, &media, &facts, &pending, &history, []);
    let pending_index = super::wanted::PendingUnitIndex::new(&pending, &requested);
    for (season, episode) in requested {
        let fact = facts.get(season, episode);
        let in_flight = pending_index.get((season, episode), &pending).is_some();
        let state = unit_wash_state(subscribe, fact, in_flight, *target_score);
        *counts.entry(state).or_insert(0) += 1;
        units.push(json!({
            "season_number": season.unwrap_or(0) as i64,
            "episode_number": episode.unwrap_or(0) as i64,
            "state": state,
            "current_label": null,
            "target_label": if target_label.is_empty() { Value::Null } else { json!(target_label) },
        }));
    }
    let summary = upgrade_summary(&counts, &target_label, subscribe.wash_cut);
    let counts = json!({
        "upgradable": counts["upgradable"],
        "at_cutoff": counts["at_cutoff"],
        "in_flight": counts["in_flight"],
        "not_comparable": counts["not_comparable"],
        "missing": counts["missing"],
    });
    Evaluation {
        summary,
        counts,
        units,
    }
}

fn store_error(error: crate::store::StoreError) -> Response {
    tracing::error!(%error, "Subscribe upgrade capture failed");
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store.error",
        &error.to_string(),
    )
}
