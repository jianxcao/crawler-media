mod error;
mod filters;
mod protocol_observation;
mod query_phase;
mod scan_catalog;
mod state;
pub(crate) mod subscribes;

use axum::Router;

pub(crate) use error::ApiError;
pub(crate) use filters::default_filter_id;
pub use query_phase::QueryPhaseSnapshot;
pub use state::{ApiState, ApiStateBootstrapOptions, ApiStateError};
pub(crate) use state::{
    DownloaderDeliveryGuard, InFlightDownloadOpGuard, SubscribeDeletionReservation, WeakApiState,
};
pub(crate) use subscribes::run_subscribe;

pub fn router(state: ApiState) -> Router {
    let media_server_provider = std::sync::Arc::new(
        crate::media_server_provider::ApiServerProvider::new(state.clone()),
    );
    let ms_routes = media_server::routes(media_server_provider.clone());
    let ms_media_routes = media_server::media_routes(media_server_provider);

    let jellyfin = Router::new()
        .merge(ms_routes)
        .merge(ms_media_routes)
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::http::protocol_write_gate,
        ));

    Router::new()
        .nest("/api/v1", crate::http::router(state))
        .merge(jellyfin)
        .layer(crate::ui::cors_layer_from_env())
        .layer(axum::middleware::from_fn(protocol_observation::observe))
}
