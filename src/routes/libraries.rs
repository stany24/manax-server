//! Libraries. A library is age-rated itself: one hidden from the caller is not found.
//! Names are unique across the hidden ones too. Its series not rated by hand follow its rating.

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::library::{LibraryCreateDto, LibraryDto, LibraryUpdateDto};
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Rated};
use crate::logging::sanitize;
use crate::schema::{age_ratings, libraries, series};
use crate::serie::{SeriesToRate, refresh_series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_series};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/libraries", get(list).post(create))
        .route("/api/libraries/{id}", get(read).put(update).delete(delete))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = libraries)]
struct Library {
    id: i64,
    name: String,
    creation: DateTime<Utc>,
    age_rating_id: Option<i64>,
}

impl Library {
    fn into_dto(self) -> LibraryDto {
        LibraryDto {
            id: self.id,
            name: self.name,
            creation: self.creation,
            age_rating_id: self.age_rating_id,
        }
    }
}

fn find_visible(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> ApiResult<Library> {
    visible_libraries(visibility)
        .filter(libraries::id.eq(id))
        .select(Library::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::LibraryDoesNotExist))
}

/// Whether a library other than `except` has the name, hidden ones included.
fn name_taken(connection: &mut SqliteConnection, name: &str, except: Option<i64>) -> QueryResult<bool> {
    let mut query = visible_libraries(Visibility::Everything).filter(libraries::name.eq(name));
    if let Some(id) = except {
        query = query.filter(libraries::id.ne(id));
    }
    diesel::select(diesel::dsl::exists(query)).get_result(connection)
}

/// The rating if it exists, else none.
fn existing_rating(connection: &mut SqliteConnection, rating: Option<i64>) -> QueryResult<Option<i64>> {
    match rating {
        Some(rating) => age_ratings::table
            .find(rating)
            .select(age_ratings::id)
            .first(connection)
            .optional(),
        None => Ok(None),
    }
}

#[utoipa::path(
    get,
    path = "/api/libraries",
    operation_id = "libraries_list",
    tag = "libraries",
    description = "The ids of the libraries the caller may see.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadLibraries)?;
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(visible_libraries(visibility)
                .select(libraries::id)
                .order(libraries::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

#[utoipa::path(
    get,
    path = "/api/libraries/{id}",
    operation_id = "libraries_read",
    tag = "libraries",
    description = "404 for a library hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 200, body = LibraryDto)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<LibraryDto>> {
    caller.require(Permission::ReadLibraries)?;
    let visibility = caller.visibility;
    let library = state
        .db
        .run(move |connection| find_visible(connection, visibility, id))
        .await?;
    Ok(Json(library.into_dto()))
}

/// Returns the id of the new library. 400 for a blank name, 409 when another library has it.
#[utoipa::path(
    post,
    path = "/api/libraries",
    operation_id = "libraries_create",
    tag = "libraries",
    description = "Returns the id of the new library. 400 for a blank name, 409 when another library has it.",
    request_body = LibraryCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<LibraryCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::WriteLibraries)?;
    if wanted.name.trim().is_empty() {
        return Err(ApiError::bad_request(ErrorCode::InvalidLibraryData));
    }
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Library> {
                    if name_taken(connection, &wanted.name, None)? {
                        return Err(ApiError::conflict(ErrorCode::LibraryAlreadyExists));
                    }
                    let rating = existing_rating(connection, wanted.age_rating_id)?;
                    diesel::insert_into(libraries::table)
                        .values((
                            libraries::name.eq(&wanted.name),
                            libraries::creation.eq(Utc::now()),
                            libraries::age_rating_id.eq(rating),
                        ))
                        .returning(Library::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::LibraryAlreadyExists))
                })
            },
            async move |state, library| {
                let id = library.id;
                tracing::info!(
                    "{} created library {id} ({})",
                    caller.log_name(),
                    LogName::library(id, sanitize(&library.name))
                );
                state.hub.notify(
                    Audience::Rated {
                        permission: Permission::ReadLibraries,
                        content: Rated::Library(id),
                        hidden: None,
                    },
                    Notification::LibraryCreated(library.into_dto()),
                );
                (
                    StatusCode::CREATED,
                    [(header::LOCATION, format!("/api/libraries/{id}"))],
                    Json(id),
                )
            },
        )
        .await
}

