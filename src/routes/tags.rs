//! Tags. A tag is age-rated itself: one hidden from the caller is not found, and is left out
//! of the series they get. Names are unique across the hidden ones too. The series not rated by hand follow the
//! highest rating of their tags and library.

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::tag::{TagCreateDto, TagDto, TagUpdateDto};
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Rated};
use crate::logging::sanitize;
use crate::schema::{age_ratings, serie_tags, tags};
use crate::serie::{SeriesToRate, Tag, load_tag, refresh_series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_tags};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/tags", get(list).post(create))
        .route("/api/tags/{id}", get(read).put(update).delete(delete))
}

fn find_visible(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> ApiResult<Tag> {
    visible_tags(visibility)
        .filter(tags::id.eq(id))
        .select(Tag::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::TagDoesNotExist))
}

/// Whether a tag other than `except` has the name, hidden ones included.
fn name_taken(connection: &mut SqliteConnection, name: &str, except: Option<i64>) -> QueryResult<bool> {
    let mut query = visible_tags(Visibility::Everything).filter(tags::name.eq(name));
    if let Some(id) = except {
        query = query.filter(tags::id.ne(id));
    }
    diesel::select(diesel::dsl::exists(query)).get_result(connection)
}

/// The series with the tag, hidden ones included.
fn tagged(connection: &mut SqliteConnection, id: i64) -> QueryResult<Vec<i64>> {
    serie_tags::table
        .filter(serie_tags::tag_id.eq(id))
        .order(serie_tags::serie_id)
        .select(serie_tags::serie_id)
        .load(connection)
}

#[utoipa::path(
    get,
    path = "/api/tags",
    operation_id = "tags_list",
    tag = "tags",
    description = "The ids of the tags the caller may see.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadTags)?;
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(visible_tags(visibility)
                .select(tags::id)
                .order(tags::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

#[utoipa::path(
    get,
    path = "/api/tags/{id}",
    operation_id = "tags_read",
    tag = "tags",
    description = "404 for a tag hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 200, body = TagDto)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<TagDto>> {
    caller.require(Permission::ReadTags)?;
    let visibility = caller.visibility;
    let tag = state
        .db
        .run(move |connection| -> ApiResult<_> {
            load_tag(connection, visibility, id)?.ok_or_else(|| ApiError::not_found(ErrorCode::TagDoesNotExist))
        })
        .await?;
    Ok(Json(tag))
}

/// Returns the id of the new tag, unrated. 400 for a blank name, 409 when another tag has it.
#[utoipa::path(
    post,
    path = "/api/tags",
    operation_id = "tags_create",
    tag = "tags",
    description = "Returns the id of the new tag, unrated. 400 for a blank name, 409 when another tag has it.",
    request_body = TagCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<TagCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::WriteTags)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidTagData));
    }
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Tag> {
                    if name_taken(connection, &wanted.name, None)? {
                        return Err(ApiError::conflict(ErrorCode::TagAlreadyExists));
                    }
                    diesel::insert_into(tags::table)
                        .values((tags::name.eq(&wanted.name), tags::color_argb.eq(wanted.color_argb)))
                        .returning(Tag::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::TagAlreadyExists))
                })
            },
            async move |state, tag| {
                let id = tag.id;
                tracing::info!(
                    "{} created tag {id} ({})",
                    caller.log_name(),
                    LogName::tag(id, sanitize(&tag.name))
                );
                state.hub.notify(
                    Audience::Rated {
                        permission: Permission::ReadTags,
                        content: Rated::Tag(id),
                        hidden: None,
                    },
                    Notification::TagCreated(tag.into_dto(Vec::new())),
                );
                (
                    StatusCode::CREATED,
                    [(header::LOCATION, format!("/api/tags/{id}"))],
                    Json(id),
                )
            },
        )
        .await
}

/// An unknown age rating leaves it unrated; a new one rerates its series, hidden ones included. 400 for a blank name,
/// 404 for a tag hidden from the caller, 409 when another tag has the name.
#[utoipa::path(
    put,
    path = "/api/tags/{id}",
    operation_id = "tags_update",
    tag = "tags",
    description = "An unknown age rating leaves it unrated; a new one rerates its series, hidden ones included. 400 for a blank name, 404 for a tag hidden from the caller, 409 when another tag has the name.",
    params(("id" = i64, Path)),
    request_body = TagUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<TagUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteTags)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let previous = find_visible(connection, visibility, id)?;
                    if !wanted.is_valid() {
                        return Err(ApiError::bad_request(ErrorCode::InvalidTagData));
                    }
                    if name_taken(connection, &wanted.name, Some(id))? {
                        return Err(ApiError::conflict(ErrorCode::TagAlreadyExists));
                    }
                    let rating = match wanted.age_rating_id {
                        Some(rating) => age_ratings::table
                            .find(rating)
                            .select(age_ratings::id)
                            .first::<i64>(connection)
                            .optional()?,
                        None => None,
                    };
                    diesel::update(tags::table.find(id))
                        .set((
                            tags::name.eq(&wanted.name),
                            tags::color_argb.eq(wanted.color_argb),
                            tags::age_rating_id.eq(rating),
                        ))
                        .execute(connection)
                        .map_err(ApiError::taken(ErrorCode::TagAlreadyExists))?;
                    // Only once the tag's rating is stored can the series be rated from it.
                    let rerated = refresh_series(connection, SeriesToRate::Tagged(id))?;
                    // A new rating shows or hides the tag in each of its series, rerated or not.
                    let series_ids = if rating == previous.age_rating_id {
                        rerated
                    } else {
                        tagged(connection, id)?
                    };
                    Ok((wanted.name, series_ids))
                })
            },
            async move |state, (name, series_ids)| {
                tracing::info!(
                    "{} updated tag {id} ({})",
                    caller.log_name(),
                    LogName::tag(id, sanitize(&name))
                );
                state.hub.tag_updated(id);
                state.hub.series_updated(series_ids);
                StatusCode::OK
            },
        )
        .await
}

/// Removes it from every serie, hidden ones included, which are rerated. 404 for a tag hidden from the caller.
#[utoipa::path(
    delete,
    path = "/api/tags/{id}",
    operation_id = "tags_delete",
    tag = "tags",
    description = "Removes it from every serie, hidden ones included, which are rerated. 404 for a tag hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteTags)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let tag = find_visible(connection, visibility, id)?;
                    let series_ids = tagged(connection, id)?;
                    // Its links to the series go along.
                    diesel::delete(tags::table.find(id)).execute(connection)?;
                    // The tag may have been what rated them.
                    refresh_series(connection, SeriesToRate::Ids(&series_ids))?;
                    Ok((tag, series_ids))
                })
            },
            async move |state, (tag, series_ids)| {
                tracing::info!(
                    "{} deleted tag {id} ({}) from {} series",
                    caller.log_name(),
                    LogName::tag(id, sanitize(&tag.name)),
                    series_ids.len()
                );
                state
                    .hub
                    .notify(Audience::Permission(Permission::ReadTags), Notification::TagDeleted(id));
                // Every tagged serie lost it, rerated or not.
                state.hub.series_updated(series_ids);
                StatusCode::NO_CONTENT
            },
        )
        .await
}
