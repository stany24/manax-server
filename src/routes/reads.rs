//! Reading progress of the signed-in user (`api/me`), by the rules of [`crate::reads`].

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use manax_library::dto::action::Action;
use manax_library::dto::batch::{BatchResultDto, SeriesReadDto};
use manax_library::dto::read::{ContinueReadingDto, ReadCreateDto, SerieProgressDto};

use super::narrowed;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::reads::{continue_reading_of, forget, mark_series, progress_of, record, record_before, record_for};
use crate::state::AppState;

const MAX_CONTINUE_READING: i64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/continue-reading", get(continue_reading))
        .route("/api/me/progress", get(progress))
        .route("/api/me/reads", post(read))
        .route("/api/me/reads/series", post(read_series))
        .route("/api/me/reads/before/{id}", post(read_previous))
        .route("/api/me/reads/{id}", delete(unread))
        .route("/api/users/{id}/reads", post(read_for))
}

/// Replaces the page reached before, unless the chapter was already finished. A date later than now is now.
/// Without `mark` it also enters the history, with its `seconds`, finished chapter or not.
#[utoipa::path(
    post,
    path = "/api/me/reads",
    operation_id = "reads_read",
    tag = "reads",
    description = "Replaces the page reached before, unless the chapter was already finished. A date later than now is now. Without `mark` it also enters the history, with its `seconds`, finished chapter or not.",
    request_body = ReadCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller, Json(create): Json<ReadCreateDto>) -> ApiResult<()> {
    record(&state, &caller, create).await
}

/// Marks every chapter of many series as read or unread. The history is left alone.
#[utoipa::path(
    post,
    path = "/api/me/reads/series",
    operation_id = "reads_read_series",
    tag = "reads",
    description = "Finishes every chapter of the series, finished ones keeping the date they were read on, or with `read` false forgets how far the caller read any of them. The history is left alone. At most 100 series. The series unknown or hidden are answered, the others are done.",
    request_body = SeriesReadDto,
    responses((status = 200, body = BatchResultDto)),
    security(("bearer" = [])),
)]
async fn read_series(
    State(state): State<AppState>,
    caller: Caller,
    Json(mark): Json<SeriesReadDto>,
) -> ApiResult<Json<BatchResultDto>> {
    Ok(Json(mark_series(&state, &caller, mark).await?))
}

/// Records what another user read elsewhere, for a migration. A read as far or further is left alone, and so is the
/// history. For the owner alone.
#[utoipa::path(
    post,
    path = "/api/users/{id}/reads",
    operation_id = "reads_read_for",
    tag = "reads",
    description = "Records what another user read elsewhere, for a migration. A read as far or further is left alone, and so is the history. For the owner alone.",
    params(("id" = i64, Path)),
    request_body = ReadCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn read_for(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(create): Json<ReadCreateDto>,
) -> ApiResult<()> {
    record_for(&state, &caller, id, create).await
}

/// Finishes every chapter of the serie before this one, special ones included. Finished ones keep the date they were read on.
#[utoipa::path(
    post,
    path = "/api/me/reads/before/{id}",
    operation_id = "reads_read_previous",
    tag = "reads",
    description = "Finishes every chapter of the serie before this one, special ones included. Finished ones keep the date they were read on.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn read_previous(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<()> {
    record_before(&state, &caller, id).await
}

/// Forgets how far the caller read the chapter. Nothing to do is not an error.
#[utoipa::path(
    delete,
    path = "/api/me/reads/{id}",
    operation_id = "reads_unread",
    tag = "reads",
    description = "Forgets how far the caller read the chapter. Nothing to do is not an error.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn unread(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    forget(&state, &caller, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The series the caller is reading, last read first, each with the first unfinished chapter numbered at or after
/// the one read last. Where the caller is in a serie is the chapter read last, even an earlier one read again; of
/// chapters marked together (same date) the furthest. A serie with nothing left to read from there is finished.
#[utoipa::path(
    get,
    path = "/api/me/continue-reading",
    operation_id = "reads_continue_reading",
    tag = "reads",
    description = "The series the caller is reading, last read first, each with the first unfinished chapter numbered at or after the one read last. Where the caller is in a serie is the chapter read last, even an earlier one read again; of chapters marked together (same date) the furthest. A serie with nothing left to read from there is finished.",
    params(("maxAgeRating" = Option<i64>, Query, description = "The value of an age rating: series rated above it are left out before the count, unrated ones stay. Ignored while the AgeRating feature is off.")),
    responses((status = 200, body = Vec<ContinueReadingDto>)),
    security(("bearer" = [])),
)]
async fn continue_reading(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<ContinueReadingDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let count = match query.get("count") {
        Some(count) => count
            .parse::<i64>()
            .map_err(|_| ApiError::for_status(StatusCode::BAD_REQUEST))?,
        None => 20,
    }
    .clamp(1, MAX_CONTINUE_READING) as usize;
    let visibility = narrowed(&state, &caller, &query)?;
    let user_id = caller.user_id();
    let specials = state.features.specials();
    let items = state
        .db
        .run(move |connection| continue_reading_of(connection, visibility, specials, user_id, count))
        .await?;
    Ok(Json(items))
}

/// How far the caller is in each visible serie they started (a chapter read, even one page): its chapters, and how
/// many of them are finished. Series without a read are left out.
#[utoipa::path(
    get,
    path = "/api/me/progress",
    operation_id = "reads_progress",
    tag = "reads",
    description = "How far the caller is in each visible serie they started (a chapter read, even one page): its chapters, and how many of them are finished. Series without a read are left out.",
    responses((status = 200, body = Vec<SerieProgressDto>)),
    security(("bearer" = [])),
)]
async fn progress(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<SerieProgressDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let specials = state.features.specials();
    let items = state
        .db
        .run(move |connection| progress_of(connection, visibility, specials, user_id, None))
        .await?;
    Ok(Json(items))
}
