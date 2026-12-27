//! Ranks, gated by the `Ranks` feature: the scale (`api/ranks`) and the rank each user gave
//! series (`api/me/ranks`). Names and values are unique.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{self, get, post, put};
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, SeriesRankDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::{
    RankCreateDto, RankDeletionAction, RankDto, RankUpdateDto, UserRankCreateDto, UserRankDto,
};
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::logging::sanitize;
use crate::ranking::{self, Rank, find, my_ranks_of, scale};
use crate::schema::{ranks, user_ranks};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/ranks", get(list).post(create))
        .route("/api/ranks/{id}", put(update).delete(delete))
        .route("/api/me/ranks", get(my_ranks).post(set_my_rank))
        .route("/api/me/ranks/series", post(set_series_rank))
        .route("/api/me/ranks/{serie_id}", routing::delete(remove_my_rank))
}

#[utoipa::path(
    get,
    path = "/api/ranks",
    operation_id = "ranks_list",
    tag = "ranks",
    description = "Every rank, lowest value first.",
    responses((status = 200, body = Vec<RankDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<RankDto>>> {
    caller.allow(&state.features, Permission::ReadRanks)?;
    let ranks = state
        .db
        .run(|connection| -> ApiResult<Vec<RankDto>> { Ok(scale(connection)?) })
        .await?;
    Ok(Json(ranks))
}

/// Returns the id of the new rank. 400 for a blank name, 409 when the name or value is taken.
#[utoipa::path(
    post,
    path = "/api/ranks",
    operation_id = "ranks_create",
    tag = "ranks",
    description = "Returns the id of the new rank. 400 for a blank name, 409 when the name or value is taken.",
    request_body = RankCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<RankCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.allow(&state.features, Permission::WriteRanks)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidRankData));
    }
    state
        .change(
            move |connection| -> ApiResult<Rank> {
                diesel::insert_into(ranks::table)
                    .values((ranks::value.eq(i64::from(wanted.value)), ranks::name.eq(&wanted.name)))
                    .returning(Rank::as_returning())
                    .get_result(connection)
                    .map_err(ApiError::taken(ErrorCode::RankAlreadyExists))
            },
            async move |state, rank| {
                let id = rank.id;
                tracing::info!(
                    "{} created rank {id} ({}, {})",
                    caller.log_name(),
                    LogName::rank(id, sanitize(&rank.name)),
                    rank.value
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadRanks),
                    Notification::RankCreated(rank.into_dto()),
                );
                (StatusCode::CREATED, Json(id))
            },
        )
        .await
}

/// 404 for an unknown rank, 400 for a blank name, 409 when the name or value is taken.
#[utoipa::path(
    put,
    path = "/api/ranks/{id}",
    operation_id = "ranks_update",
    tag = "ranks",
    description = "404 for an unknown rank, 400 for a blank name, 409 when the name or value is taken.",
    params(("id" = i64, Path)),
    request_body = RankUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<RankUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteRanks)?;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Rank> {
                    find(connection, id)?;
                    if !wanted.is_valid() {
                        return Err(ApiError::bad_request(ErrorCode::InvalidRankData));
                    }
                    diesel::update(ranks::table.find(id))
                        .set((ranks::value.eq(i64::from(wanted.value)), ranks::name.eq(&wanted.name)))
                        .returning(Rank::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::RankAlreadyExists))
                })
            },
            async move |state, rank| {
                tracing::info!(
                    "{} updated rank {id} ({}, {})",
                    caller.log_name(),
                    LogName::rank(id, sanitize(&rank.name)),
                    rank.value
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadRanks),
                    Notification::RankUpdated(rank.into_dto()),
                );
                StatusCode::OK
            },
        )
        .await
}

