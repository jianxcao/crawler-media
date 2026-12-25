//! Jobs read endpoints: defs with schedule, live/last children.
//!
//! Split out of `http::jobs` (the write/queue side) to keep both files well
//! under the 800-line limit: this module only renders snapshots, it never
//! mutates the queue.

mod titles;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use domain::JobDefId;
use domain::UserId;
use jobs::JobKind;
use serde::Deserialize;
use serde_json::{Value, json};
use std::str::FromStr;

use super::jobs::{JOBS_READ_DEADLINE, jobs_budget_response, jobs_read_error, with_bounded_store};
use crate::http::{err, ok, ok_list};
use crate::maintenance::MaintenancePolicy;
use crate::management::ApiState;

fn job_friendly_name(name: &str, meta: &titles::DefDisplayMeta) -> String {
    if let Some(plugin_name) = meta.plugin_name.as_deref() {
        if meta.plugin_task_count > 1
            && let Some(task_id) = meta.task_id.as_deref()
        {
            return format!("{plugin_name} · {task_id}");
        }
        return plugin_name.to_string();
    }
    if name.starts_with("search ") || name.starts_with("catalog ") {
        if let Some(title) = meta.media_title.as_deref() {
            if name.starts_with("search ") {
                format!("自动搜索《{title}》")
            } else {
                format!("刷新元数据《{title}》")
            }
        } else {
            name.to_string()
        }
    } else {
        match name {
            "RSS" => "站点 RSS 增量抓取".into(),
            "Transfer" => "媒体文件入库整理".into(),
            "Watch intake" => "监控目录变动吸纳入库".into(),
            "Scrape" => "元数据与封面刮削".into(),
            _ => name.to_string(),
        }
    }
}

fn job_last_status<'a>(
    live: Option<&'a jobs::Job>,
    last: Option<&'a jobs::Job>,
) -> Option<&'a str> {
    match (live, last) {
        (Some(l), _) if l.status == jobs::JobStatus::Running || l.run_after == 0 => {
            Some(l.status.as_str())
        }
        (_, Some(r)) => Some(r.status.as_str()),
        (Some(l), None) => Some(l.status.as_str()),
        (None, None) => None,
    }
}

/// 维护 def 的策略摘要（typed，供前端参数抽屉直接渲染）。
///
/// 非维护 def 返回 `None`，调用方不写该键——既有消费方看到的 DTO 不变。
fn maintenance_summary(def: &jobs::JobDef) -> Option<Value> {
    if !def.kind.is_maintenance() {
        return None;
    }
    let summary = match MaintenancePolicy::parse(def.kind, &def.payload) {
        Ok(MaintenancePolicy::Database(policy)) => json!({
            "kind": def.kind.as_str(),
            "version": policy.version,
            "vacuum_enabled": policy.vacuum_enabled,
        }),
        Ok(MaintenancePolicy::Jobs(policy)) => json!({
            "kind": def.kind.as_str(),
            "version": policy.version,
            "retention_days": policy.retention_days,
            "dry_run": policy.dry_run,
        }),
        Ok(MaintenancePolicy::PlaybackHistory(policy)) => json!({
            "kind": def.kind.as_str(),
            "version": policy.version,
            "retention_days": policy.retention_days,
            "dry_run": policy.dry_run,
        }),
        Ok(MaintenancePolicy::DataRetention(policy)) => json!({
            "kind": def.kind.as_str(),
            "version": policy.version,
            "dry_run": policy.dry_run,
            "qoe_days": policy.qoe_days,
            "transient_cache_days": policy.transient_cache_days,
            "probe_days": policy.probe_days,
            "operations_days": policy.operations_days,
        }),
        Err(message) => {
            // payload 坏了要显式暴露，不能假装是默认策略。
            tracing::error!(
                job_def_id = %def.id,
                kind = def.kind.as_str(),
                %message,
                "维护 def 的 payload 无法解析"
            );
            json!({
                "kind": def.kind.as_str(),
                "invalid": true,
                "error": message,
            })
        }
    };
    Some(summary)
}

