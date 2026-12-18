use super::*;
use store::library_write::{WriteScope, demote::FileDemotion};

pub(crate) async fn extras(State(state): State<ApiState>, Json(body): Json<Value>) -> Response {
    let blocking = state.clone();
    let committed = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let result = committed.clone();
    let worker = state.clone();
    let response = crate::http::subscriptions::guarded_blocking(&blocking, move || {
        detach(&worker, body, &result)
    })
    .await;
    let files = std::mem::take(&mut *committed.lock());
    if !files.is_empty() {
        // File leases and foreground write admission have both ended. The
        // Library transaction already recorded durable retry work.
        let review = state.clone();
        let _ = state
            .http_work
            .run_to_completion(move || crate::subscribe_coverage_review::for_files(&review, &files))
            .await;
    }
    response
}

fn detach(
    state: &ApiState,
    body: Value,
    committed: &parking_lot::Mutex<Vec<LedgerId>>,
) -> Response {
    let ids: HashSet<_> = body["file_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .filter_map(|raw| raw.parse::<LedgerId>().ok())
        .collect();
    if ids.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "reidentify.invalid",
            "缺少有效 file_ids",
        );
    }
    let captured = super::super::store_wait::with_foreground_store(state, |store| {
        state.require_writable()?;
        state.require_write_admitted()?;
        ids.iter()
            .filter_map(|id| match store.file_coverage_by_id(*id) {
                Ok(Some(row)) => Some(
                    store
                        .library_config_revision(&row.file.library_id.to_string())
                        .map(|revision| FileDemotion {
                            scope: WriteScope {
                                library_id: row.file.library_id,
                                config_revision: revision,
                            },
                            file: row.file,
                        })
                        .map_err(store_error),
                ),
                Ok(None) => None,
                Err(error) => Some(Err(store_error(error))),
            })
            .collect::<Result<Vec<_>, Response>>()
    });
    let files = match captured {
        Ok(Ok(files)) => files,
        Ok(Err(response)) => return response,
        Err(response) => return response,
    };
    // Never hold Store while acquiring Registry -> Store leases.
    let ids: Vec<_> = files.iter().map(|request| request.file.file_id).collect();
    let _leases = match acquire_file_leases(state, &ids) {
        Ok(leases) => leases,
        Err(response) => return response,
    };
    match super::super::store_wait::with_foreground_store(state, |store| {
        state.require_writable()?;
        state.require_write_admitted()?;
        store
            .demote_files_to_unidentified(&files)
            .map_err(store_error)
    }) {
        Ok(Ok(detached)) => {
            *committed.lock() = ids;
            ok(json!({"detached":detached})).into_response()
        }
        Ok(Err(response)) => response,
        Err(response) => response,
    }
}

fn store_error(error: store::StoreError) -> Response {
    tracing::error!(%error, "Published file demotion rejected");
    let status = if matches!(
        error,
        store::StoreError::Protected(_) | store::StoreError::Missing(_)
    ) {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    err(status, "reidentify.detach_failed", &error.to_string())
}
