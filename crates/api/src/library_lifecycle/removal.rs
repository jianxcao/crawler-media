use std::sync::Arc;
use std::time::Duration;

use crate::management::ApiState;

pub(super) async fn drain(state: &ApiState, id: &str) -> Result<(), String> {
    let owned = id.to_owned();
    let operation = window(state, move |store| store.library_removal(&owned))
        .await?
        .ok_or("Library removal missing")?;
    if operation.state == "succeeded" {
        let owned = id.to_owned();
        window(state, move |store| {
            store.clean_library_removal_batch(&owned)
        })
        .await?;
        run_detached_reviews(state).await;
        return Ok(());
    }
    let library = operation.library_id;
    let library_name = window(state, {
        let lib_id = library.clone();
        move |store| Ok(store.get_library(&lib_id)?.map(|l| l.name))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| library.clone());
    let owned = id.to_owned();
    window(state, move |store| {
        store.set_removal_state(&owned, "draining", None)
    })
    .await?;
    tracing::info!(
        operation_id = id,
        library_id = library,
        "开始排空 Library 关联任务与活跃会话"
    );
    let work = state.library_work.clone();
    let library_for_cancel = library.clone();
    state.plugins.in_flight().cancel_library(&library);
    tokio::task::spawn_blocking(move || work.cancel(&library_for_cancel))
        .await
        .map_err(|e| e.to_string())?;
    let store = state.store.clone();
    let operation_for_cancel = id.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::http::file_delete::close_library_deletions(&store, &operation_for_cancel)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    loop {
        let owned = id.to_owned();
        if window(state, move |store| {
            store.capture_library_removal_batch(&owned)
        })
        .await?
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    cancel_probes(state, id).await?;
    close_remaining_sessions(state, id).await?;
    // No waiting for in-flight scan / probe / marker / scrape work: `cancel` above
    // returned only after every publication gate closed, so a late lease publication
    // (covers included) is refused, and the store refuses any write into a Library
    // under removal (`library_removals` fence; FKs once the row is gone). The work
    // notices the cancellation on its own and its result is discarded.
    remove_covers(state, &library).await?;
    let owned = id.to_owned();
    window(state, move |store| {
        store.set_removal_state(&owned, "cleaning", None)
    })
    .await?;
    loop {
        let owned = id.to_owned();
        let result = window(state, move |store| {
            store.clean_library_removal_batch(&owned)
        })
        .await?;
        if result.state == "succeeded" {
            break;
        }
        tokio::task::yield_now().await;
    }
    tracing::info!(
        operation_id = id,
        library_id = library,
        "Library 索引清理完成，删除操作成功"
    );
    state
        .notifications()
        .publish(crate::notifications::events::library_deleted(
            &library,
            &library_name,
        ));
    let st_notify = state.clone();
    tokio::spawn(async move {
        crate::plugins::process::lifecycle::notify_process_plugins_libraries_updated(&st_notify)
            .await;
    });
    run_detached_reviews(state).await;
    Ok(())
}

async fn run_detached_reviews(state: &ApiState) {
    let review_state = state.clone();
    let now_ms = crate::job_loop::unix_now().saturating_mul(1_000);
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(error) =
            crate::subscribe_coverage_review::recover_detached_reviews(&review_state, now_ms)
        {
            tracing::warn!(%error, "已解绑订阅覆盖复查将在后台重试");
        }
    })
    .await;
}

async fn remove_covers(state: &ApiState, library: &str) -> Result<(), String> {
    let covers = window(state, |store| Ok(store.library_covers_dir())).await?;
    loop {
        let directory = covers.clone();
        let library = library.to_owned();
        match state
            .fs_work
            .run_to_completion(move || {
                crate::library_cover_service::remove_library_cover_files(&directory, &library)
            })
            .await
        {
            Ok(_) => return Ok(()),
            Err(crate::blocking_budget::BlockingError::Busy) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

async fn close_remaining_sessions(state: &ApiState, id: &str) -> Result<(), String> {
    loop {
        let owned = id.to_owned();
        if window(state, move |store| {
            store.close_playback_sessions_for_removal_batch(&owned)
        })
        .await?
            < 100
        {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

async fn cancel_probes(state: &ApiState, id: &str) -> Result<(), String> {
    let mut after = String::new();
    loop {
        let owned = id.to_owned();
        let cursor = after.clone();
        let files = window(state, move |store| {
            store.removal_ledger_ids_after(&owned, &cursor)
        })
        .await?;
        if files.is_empty() {
            return Ok(());
        }
        after = files.last().cloned().unwrap_or(after);
        let probe = state.probe.clone();
        tokio::task::spawn_blocking(move || probe.cancel_ledger_work(&files, "Library removed"))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        tokio::task::yield_now().await;
    }
}

/// A worker owns exactly one finite DB window. Capacity contention retries before
/// starting; once admitted, side effects are awaited to completion.
async fn window<T: Send + 'static>(
    state: &ApiState,
    work: impl Fn(&store::Store) -> Result<T, store::StoreError> + Send + Sync + 'static,
) -> Result<T, String> {
    let work = Arc::new(work);
    loop {
        let shared = state.store.clone();
        let work = work.clone();
        match state
            .fs_work
            .run_to_completion(move || work(&(&shared)))
            .await
        {
            Ok(result) => return result.map_err(|e| e.to_string()),
            Err(crate::blocking_budget::BlockingError::Busy) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}
