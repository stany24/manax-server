//! `POST api/series/search`.

use axum::Json;
use axum::extract::State;
use manax_library::dto::permission::Permission;
use manax_library::dto::search::Search;

use crate::access::Access;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

/// The ids of the visible series passing every filter, by id. A filter on what the caller may not read is ignored.
#[utoipa::path(
    post,
    path = "/api/series/search",
    operation_id = "series_search",
    tag = "series",
    description = "The ids of the visible series passing every filter, by id. A filter on what the caller may not read is ignored.",
    request_body = Search,
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
pub async fn search(
    State(state): State<AppState>,
    caller: Caller,
    Json(search): Json<Search>,
) -> ApiResult<Json<Vec<i64>>> {
    let access = Access::of(caller, &state);
    access.require(Permission::ReadSeries)?;
    let ids = state
        .db
        .run(move |connection| access.matching(connection, search).map_err(ApiError::from))
        .await?;
    Ok(Json(ids))
}
