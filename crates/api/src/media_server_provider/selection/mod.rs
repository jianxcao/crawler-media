//! Jellyfin「先选择后重元数据」：筛选/去重/排序/计数/取页在 store 一次短读事务里
//! 完成（`selection::page`），只为选中的那一页构建 tracks/chapters/NFO 细节。
//!
//! - 作用域先收敛（`read_scope`）：库/剧/分集/folder 只读相关的行，不再为每个
//!   series 重读整库；
//! - 选页在 store 侧用 `ProtocolItemQuery` 逐字段适配后的 SQL 完成，页内条目才
//!   回落到本地轻候选，按协议 id 对齐（物理版本由 `preferred_source` 决定）；
//! - person 过滤仍走候选级路径：它需要 catalog 参与成员判定，且 catalog 失败必须
//!   当成硬失败，不能因为「这个人没在库里」缩成更小的一页；
//! - 读取错误向上抛；选中源变化重做一次，仍变化时仅剔除已校验失效的源。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use domain::{MediaId, UserId};
use media_server::provider::{MediaItemSnapshot, QueryError, ServerItemPage, ServerItemQuery};

use super::item_metadata;
use super::items::{snapshot_unit_coords, with_date_created};
use super::*;

mod hints;
mod hydration;
pub(super) use hints::hints;
mod light;
mod page;
mod request;
mod response;

pub(super) use response::{query_latest_items, query_visible_items};
mod continuation;
mod scope;

pub(super) use continuation::{next_up_items, resumable_items};
use light::{LightItem, paths_date_created};
use response::AttemptError;

/// 选择阶段允许的 blocking 预算（与 `list_visible_items` 一致）。
const SELECTION_DEADLINE: Duration = Duration::from_secs(30);

async fn finish_protocol(
    state: &ApiState,
    deadline: std::time::Instant,
    user_id: UserId,
    query: ServerItemQuery,
    result: store::LibraryReadResult,
    probe_budget: store::QueryBudget,
) -> Result<
    (
        ServerItemPage,
        Vec<domain::ProtocolItemRef>,
        store::PageSnapshot,
    ),
    AttemptError,
> {
    let store::LibraryReadResult::Protocol {
        page,
        inputs,
        series,
        hydration,
    } = result
    else {
        return Err(QueryError::Internal("wrong Library read result".into()).into());
    };
    count_candidates(state, page.items.len());
    state
        .jellyfin_hydrated_rows
        .fetch_add(inputs.hydrated_rows() as usize, Ordering::SeqCst);
    let references = page.items.clone();
    let snapshot = inputs.page_snapshot();
    let files = inputs.files.keys().copied().collect::<Vec<_>>();
    let captured = hydration.is_some();
    let hydration = match hydration {
        Some(hydration) => hydration,
        None => {
            crate::library_read_work::run_store_query_stage_named(
                state,
                deadline,
                "hydrate",
                move |store| store.page_hydration(&files).map_err(Into::into),
            )
            .await?
        }
    };
    let cold_state = state.clone();
    let selected = crate::library_read_work::run_cold_query_stage(state, deadline, move |budget| {
        if captured && let Some(barrier) = &cold_state.library_read_stage_barrier {
            barrier("hydrate");
        }
        if let Some(barrier) = &cold_state.protocol_selection_barrier {
            barrier(&page);
        }
        hydrate_page(
            &cold_state,
            user_id,
            query,
            (page, inputs, series),
            hydration,
            &budget,
            &probe_budget,
        )
    })
    .await?;
    Ok((selected, references, snapshot))
}

type SelectedFacts = (
    domain::ProtocolItemPage,
    store::library_query::page_inputs::ProtocolPageInputs,
    HashMap<MediaId, store::library_query::series_scalar::ProtocolSeriesScalar>,
);

fn hydrate_page(
    state: &ApiState,
    user_id: UserId,
    query: ServerItemQuery,
    (page, mut inputs, series_facts): SelectedFacts,
    hydration: HashMap<domain::LedgerId, store::HydratedFile>,
    budget: &store::QueryBudget,
    probe_budget: &store::QueryBudget,
) -> Result<ServerItemPage, QueryError> {
    let units_started = std::time::Instant::now();
    // Multiple selected episodes may name the same pack. Move its coverage once,
    // then share it across the whole page as well as the NextUp/Resume candidates.
    let coverages = std::mem::take(&mut inputs.coverage)
        .into_iter()
        .map(|coverage| (coverage.file.file_id, Arc::new(coverage)))
        .collect();
    let units = super::items::unit_index(&inputs.user_items);
    state.record_query_phase("selected_facts", units_started.elapsed());
    let total = usize::try_from(page.total).unwrap_or(usize::MAX);
    let expected = query.limit.min(total.saturating_sub(query.offset));
    if page.items.len() != expected {
        return Err(QueryError::Internal(format!(
            "protocol selection incomplete: expected {expected}, got {}",
            page.items.len()
        )));
    }
    let mut items = Vec::with_capacity(page.items.len());
    for reference in page.items {
        let light_started = std::time::Instant::now();
        let item = light::selected_light_item(&reference, &inputs, &coverages, &units,
            series_facts.get(&reference.item.media_id()).copied())
            .map_err(|error| {
                tracing::error!(%error, item = %reference.item.to_wire_string(), "Jellyfin selected item could not be hydrated");
                QueryError::Internal(error)
            })?;
        state.record_query_phase("selected_facts", light_started.elapsed());
        let details_started = std::time::Instant::now();
        items.push(
            heavy_snapshot(
                state,
                user_id,
                item,
                hydration.get(
                    &reference
                        .preferred_source
                        .as_ref()
                        .ok_or_else(|| QueryError::Internal("selected source missing".into()))?
                        .file_id,
                ),
                Some(budget),
                Some(probe_budget),
            )
            .map_err(ColdError::into_query)?,
        );
        state.record_query_phase("cold_details", details_started.elapsed());
        count_heavy(state, 1);
    }
    if items.len() != expected {
        return Err(QueryError::Internal(format!(
            "protocol page incomplete: expected {expected}, got {}",
            items.len()
        )));
    }
    Ok(ServerItemPage { items, total })
}

