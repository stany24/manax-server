mod age_ratings;
mod auth;
pub(crate) mod chapters;
mod features;
mod issues;
mod libraries;
mod notifications;
mod opds;
pub(crate) mod persons;
mod ranks;
mod reads;
mod save_points;
mod serie_edit;
mod serie_links;
mod serie_search;
pub(crate) mod series;
mod settings;
mod stats;
pub(crate) mod tags;
mod uploads;
mod user_categories;
mod users;
mod volumes;

use axum::Router;
use manax_library::ErrorCode;

use crate::error::ApiError;
use crate::pipeline;
use crate::state::AppState;

/// Most ids a lookup takes at once.
const MAX_LOOKUP: usize = 1000;

pub fn router(state: AppState) -> Router {
    pipeline::wrap(
        Router::new()
            .merge(auth::routes())
            .merge(series::routes())
            .merge(chapters::routes())
            .merge(settings::routes())
            .merge(features::routes())
            .merge(users::routes())
            .merge(notifications::routes())
            .merge(save_points::routes())
            .merge(libraries::routes())
            .merge(age_ratings::routes())
            .merge(tags::routes())
            .merge(persons::routes())
            .merge(ranks::routes())
            .merge(reads::routes())
            .merge(user_categories::routes())
            .merge(volumes::routes())
            .merge(serie_links::routes())
            .merge(uploads::routes())
            .merge(issues::routes())
            .merge(stats::routes())
            .merge(opds::routes())
            .fallback(|| async { ApiError::not_found(ErrorCode::EndpointDoesNotExist) })
            .with_state(state),
    )
}
