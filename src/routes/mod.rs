mod auth;
mod chapters;
mod series;
mod settings;

use axum::Router;
use manax_library::ErrorCode;
use tower_http::trace::TraceLayer;

use crate::error::ApiError;
use crate::state::AppState;

/// Most ids a lookup takes at once.
const MAX_LOOKUP: usize = 1000;

pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(auth::routes())
        .merge(series::routes())
        .merge(chapters::routes())
        .merge(settings::routes())
        .fallback(|| async { ApiError::not_found(ErrorCode::EndpointDoesNotExist) })
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
