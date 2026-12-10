//! Age ratings (the C# `AgeRatingController`), gated by the `AgeRating` feature, and the automatic rating of series
//! ([`refresh_series`]).

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::age_rating::{AgeRatingCreateDto, AgeRatingDto, AgeRatingUpdateDto};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use super::MAX_LOOKUP;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Rated};
use crate::logging::sanitize;
use crate::schema::{age_ratings, libraries, series, users};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_series};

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

/// The series whose automatic rating [`refresh_series`] brings up to date.
pub enum SeriesToRate<'a> {
    Ids(&'a [i64]),
    InLibrary(i64),
    /// Those with a library rated with it.
    RatedThrough(i64),
}

/// Brings the automatic age rating of the series up to date: the highest rating of their library (and tags, with
/// manax-server#13). Covers the series and libraries hidden from the caller, leaves those rated by hand alone, and
/// returns those whose rating changed.
pub fn refresh_series(connection: &mut SqliteConnection, which: SeriesToRate) -> QueryResult<Vec<i64>> {
    let query = visible_series(Visibility::Everything)
        .filter(series::is_age_rating_manual.eq(false))
        .select((series::id, series::age_rating_id, series::library_id));
    let query = match which {
        SeriesToRate::Ids(ids) => query.filter(series::id.eq_any(ids.to_vec())),
        SeriesToRate::InLibrary(library) => query.filter(series::library_id.eq(library)),
        SeriesToRate::RatedThrough(rating) => query.filter(
            series::library_id
                .eq_any(
                    visible_libraries(Visibility::Everything)
                        .filter(libraries::age_rating_id.eq(rating))
                        .select(libraries::id.nullable()),
                )
                .assume_not_null(),
        ),
    };
    let rated: Vec<(i64, Option<i64>, Option<i64>)> = query.load(connection)?;
    let mut library_ids: Vec<i64> = rated.iter().filter_map(|(_, _, library)| *library).collect();
    library_ids.sort_unstable();
    library_ids.dedup();
    let mut library_ratings = HashMap::new();
    for chunk in library_ids.chunks(MAX_LOOKUP) {
        let loaded: Vec<(i64, Option<i64>)> = visible_libraries(Visibility::Everything)
            .filter(libraries::id.eq_any(chunk.to_vec()))
            .select((libraries::id, libraries::age_rating_id))
            .load(connection)?;
        library_ratings.extend(loaded);
    }

    // The series to change, by their new rating.
    let mut changes: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
    for (id, current, library) in rated {
        let computed = library.and_then(|library| library_ratings.get(&library).copied().flatten());
        if computed != current {
            changes.entry(computed).or_default().push(id);
        }
    }
    let mut changed = Vec::new();
    for (rating, ids) in changes {
        for chunk in ids.chunks(MAX_LOOKUP) {
            diesel::update(series::table.filter(series::id.eq_any(chunk.to_vec())))
                .set(series::age_rating_id.eq(rating))
                .execute(connection)?;
        }
        changed.extend(ids);
    }
    changed.sort_unstable();
    Ok(changed)
}

fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<AgeRating> {
    age_ratings::table
        .find(id)
        .select(AgeRating::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::AgeRatingDoesNotExist))
}

async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<AgeRatingDto>>> {
    caller.require(Permission::ReadAgeRatings)?;
    state.features.require(FeatureType::AgeRating)?;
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
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<AgeRatingCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::WriteAgeRatings)?;
    state.features.require(FeatureType::AgeRating)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidAgeRatingData));
    }
    let rating = state
        .db
        .run(move |connection| -> ApiResult<AgeRating> {
            Ok(diesel::insert_into(age_ratings::table)
                .values((
                    age_ratings::name.eq(&wanted.name),
                    age_ratings::value.eq(i64::from(wanted.value)),
                ))
                .returning(AgeRating::as_returning())
                .get_result(connection)?)
        })
        .await?;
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
    Ok((StatusCode::CREATED, Json(id)))
}

/// A new value rerates every serie rated through its library, hidden ones included. 404 for an unknown rating, 400
/// for a blank name or a value below 0.
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<AgeRatingUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteAgeRatings)?;
    state.features.require(FeatureType::AgeRating)?;
    let (previous, rating, changes) = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<_> {
                let previous = find(connection, id)?.value;
                if !wanted.is_valid() {
                    return Err(ApiError::bad_request(ErrorCode::InvalidAgeRatingData));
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
                Ok((previous, rating, Some((series_ids, libraries))))
            })
        })
        .await?;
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
    if let Some((series_ids, libraries)) = changes {
        state.hub.series_updated(series_ids);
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
    Ok(StatusCode::OK)
}

/// 404 for an unknown rating, 409 `AgeRatingInUse` while a user, serie or library has it.
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteAgeRatings)?;
    state.features.require(FeatureType::AgeRating)?;
    let rating = state
        .db
        .run(move |connection| {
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
                        visible_libraries(Visibility::Everything).filter(libraries::age_rating_id.eq(id)),
                    ))
                    .get_result::<bool>(connection)?;
                if in_use {
                    return Err(ApiError::conflict(ErrorCode::AgeRatingInUse));
                }
                diesel::delete(age_ratings::table.find(id)).execute(connection)?;
                Ok(rating)
            })
        })
        .await?;
    tracing::info!(
        "{} deleted age rating {id} ({})",
        caller.log_name(),
        LogName::age_rating(id, sanitize(&rating.name))
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadAgeRatings),
        Notification::AgeRatingDeleted(id),
    );
    Ok(StatusCode::NO_CONTENT)
}