fn query_store_error(error: store::StoreError) -> QueryError {
    if crate::library_read_work::store_error_is_unavailable(&error) {
        QueryError::Unavailable
    } else {
        QueryError::Internal(error.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
enum ColdError {
    #[error("query temporarily unavailable")]
    Unavailable,
    #[error("{0}")]
    Internal(String),
}
impl ColdError {
    fn from_read(error: store::LibraryReadError) -> Self {
        if crate::library_read_work::error_is_unavailable(&error) {
            Self::Unavailable
        } else {
            Self::Internal(error.to_string())
        }
    }
    fn into_query(self) -> QueryError {
        match self {
            Self::Unavailable => QueryError::Unavailable,
            Self::Internal(message) => QueryError::Internal(message),
        }
    }
}

/// 本页重元数据：tracks/chapters/intro-outro/NFO/stat/外部字幕都在这里。
fn heavy_snapshot(
    state: &ApiState,
    _user_id: UserId,
    item: LightItem,
    hydration: Option<&store::HydratedFile>,
    budget: Option<&store::QueryBudget>,
    probe_budget: Option<&store::QueryBudget>,
) -> Result<MediaItemSnapshot, ColdError> {
    let (facts, fields, chapters, marker) = hydration::facts(&item, hydration);
    let browse = state.file_stats.as_ref();
    let LightItem {
        snapshot,
        coverage,
        child_counts,
        stat_paths,
        catalog,
        date_created,
        unit: _,
        whole_unit: _,
    } = item;
    let MediaItemSnapshot {
        file,
        unit: snapshot_unit,
        media,
        ticks,
        play_count,
        played,
        unplayed_item_count,
        parent_id,
        is_series,
        ..
    } = snapshot;
    let coords = snapshot_unit_coords(snapshot_unit);
    let mut metadata = item_metadata::item_metadata(
        facts,
        &fields,
        browse,
        &coverage.file,
        coords,
        &media,
        is_series,
        child_counts,
    );
    if let Some(catalog) = catalog.as_ref() {
        metadata = catalog.apply(metadata, &media);
    }
    if !is_series {
        // 探测不能改变 person 成员或计数，只为已经选中的页安排，且不持有 Store 锁。
        if state.instance_writable()
            && !state.write_gate().is_closed()
            && !state.probe.background_is_paused()
        {
            state.probe.schedule_page_probe(
                coverage.as_ref().clone(),
                state.instance_writable.clone(),
                probe_budget,
            );
        } else if !state.instance_writable() {
            tracing::warn!(file_id = %coverage.file.file_id, "Auto-probe skipped in read-only instance");
        }
    }
    let date_created = date_created.or_else(|| paths_date_created(browse, is_series, &stat_paths));
    if let Some(budget) = budget {
        budget.check().map_err(ColdError::from_read)?;
    }
    Ok(MediaItemSnapshot {
        file,
        unit: snapshot_unit,
        media,
        ticks,
        play_count,
        played,
        unplayed_item_count,
        parent_id,
        is_series,
        chapters,
        intro_start_ms: marker.as_ref().and_then(|item| item.intro_start_ms),
        intro_end_ms: marker.as_ref().and_then(|item| item.intro_end_ms),
        outro_start_ms: marker.as_ref().and_then(|item| item.outro_start_ms),
        outro_end_ms: marker.as_ref().and_then(|item| item.outro_end_ms),
        metadata: with_date_created(metadata, date_created),
    })
}

fn count_candidates(state: &ApiState, candidates: usize) {
    state
        .jellyfin_candidates
        .fetch_add(candidates, Ordering::SeqCst);
}

fn count_heavy(state: &ApiState, heavy: usize) {
    state
        .jellyfin_heavy_items
        .fetch_add(heavy, Ordering::SeqCst);
    tracing::debug!(
        heavy_items = heavy,
        candidates = state.jellyfin_candidates.load(Ordering::SeqCst),
        "Jellyfin 选择工作量：候选与重元数据条数"
    );
}