/// What becomes of the series users gave the rank: removed from their ranking, or moved to the rank just above or below
/// by value, in one transaction. 404 for an unknown rank, 400 `NoRankToMoveTo` when there is none to move to.
#[utoipa::path(
    delete,
    path = "/api/ranks/{id}",
    operation_id = "ranks_delete",
    tag = "ranks",
    description = "What becomes of the series users gave the rank: removed from their ranking, or moved to the rank just above or below by value, in one transaction. 404 for an unknown rank, 400 `NoRankToMoveTo` when there is none to move to.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::DeleteRanks)?;
    let action = match query.get("action").map(String::as_str) {
        None | Some("Remove") => RankDeletionAction::Remove,
        Some("MoveAbove") => RankDeletionAction::MoveAbove,
        Some("MoveBelow") => RankDeletionAction::MoveBelow,
        Some(_) => return Err(ApiError::for_status(StatusCode::BAD_REQUEST)),
    };
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<(Rank, Option<Rank>, usize)> {
                    let rank = find(connection, id)?;
                    let target = match action {
                        RankDeletionAction::Remove => None,
                        RankDeletionAction::MoveAbove => ranks::table
                            .filter(ranks::value.gt(rank.value))
                            .order(ranks::value.asc())
                            .select(Rank::as_select())
                            .first(connection)
                            .optional()?,
                        RankDeletionAction::MoveBelow => ranks::table
                            .filter(ranks::value.lt(rank.value))
                            .order(ranks::value.desc())
                            .select(Rank::as_select())
                            .first(connection)
                            .optional()?,
                    };
                    if action != RankDeletionAction::Remove && target.is_none() {
                        return Err(ApiError::bad_request(ErrorCode::NoRankToMoveTo));
                    }
                    // Every user's series move, those hidden from the caller too. The rest go with the rank (cascade).
                    let moved = match &target {
                        Some(target) => diesel::update(user_ranks::table.filter(user_ranks::rank_id.eq(id)))
                            .set(user_ranks::rank_id.eq(target.id))
                            .execute(connection)?,
                        None => 0,
                    };
                    diesel::delete(ranks::table.find(id)).execute(connection)?;
                    Ok((rank, target, moved))
                })
            },
            async move |state, (rank, target, moved)| {
                match target {
                    None => tracing::info!(
                        "{} deleted rank {id} ({})",
                        caller.log_name(),
                        LogName::rank(id, sanitize(&rank.name))
                    ),
                    Some(target) => tracing::info!(
                        "{} deleted rank {id} ({}), {moved} series moved to rank {} ({})",
                        caller.log_name(),
                        LogName::rank(id, sanitize(&rank.name)),
                        target.id,
                        LogName::rank(target.id, sanitize(&target.name))
                    ),
                }
                state.hub.notify(
                    Audience::Permission(Permission::ReadRanks),
                    Notification::RankDeleted(id),
                );
                StatusCode::NO_CONTENT
            },
        )
        .await
}

/// The ranks the caller gave series they may see.
#[utoipa::path(
    get,
    path = "/api/me/ranks",
    operation_id = "ranks_my_ranks",
    tag = "ranks",
    description = "The ranks the caller gave series they may see.",
    responses((status = 200, body = Vec<UserRankDto>)),
    security(("bearer" = [])),
)]
async fn my_ranks(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<UserRankDto>>> {
    caller.allow(&state.features, Permission::ReadRanks)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    let given = state
        .db
        .run(move |connection| -> ApiResult<Vec<UserRankDto>> { Ok(my_ranks_of(connection, user_id, visibility)?) })
        .await?;
    Ok(Json(given))
}

/// Replaces the rank the caller gave the serie, if any. 404 for an unknown or hidden serie, or an unknown rank.
#[utoipa::path(
    post,
    path = "/api/me/ranks",
    operation_id = "ranks_set_my_rank",
    tag = "ranks",
    description = "Replaces the rank the caller gave the serie, if any. 404 for an unknown or hidden serie, or an unknown rank.",
    request_body = UserRankCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set_my_rank(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<UserRankCreateDto>,
) -> ApiResult<StatusCode> {
    ranking::give(&state, &caller, wanted).await?;
    Ok(StatusCode::OK)
}

/// Gives many series one rank, or drops theirs.
#[utoipa::path(
    post,
    path = "/api/me/ranks/series",
    operation_id = "ranks_rank_series",
    tag = "ranks",
    description = "Gives the series the caller's rank, or with no `rankId` drops the one they had. At most 100 series. 404 `RankDoesNotExist` for an unknown rank. The series unknown or hidden are answered, the others are done.",
    request_body = SeriesRankDto,
    responses((status = 200, body = BatchResultDto)),
    security(("bearer" = [])),
)]
async fn set_series_rank(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<SeriesRankDto>,
) -> ApiResult<Json<BatchResultDto>> {
    Ok(Json(ranking::give_many(&state, &caller, wanted).await?))
}

/// Drops the rank the caller gave the serie; nothing to drop is no error. 404 for an unknown or hidden serie.
#[utoipa::path(
    delete,
    path = "/api/me/ranks/{serie_id}",
    operation_id = "ranks_remove_my_rank",
    tag = "ranks",
    description = "Drops the rank the caller gave the serie; nothing to drop is no error. 404 for an unknown or hidden serie.",
    params(("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove_my_rank(
    State(state): State<AppState>,
    caller: Caller,
    Path(serie_id): Path<i64>,
) -> ApiResult<StatusCode> {
    ranking::drop_mine(&state, &caller, serie_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
