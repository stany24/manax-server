//! Age ratings, gated by the `AgeRating` feature, and the automatic rating of series
//! ([`refresh_series`](crate::serie::refresh_series)).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::age_rating::{AgeRatingCreateDto, AgeRatingDto, AgeRatingUpdateDto};
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::auth::grantor::Grantor;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Rated};
use crate::logging::sanitize;
use crate::schema::{age_ratings, libraries, series, tags, users};
use crate::serie::{SeriesToRate, refresh_series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_series, visible_tags};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/age-ratings", get(list).post(create))
        .route("/api/age-ratings/{id}", axum::routing::put(update).delete(delete))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = age_ratings)]
struct AgeRating {
    id: i64,
    name: String,
    value: i64,
}

impl AgeRating {
    fn into_dto(self) -> AgeRatingDto {
        AgeRatingDto {
            id: self.id,
            name: self.name,
            // Stored from an `i32`.
            value: self.value.try_into().unwrap_or(i32::MAX),
        }
    }
}

fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<AgeRating> {
    age_ratings::table
        .find(id)
        .select(AgeRating::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::AgeRatingDoesNotExist))
}

#[utoipa::path(
    get,
    path = "/api/age-ratings",
    operation_id = "age_ratings_list",
    tag = "age_ratings",
    description = "Every age rating, by id.",
    responses((status = 200, body = Vec<AgeRatingDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<AgeRatingDto>>> {
    caller.allow(&state.features, Permission::ReadAgeRatings)?;
    let ratings = state
        .db
        .run(|connection| -> ApiResult<Vec<AgeRating>> {
            Ok(age_ratings::table
                .order(age_ratings::id)
                .select(AgeRating::as_select())
                .load(connection)?)
        })
        .await?;
    Ok(Json(ratings.into_iter().map(AgeRating::into_dto).collect()))
}

/// Returns the id of the new age rating. 400 for a blank name or a value below 0.
#[utoipa::path(
    post,
    path = "/api/age-ratings",
    operation_id = "age_ratings_create",
    tag = "age_ratings",
    description = "Returns the id of the new age rating. 400 for a blank name or a value below 0.",
    request_body = AgeRatingCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<AgeRatingCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.allow(&state.features, Permission::WriteAgeRatings)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidAgeRatingData));
    }
    state
        .change(
            move |connection| -> ApiResult<AgeRating> {
                Ok(diesel::insert_into(age_ratings::table)
                    .values((
                        age_ratings::name.eq(&wanted.name),
                        age_ratings::value.eq(i64::from(wanted.value)),
                    ))
                    .returning(AgeRating::as_returning())
                    .get_result(connection)?)
            },
            async move |state, rating| {
                let id = rating.id;
                tracing::info!(
                    "{} created age rating {id} ({}, {})",
                    caller.log_name(),
                    LogName::age_rating(id, sanitize(&rating.name)),
                    rating.value
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadAgeRatings),
                    Notification::AgeRatingCreated(rating.into_dto()),
                );
                (StatusCode::CREATED, Json(id))
            },
        )
        .await
}

