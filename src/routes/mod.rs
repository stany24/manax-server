mod age_ratings;
pub(crate) mod auth;
mod backup;
pub(crate) mod chapters;
mod features;
mod filesystem;
pub(crate) mod history;
pub(crate) mod issues;
mod libraries;
pub(crate) mod limits;
pub(crate) mod notifications;
mod opds;
pub mod openapi;
pub(crate) mod persons;
pub(crate) mod ranks;
pub(crate) mod reads;
mod save_points;
mod serie_edit;
mod serie_links;
mod serie_search;
pub(crate) mod series;
mod series_batch;
mod settings;
mod source_plugins;
pub(crate) mod stats;
pub(crate) mod tags;
mod uploads;
pub(crate) mod user_categories;
mod users;
mod volumes;

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use utoipa::OpenApi;
use utoipa_scalar::Servable;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::pipeline;
use crate::state::AppState;
use crate::visibility::Visibility;

/// How long a chapter or image upload has to answer, its body read included: 300 MB at about 170 kB/s.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// What the caller sees, narrowed to the `maxAgeRating` asked for, which is ignored while the `AgeRating` feature is
/// off. 400 when it is no number.
fn narrowed(state: &AppState, caller: &Caller, query: &HashMap<String, String>) -> ApiResult<Visibility> {
    let max = match query.get("maxAgeRating") {
        Some(max) => Some(
            max.parse::<i64>()
                .map_err(|_| ApiError::for_status(StatusCode::BAD_REQUEST))?,
        ),
        None => None,
    };
    let max = max.filter(|_| state.features.is_enabled(FeatureType::AgeRating));
    Ok(caller.visibility.at_most(max))
}

pub fn router(state: AppState) -> Router {
    let development = state.config.development;
    let routes = Router::new()
        .merge(auth::routes())
        .merge(backup::routes())
        .merge(series::routes())
        .merge(series_batch::routes())
        .merge(chapters::routes())
        .merge(settings::routes())
        .merge(limits::routes())
        .merge(features::routes())
        .merge(filesystem::routes())
        .merge(users::routes())
        .merge(notifications::routes())
        .merge(save_points::routes())
        .merge(libraries::routes())
        .merge(age_ratings::routes())
        .merge(tags::routes())
        .merge(persons::routes())
        .merge(ranks::routes())
        .merge(reads::routes())
        .merge(history::routes())
        .merge(user_categories::routes())
        .merge(source_plugins::routes())
        .merge(volumes::routes())
        .merge(serie_links::routes())
        .merge(issues::routes())
        .merge(stats::routes())
        .merge(opds::routes())
        .merge(crate::web::routes(state.clone()))
        .merge(docs(development));
    let routes = pipeline::time_limit(routes, pipeline::REQUEST_TIMEOUT)
        .merge(pipeline::time_limit(uploads::routes(), UPLOAD_TIMEOUT))
        .fallback(|| async { ApiError::not_found(ErrorCode::EndpointDoesNotExist) })
        .with_state(state);
    pipeline::wrap(routes)
}

/// The OpenAPI document (`/openapi/v1.json`) and its Scalar UI (`/scalar`); development only.
fn docs(development: bool) -> Router<AppState> {
    if !development {
        return Router::new();
    }
    let document = openapi::ApiDoc::openapi();
    Router::new()
        .route(
            "/openapi/v1.json",
            axum::routing::get({
                let document = document.clone();
                move || async move { axum::Json(document) }
            }),
        )
        .merge(utoipa_scalar::Scalar::with_url("/scalar", openapi::ApiDoc::openapi()))
}