/// 400 for a blank name, 404 for a library hidden from the caller, 409 when another library has the name.
#[utoipa::path(
    put,
    path = "/api/libraries/{id}",
    operation_id = "libraries_update",
    tag = "libraries",
    description = "400 for a blank name, 404 for a library hidden from the caller, 409 when another library has the name.",
    params(("id" = i64, Path)),
    request_body = LibraryUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<LibraryUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteLibraries)?;
    if wanted.name.trim().is_empty() {
        return Err(ApiError::bad_request(ErrorCode::InvalidLibraryData));
    }
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let previous = find_visible(connection, visibility, id)?;
                    if name_taken(connection, &wanted.name, Some(id))? {
                        return Err(ApiError::conflict(ErrorCode::LibraryAlreadyExists));
                    }
                    let rating = existing_rating(connection, wanted.age_rating_id)?;
                    let library = diesel::update(libraries::table.find(id))
                        .set((libraries::name.eq(&wanted.name), libraries::age_rating_id.eq(rating)))
                        .returning(Library::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::LibraryAlreadyExists))?;
                    // Only once the library's rating is stored can the series be rated from it.
                    let rerated = refresh_series(connection, SeriesToRate::InLibrary(id))?;
                    // A new rating shows or hides the library in each of its series, rerated or not.
                    let series_ids: Vec<i64> = if rating == previous.age_rating_id {
                        rerated
                    } else {
                        // Hidden ones included: their readers may see the library.
                        visible_series(Visibility::Everything)
                            .filter(series::library_id.eq(id))
                            .select(series::id)
                            .load(connection)?
                    };
                    Ok((library, series_ids))
                })
            },
            async move |state, (library, series_ids)| {
                tracing::info!(
                    "{} updated library {id} ({})",
                    caller.log_name(),
                    LogName::library(id, sanitize(&library.name))
                );
                state.hub.notify(
                    Audience::Rated {
                        permission: Permission::ReadLibraries,
                        content: Rated::Library(id),
                        hidden: Some(Notification::LibraryDeleted(id)),
                    },
                    Notification::LibraryUpdated(library.into_dto()),
                );
                state.hub.series_updated(series_ids);
                StatusCode::OK
            },
        )
        .await
}

/// Its series are kept, without a library. 404 for a library hidden from the caller.
#[utoipa::path(
    delete,
    path = "/api/libraries/{id}",
    operation_id = "libraries_delete",
    tag = "libraries",
    description = "Its series are kept, without a library. 404 for a library hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteLibraries)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let library = find_visible(connection, visibility, id)?;
                    // Hidden ones included: they lose it all the same.
                    let orphans: Vec<i64> = diesel::update(series::table.filter(series::library_id.eq(id)))
                        .set(series::library_id.eq(None::<i64>))
                        .returning(series::id)
                        .get_results(connection)?;
                    diesel::delete(libraries::table.find(id)).execute(connection)?;
                    // They may have taken their age rating from the library.
                    refresh_series(connection, SeriesToRate::Ids(&orphans))?;
                    Ok((library, orphans))
                })
            },
            async move |state, (library, orphans)| {
                tracing::info!(
                    "{} deleted library {id} ({}), {} series left without one",
                    caller.log_name(),
                    LogName::library(id, sanitize(&library.name)),
                    orphans.len()
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadLibraries),
                    Notification::LibraryDeleted(id),
                );
                // Every serie of the library lost it.
                state.hub.series_updated(orphans);
                StatusCode::NO_CONTENT
            },
        )
        .await
}