/// A new value rerates every serie rated through its tags or library, hidden ones included. 404 for an unknown rating, 400
/// for a blank name or a value below 0, 403 for a value moved from or to above the caller's own rating (the owner
/// aside).
#[utoipa::path(
    put,
    path = "/api/age-ratings/{id}",
    operation_id = "age_ratings_update",
    tag = "age_ratings",
    description = "A new value rerates every serie rated through its tags or library, hidden ones included. 404 for an unknown rating, 400 for a blank name or a value below 0, 403 for a value moved from or to above the caller's own rating (the owner aside): the name alone may change.",
    params(("id" = i64, Path)),
    request_body = AgeRatingUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<AgeRatingUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteAgeRatings)?;
    let caller_id = caller.user_id();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let previous = find(connection, id)?.value;
                    if !wanted.is_valid() {
                        return Err(ApiError::bad_request(ErrorCode::InvalidAgeRatingData));
                    }
                    // A value is moved within the caller's reach only: lowering one above it would show them what it
                    // hides, raising one past it (their own, say) would show them what the ratings up to it hide.
                    let value = i64::from(wanted.value);
                    let grantor = Grantor::of(connection, caller_id)?;
                    if value != previous && !(grantor.reaches(previous) && grantor.reaches(value)) {
                        return Err(ApiError::forbidden());
                    }
                    let rating = diesel::update(age_ratings::table.find(id))
                        .set((
                            age_ratings::name.eq(&wanted.name),
                            age_ratings::value.eq(i64::from(wanted.value)),
                        ))
                        .returning(AgeRating::as_returning())
                        .get_result(connection)?;
                    if rating.value == previous {
                        return Ok((previous, rating, None));
                    }
                    // The highest of the tags and library of a serie may now be another rating.
                    let mut series_ids = refresh_series(connection, SeriesToRate::RatedThrough(id))?;
                    // The new value shows or hides everything rated with it, to readers of it rerated or not.
                    series_ids.extend(
                        visible_series(Visibility::Everything)
                            .filter(series::age_rating_id.eq(id))
                            .select(series::id)
                            .load::<i64>(connection)?,
                    );
                    series_ids.sort_unstable();
                    series_ids.dedup();
                    let libraries: Vec<(i64, String, chrono::DateTime<chrono::Utc>)> =
                        visible_libraries(Visibility::Everything)
                            .filter(libraries::age_rating_id.eq(id))
                            .select((libraries::id, libraries::name, libraries::creation))
                            .load(connection)?;
                    let tag_ids: Vec<i64> = visible_tags(Visibility::Everything)
                        .filter(tags::age_rating_id.eq(id))
                        .select(tags::id)
                        .load(connection)?;
                    Ok((previous, rating, Some((series_ids, tag_ids, libraries))))
                })
            },
            async move |state, (previous, rating, changes)| {
                tracing::info!(
                    "{} updated age rating {id} ({}), value {previous} -> {}",
                    caller.log_name(),
                    LogName::age_rating(id, sanitize(&rating.name)),
                    rating.value
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadAgeRatings),
                    Notification::AgeRatingUpdated(rating.into_dto()),
                );
                if let Some((series_ids, tag_ids, libraries)) = changes {
                    state.hub.series_updated(series_ids);
                    for tag in tag_ids {
                        state.hub.tag_updated(tag);
                    }
                    for (library, name, creation) in libraries {
                        state.hub.notify(
                            Audience::Rated {
                                permission: Permission::ReadLibraries,
                                content: Rated::Library(library),
                                hidden: Some(Notification::LibraryDeleted(library)),
                            },
                            Notification::LibraryUpdated(LibraryDto {
                                id: library,
                                name,
                                creation,
                                age_rating_id: Some(id),
                            }),
                        );
                    }
                }
                StatusCode::OK
            },
        )
        .await
}

/// 404 for an unknown rating, 409 `AgeRatingInUse` while a user, serie, tag or library has it.
#[utoipa::path(
    delete,
    path = "/api/age-ratings/{id}",
    operation_id = "age_ratings_delete",
    tag = "age_ratings",
    description = "404 for an unknown rating, 409 `AgeRatingInUse` while a user, serie, tag or library has it.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::DeleteAgeRatings)?;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<AgeRating> {
                    let rating = find(connection, id)?;
                    // Users would be deleted with it, and whatever it rates would silently become unrated.
                    let in_use = diesel::select(diesel::dsl::exists(users::table.filter(users::age_rating_id.eq(id))))
                        .get_result::<bool>(connection)?
                        || diesel::select(diesel::dsl::exists(
                            visible_series(Visibility::Everything).filter(series::age_rating_id.eq(id)),
                        ))
                        .get_result::<bool>(connection)?
                        || diesel::select(diesel::dsl::exists(
                            visible_tags(Visibility::Everything).filter(tags::age_rating_id.eq(id)),
                        ))
                        .get_result::<bool>(connection)?
                        || diesel::select(diesel::dsl::exists(
                            visible_libraries(Visibility::Everything).filter(libraries::age_rating_id.eq(id)),
                        ))
                        .get_result::<bool>(connection)?;
                    if in_use {
                        return Err(ApiError::conflict(ErrorCode::AgeRatingInUse));
                    }
                    diesel::delete(age_ratings::table.find(id)).execute(connection)?;
                    Ok(rating)
                })
            },
            async move |state, rating| {
                tracing::info!(
                    "{} deleted age rating {id} ({})",
                    caller.log_name(),
                    LogName::age_rating(id, sanitize(&rating.name))
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadAgeRatings),
                    Notification::AgeRatingDeleted(id),
                );
                StatusCode::NO_CONTENT
            },
        )
        .await
}