/// 最近一次维护运行报告（读 `job.progress` 的原始 JSON 字符串）。
///
/// 报告可能由终态 job 或仍在运行的 job 写入；优先取最近一次终态。
fn maintenance_report(live: Option<&jobs::Job>, last: Option<&jobs::Job>) -> Option<String> {
    last.and_then(|job| job.progress.clone())
        .or_else(|| live.and_then(|job| job.progress.clone()))
}

/// 纯渲染：调用方在锁外传入预先取好的展示元数据（媒体名 / 插件名）。
fn def_json(
    def: &jobs::JobDef,
    live: Option<&jobs::Job>,
    last: Option<&jobs::Job>,
    meta: &titles::DefDisplayMeta,
    admin: bool,
) -> Value {
    let payload_val: Value = serde_json::from_str(&def.payload).unwrap_or_else(|_| json!({}));
    let friendly_name = job_friendly_name(&def.name, meta);
    let last_error = last
        .and_then(|job| job.error.as_deref())
        .or_else(|| live.and_then(|job| job.error.as_deref()))
        .map(|e| {
            if admin {
                hooks::sanitize_reason(e)
            } else {
                hooks::redact_urls(e)
            }
        });

    let mut rendered = json!({
        "id": def.id.to_string(),
        "kind": def.kind.as_str(),
        "scope_key": def.scope.to_string(),
        "name": def.name,
        "friendly_name": friendly_name,
        "enabled": def.enabled,
        "schedule": match def.schedule {
            Some(jobs::Schedule::Interval { secs }) => json!({ "interval_secs": secs }),
            None => Value::Null,
        },
        "payload": payload_val,
        "concurrency_key": def.concurrency_key,
        "last_status": job_last_status(live, last),
        "last_finished_at": last.and_then(|job| job.finished_at).or_else(|| live.and_then(|job| job.finished_at)),
        "last_error": last_error,
        "next_run_after": if !def.enabled {
            Value::Null
        } else {
            live.map(|job| json!(job.run_after)).unwrap_or_else(|| {
                last.and_then(|job| job.finished_at)
                    .and_then(|finished| def.schedule.as_ref().map(|s| json!(s.next_after(finished))))
                    .unwrap_or(Value::Null)
            })
        },
    });
    // 维护 def 才附加 typed 摘要 / 最近报告 / 修改令牌；其他 def 的既有字段不变。
    if let Some(object) = rendered.as_object_mut() {
        if let Some(summary) = maintenance_summary(def) {
            object.insert("maintenance".into(), summary);
            // 修改令牌：下一次 CAS 回传这个值（不是 payload 内的 schema version）。
            object.insert("payload_token".into(), Value::String(def.payload.clone()));
        }
        if let Some(report) = maintenance_report(live, last) {
            object.insert("last_report".into(), Value::String(report));
        }
        if def.kind == JobKind::PluginTask {
            if let Some(plugin_id) = meta.plugin_id.as_ref() {
                object.insert("plugin_id".into(), Value::String(plugin_id.clone()));
            }
            if let Some(plugin_name) = meta.plugin_name.as_ref() {
                object.insert("plugin_name".into(), Value::String(plugin_name.clone()));
            }
            if let Some(task_id) = meta.task_id.as_ref() {
                object.insert("task_id".into(), Value::String(task_id.clone()));
            }
        }
    }
    rendered
}

/// 单个 def 的渲染便捷入口（仍需 Store 取媒体名 / 插件名）。
fn def_json_with_store(
    def: &jobs::JobDef,
    live: Option<&jobs::Job>,
    last: Option<&jobs::Job>,
    store: &crate::Store,
    admin: bool,
) -> Value {
    let meta = titles::single_display_meta(store, def);
    def_json(def, live, last, &meta, admin)
}

#[derive(Deserialize)]
pub(crate) struct ListJobsQuery {
    pub scope: Option<String>,
    pub active_only: Option<bool>,
    pub limit: Option<usize>,
}

