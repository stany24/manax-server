//! Reading history of the signed-in user (`api/me/history`), kept apart from reads: one row per chapter and user, with
//! when it was read last and the total time spent on it. Listed as one entry per serie, the chapter read last.
//! The rules are those of [`crate::reads`].

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use chrono::DateTime;
use manax_library::dto::action::Action;
use manax_library::dto::history::HistoryEntryDto;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::reads::{history_of, unlist, unlist_all};
use crate::state::AppState;

const MAX_ENTRIES: i64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/history", get(list).delete(clear))
        .route("/api/me/history/{serie_id}", delete(remove))
}

/// The series the caller read, last read first, each with the chapter read last. `before` gives the older entries.
#[utoipa::path(
    get,
    path = "/api/me/history",
    operation_id = "history_list",
    tag = "history",
    description = "The series the caller read, last read first, each with the chapter read last. `before` gives the older entries.",
    responses((status = 200, body = Vec<HistoryEntryDto>)),
    security(("bearer" = [])),
)]
async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<HistoryEntryDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let invalid = || ApiError::for_status(StatusCode::BAD_REQUEST);
    let count = match query.get("count") {
        Some(count) => count.parse::<i64>().map_err(|_| invalid())?,
        None => 20,
    }
    .clamp(1, MAX_ENTRIES) as usize;
    let before = query
        .get("before")
        .map(|date| DateTime::parse_from_rfc3339(date).map_err(|_| invalid()))
        .transpose()?
        .map(|date| date.to_utc());
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let specials = state.features.specials();
    let entries = state
        .db
        .run(move |connection| {
            history_of(connection, user_id, visibility, specials, count, before).map_err(ApiError::from)
        })
        .await?;
    Ok(Json(entries))
}

/// Takes a serie out of the caller's history. The time spent on it still counts. Nothing to do is not an error.
#[utoipa::path(
    delete,
    path = "/api/me/history/{serie_id}",
    operation_id = "history_remove",
    tag = "history",
    description = "Takes a serie out of the caller's history. The time spent on it still counts. Nothing to do is not an error.",
    params(("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove(State(state): State<AppState>, caller: Caller, Path(serie_id): Path<i64>) -> ApiResult<StatusCode> {
    unlist(&state, &caller, serie_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Clears the caller's whole history, series hidden from them included. The time spent still counts.
#[utoipa::path(
    delete,
    path = "/api/me/history",
    operation_id = "history_clear",
    tag = "history",
    description = "Clears the caller's whole history, series hidden from them included. The time spent still counts.",
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn clear(State(state): State<AppState>, caller: Caller) -> ApiResult<StatusCode> {
    unlist_all(&state, &caller).await?;
    Ok(StatusCode::NO_CONTENT)
}