fn def_visible_to_user(
    def: &jobs::JobDef,
    store: &crate::Store,
    user_id: UserId,
    admin: bool,
) -> bool {
    if !admin && def.kind.is_plugin() {
        return false;
    }
    if admin || def.kind != JobKind::SubscribeSearch {
        return true;
    }
    let jobs::JobScope::Subscribe(subscribe_id) = def.scope else {
        return false;
    };
    store
        .subscribe_ids_for_user(user_id)
        .unwrap_or_default()
        .contains(&subscribe_id)
}

async fn run_jobs_read(
    state: &ApiState,
    work: impl FnOnce() -> Response + Send + 'static,
) -> Response {
    let started = std::time::Instant::now();
    let reservation = match state.jobs_read_work.reserve(JOBS_READ_DEADLINE).await {
        Ok(reservation) => reservation,
        Err(error) => return jobs_budget_response(error),
    };
    let remaining = JOBS_READ_DEADLINE.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return jobs_budget_response(crate::blocking_budget::BlockingError::Timeout);
    }
    match reservation.run(remaining, work).await {
        Ok(response) => response,
        Err(error) => jobs_budget_response(error),
    }
}

pub(crate) async fn list_jobs(
    State(state): State<ApiState>,
    Extension(user_id): Extension<UserId>,
    Query(query): Query<ListJobsQuery>,
    metrics: Option<Extension<media_server::query_metrics::QueryMetrics>>,
) -> Response {
    // Review L2: Queue / Store 两把锁都是阻塞的，整个快照在隔离的 blocking 预算上取。
    let work_state = state.clone();
    run_jobs_read(&state, move || {
        super::store_wait::observe_store_work(
            &work_state.store,
            metrics.map(|Extension(metrics)| metrics),
            |_| list_jobs_blocking(&work_state, user_id, &query),
        )
    })
    .await
}

fn list_jobs_blocking(state: &ApiState, user_id: UserId, query: &ListJobsQuery) -> Response {
    // 1) Jobs 只读快照：先取 defs，再释放 reader。
    let defs = match crate::jobs_readers::read(&state.jobs_readers, |queue| queue.list_defs()) {
        Ok(defs) => defs,
        Err(error) => return jobs_read_error(error),
    };
    // 2) Store 快照：可见性与 scope 过滤（都在 limit 之前）。
    let (visible_defs, is_admin) = match with_bounded_store(state, |store| {
        let admin = store
            .user_role(user_id)
            .map(|role| role == "admin")
            .unwrap_or(false);
        (visible_defs(store, defs, user_id, query), admin)
    }) {
        Ok(pair) => pair,
        Err(error) => return jobs_budget_response(error),
    };
    // 3) Jobs 只读快照：一次批量取所有 live/last child。
    let children = {
        let ids: Vec<JobDefId> = visible_defs.iter().map(|def| def.id).collect();
        match crate::jobs_readers::read(&state.jobs_readers, |queue| queue.children_for_defs(&ids))
        {
            Ok(children) => children,
            Err(error) => return jobs_read_error(error),
        }
    };
    let selected = select_rows(visible_defs, children, query);
    // 4) Store 只读 scope：只取渲染所需的媒体名与插件名。
    let display_meta = match with_bounded_store(state, |store| {
        titles::selected_display_meta(store, &selected)
    }) {
        Ok(Ok(meta)) => meta,
        Ok(Err(error)) => {
            return jobs_budget_response(crate::blocking_budget::BlockingError::Worker(
                error.to_string(),
            ));
        }
        Err(error) => return jobs_budget_response(error),
    };
    // 5) 释放 reader 后渲染。
    let listed: Vec<Value> = selected
        .into_iter()
        .zip(display_meta)
        .map(|((def, live, last), meta)| {
            def_json(&def, live.as_ref(), last.as_ref(), &meta, is_admin)
        })
        .collect();
    ok_list(listed).into_response()
}

/// 可见性 + scope 过滤：只读事实，不渲染。
fn visible_defs(
    store: &crate::Store,
    defs: Vec<jobs::JobDef>,
    user_id: UserId,
    query: &ListJobsQuery,
) -> Vec<jobs::JobDef> {
    let admin = store
        .user_role(user_id)
        .map(|role| role == "admin")
        .unwrap_or(false);
    let owned = if admin {
        std::collections::HashSet::new()
    } else {
        store.subscribe_ids_for_user(user_id).unwrap_or_default()
    };
    defs.into_iter()
        .filter(|def| {
            let visible = if !admin && def.kind.is_plugin() {
                false
            } else {
                admin
                    || def.kind != JobKind::SubscribeSearch
                    || matches!(def.scope,jobs::JobScope::Subscribe(id) if owned.contains(&id))
            };
            if !visible {
                return false;
            }
            // scope=system 仅保留系统级任务，排除条目级任务
            // （subscribe_search / 非 global 的 catalog_refresh）。
            if query.scope.as_deref() == Some("system") {
                let is_individual = def.kind == JobKind::SubscribeSearch
                    || (def.kind == JobKind::CatalogRefresh && def.scope != jobs::JobScope::Global)
                    || def.name.starts_with("search ")
                    || def.name.starts_with("catalog ");
                if is_individual {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// 把 live/last child 贴回 def，并按 `active_only` / `limit` 截断。
fn select_rows(
    visible_defs: Vec<jobs::JobDef>,
    children: Vec<jobs::JobChildren>,
    query: &ListJobsQuery,
) -> Vec<(jobs::JobDef, Option<jobs::Job>, Option<jobs::Job>)> {
    let mut by_def: std::collections::HashMap<JobDefId, jobs::JobChildren> = children
        .into_iter()
        .map(|child| (child.def_id, child))
        .collect();
    let mut selected = Vec::with_capacity(visible_defs.len());
    for def in visible_defs {
        let (live, last) = match by_def.remove(&def.id) {
            Some(child) => (child.live, child.last),
            None => (None, None),
        };
        if query.active_only == Some(true) && live.is_none() {
            continue;
        }
        selected.push((def, live, last));
        if let Some(limit) = query.limit
            && selected.len() >= limit
        {
            break;
        }
    }
    selected
}

pub(crate) async fn get_job(
    State(state): State<ApiState>,
    Extension(user_id): Extension<UserId>,
    Path(id): Path<String>,
) -> Response {
    let id = match JobDefId::from_str(&id) {
        Ok(id) => id,
        Err(_) => return err(StatusCode::BAD_REQUEST, "job.invalid", "任务 id 无效"),
    };
    let work_state = state.clone();
    run_jobs_read(&state, move || get_job_blocking(&work_state, user_id, id)).await
}

fn get_job_blocking(state: &ApiState, user_id: UserId, id: JobDefId) -> Response {
    let snapshot = crate::jobs_readers::read(&state.jobs_readers, |queue| {
        let Some(def) = queue.def(id)? else {
            return Ok(None);
        };
        let live = queue.get_live_child(id)?;
        let last = queue.get_last_child(id)?;
        Ok(Some((def, live, last)))
    });
    let (def, live, last) = match snapshot {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return err(StatusCode::NOT_FOUND, "job.missing", "任务不存在"),
        Err(error) => return jobs_read_error(error),
    };
    let rendered = with_bounded_store(state, |store| {
        let admin = store
            .user_role(user_id)
            .map(|role| role == "admin")
            .unwrap_or(false);
        if !def_visible_to_user(&def, store, user_id, admin) {
            return None;
        }
        Some(def_json_with_store(
            &def,
            live.as_ref(),
            last.as_ref(),
            store,
            admin,
        ))
    });
    match rendered {
        Ok(Some(rendered)) => ok(rendered).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "job.missing", "任务不存在"),
        Err(error) => jobs_budget_response(error),
    }
}
