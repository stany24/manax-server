//! The categories the signed-in user sorts series in (`api/me/categories`). Each user
//! has their own and never sees those of another: someone else's is a category that does not exist. Names are unique
//! among the categories of a user.

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, MAX_BATCH_SERIES, SeriesCategoriesDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::{UserCategoryCreateDto, UserCategoryDto, UserCategoryUpdateDto};

use crate::auth::Caller;
use crate::batch;
use crate::error::{ApiError, ApiResult};
use crate::schema::{series, user_categories, user_category_series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids, visible_series};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/categories", get(list).post(create))
        .route("/api/me/categories/order", put(order))
        .route("/api/me/categories/series", post(change_series))
        .route("/api/me/categories/{id}", put(rename).delete(delete))
        .route(
            "/api/me/categories/{id}/series/{serie_id}",
            put(add_serie).delete(remove_serie),
        )
}

/// The category of the user, or 404.
fn find(connection: &mut SqliteConnection, user_id: i64, id: i64) -> ApiResult<()> {
    let found = diesel::select(diesel::dsl::exists(
        user_categories::table
            .filter(user_categories::id.eq(id))
            .filter(user_categories::user_id.eq(user_id)),
    ))
    .get_result::<bool>(connection)?;
    if found {
        Ok(())
    } else {
        Err(ApiError::not_found(ErrorCode::UserCategoryDoesNotExist))
    }
}

/// The caller's categories in their order, each with its series in the order they were added, hidden ones left out.
#[utoipa::path(
    get,
    path = "/api/me/categories",
    operation_id = "user_categories_list",
    tag = "user_categories",
    description = "The caller's categories in their order, each with its series in the order they were added, hidden ones left out.",
    responses((status = 200, body = Vec<UserCategoryDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<UserCategoryDto>>> {
    caller.allow(&state.features, Permission::ReadMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    let categories = state
        .db
        .run(move |connection| -> ApiResult<Vec<UserCategoryDto>> {
            Ok(categories_of(connection, user_id, visibility)?)
        })
        .await?;
    Ok(Json(categories))
}

/// The user's categories in their order, each with its series in the order they were added, the ones `visibility`
/// hides left out. The API's list and the web UI's page both read through it.
pub(crate) fn categories_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
) -> QueryResult<Vec<UserCategoryDto>> {
    let categories: Vec<(i64, String, i32)> = user_categories::table
        .filter(user_categories::user_id.eq(user_id))
        .order((user_categories::order, user_categories::id))
        .select((user_categories::id, user_categories::name, user_categories::order))
        .load(connection)?;
    let ids: Vec<i64> = categories.iter().map(|category| category.0).collect();
    let entries: Vec<(i64, i64)> = user_category_series::table
        .filter(user_category_series::user_category_id.eq_any(ids))
        .filter(user_category_series::serie_id.eq_any(visible_serie_ids(visibility)))
        .order((user_category_series::added, user_category_series::serie_id))
        .select((user_category_series::user_category_id, user_category_series::serie_id))
        .load(connection)?;
    Ok(categories
        .into_iter()
        .map(|(id, name, order)| UserCategoryDto {
            id,
            name,
            order,
            serie_ids: entries
                .iter()
                .filter(|entry| entry.0 == id)
                .map(|entry| entry.1)
                .collect(),
        })
        .collect())
}

/// Returns the id of the new category, placed after the others. 400 for a blank or too long name, 409 when taken.
#[utoipa::path(
    post,
    path = "/api/me/categories",
    operation_id = "user_categories_create",
    tag = "user_categories",
    description = "Returns the id of the new category, placed after the others. 400 for a blank or too long name, 409 when taken.",
    request_body = UserCategoryCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<UserCategoryCreateDto>,
) -> ApiResult<impl IntoResponse> {
    let id = create_category(&state, &caller, wanted).await?;
    Ok((StatusCode::CREATED, Json(id)))
}

/// Creates a category of the caller after their others and returns its id, for the API and the web UI.
pub(crate) async fn create_category(
    state: &AppState,
    caller: &Caller,
    wanted: UserCategoryCreateDto,
) -> ApiResult<i64> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
    }
    let user_id = caller.user_id();
    let name = wanted.name.trim().to_owned();
    let id = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<i64> {
                let last: Option<i32> = user_categories::table
                    .filter(user_categories::user_id.eq(user_id))
                    .select(diesel::dsl::max(user_categories::order))
                    .first(connection)?;
                diesel::insert_into(user_categories::table)
                    .values((
                        user_categories::user_id.eq(user_id),
                        user_categories::name.eq(&name),
                        user_categories::order.eq(last.map_or(0, |last| last + 1)),
                    ))
                    .returning(user_categories::id)
                    .get_result(connection)
                    .map_err(ApiError::taken(ErrorCode::UserCategoryAlreadyExists))
            })
        })
        .await?;
    tracing::info!("{} created category {id}", caller.log_name());
    Ok(id)
}

/// 404 for a category that is not the caller's, 400 for a blank or too long name, 409 when taken.
#[utoipa::path(
    put,
    path = "/api/me/categories/{id}",
    operation_id = "user_categories_rename",
    tag = "user_categories",
    description = "404 for a category that is not the caller's, 400 for a blank or too long name, 409 when taken.",
    params(("id" = i64, Path)),
    request_body = UserCategoryUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn rename(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<UserCategoryUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                if !wanted.is_valid() {
                    return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
                }
                diesel::update(user_categories::table.find(id))
                    .set(user_categories::name.eq(wanted.name.trim()))
                    .execute(connection)
                    .map_err(ApiError::taken(ErrorCode::UserCategoryAlreadyExists))?;
                Ok(())
            })
        })
        .await?;
    tracing::info!("{} renamed category {id}", caller.log_name());
    Ok(StatusCode::OK)
}

/// The series stay where they are: only their place in the category goes, hidden ones too.
#[utoipa::path(
    delete,
    path = "/api/me/categories/{id}",
    operation_id = "user_categories_delete",
    tag = "user_categories",
    description = "The series stay where they are: only their place in the category goes, hidden ones too.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    let deleted = state
        .db
        .run(move |connection| -> ApiResult<usize> {
            Ok(diesel::delete(
                user_categories::table
                    .filter(user_categories::id.eq(id))
                    .filter(user_categories::user_id.eq(user_id)),
            )
            .execute(connection)?)
        })
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found(ErrorCode::UserCategoryDoesNotExist));
    }
    tracing::info!("{} deleted category {id}", caller.log_name());
    Ok(StatusCode::NO_CONTENT)
}

/// Takes the ids of all the caller's categories, each once, in their new order. 400 for any other list.
#[utoipa::path(
    put,
    path = "/api/me/categories/order",
    operation_id = "user_categories_order",
    tag = "user_categories",
    description = "Takes the ids of all the caller's categories, each once, in their new order. 400 for any other list.",
    request_body = Vec<i64>,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn order(State(state): State<AppState>, caller: Caller, Json(ids): Json<Vec<i64>>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                let stored: HashSet<i64> = user_categories::table
                    .filter(user_categories::user_id.eq(user_id))
                    .select(user_categories::id)
                    .load::<i64>(connection)?
                    .into_iter()
                    .collect();
                // A list missing one would leave it with an order clashing with another.
                if ids.len() != stored.len() || ids.iter().copied().collect::<HashSet<_>>() != stored {
                    return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
                }
                for (place, id) in ids.iter().enumerate() {
                    diesel::update(user_categories::table.find(id))
                        .set(user_categories::order.eq(i32::try_from(place).unwrap_or(i32::MAX)))
                        .execute(connection)?;
                }
                Ok(())
            })
        })
        .await?;
    Ok(StatusCode::OK)
}

/// Puts many series in some of the caller's categories and takes them out of others, for the API and the web UI.
pub(crate) async fn categorize(
    state: &AppState,
    caller: &Caller,
    change: SeriesCategoriesDto,
) -> ApiResult<BatchResultDto> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    let SeriesCategoriesDto {
        serie_ids,
        add_category_ids: added,
        remove_category_ids: removed,
    } = change;
    let ids = batch::serie_ids(serie_ids, MAX_BATCH_SERIES)?;
    if (added.is_empty() && removed.is_empty()) || added.iter().any(|id| removed.contains(id)) {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<BatchResultDto> {
                for &category in added.iter().chain(&removed) {
                    find(connection, user_id, category)?;
                }
                let (found, failed) = batch::visible(connection, visibility, &ids)?;
                let now = Utc::now();
                for &category in &added {
                    for &serie_id in &found {
                        diesel::insert_into(user_category_series::table)
                            .values((
                                user_category_series::user_category_id.eq(category),
                                user_category_series::serie_id.eq(serie_id),
                                user_category_series::added.eq(now),
                            ))
                            .on_conflict_do_nothing()
                            .execute(connection)?;
                    }
                }
                diesel::delete(
                    user_category_series::table
                        .filter(user_category_series::user_category_id.eq_any(&removed))
                        .filter(user_category_series::serie_id.eq_any(&found)),
                )
                .execute(connection)?;
                Ok(BatchResultDto { failed })
            })
        })
        .await
}

/// Puts many series in categories and takes them out of others.
#[utoipa::path(
    post,
    path = "/api/me/categories/series",
    operation_id = "user_categories_change_series",
    tag = "user_categories",
    description = "Puts the series in the categories added and takes them out of those removed; they stay as they are in the others. At most 100 series. 404 `UserCategoryDoesNotExist` for a category that is not the caller's. The series unknown or hidden are answered, the others are done.",
    request_body = SeriesCategoriesDto,
    responses((status = 200, body = BatchResultDto)),
    security(("bearer" = [])),
)]
async fn change_series(
    State(state): State<AppState>,
    caller: Caller,
    Json(change): Json<SeriesCategoriesDto>,
) -> ApiResult<Json<BatchResultDto>> {
    Ok(Json(categorize(&state, &caller, change).await?))
}

/// Does nothing when the serie is in it. 404 for a category that is not the caller's, or a serie that does not exist
/// or is hidden from them.
#[utoipa::path(
    put,
    path = "/api/me/categories/{id}/series/{serie_id}",
    operation_id = "user_categories_add_serie",
    tag = "user_categories",
    description = "Does nothing when the serie is in it. 404 for a category that is not the caller's, or a serie that does not exist or is hidden from them.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn add_serie(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, serie_id)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                let visible = diesel::select(diesel::dsl::exists(
                    visible_series(visibility).filter(series::id.eq(serie_id)),
                ))
                .get_result::<bool>(connection)?;
                if !visible {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                diesel::insert_into(user_category_series::table)
                    .values((
                        user_category_series::user_category_id.eq(id),
                        user_category_series::serie_id.eq(serie_id),
                        user_category_series::added.eq(Utc::now()),
                    ))
                    .on_conflict_do_nothing()
                    .execute(connection)?;
                Ok(())
            })
        })
        .await?;
    Ok(StatusCode::OK)
}

/// Does nothing when the serie is not in it. 404 for a category that is not the caller's. A serie hidden from the
/// caller stays, as it stays out of the list.
#[utoipa::path(
    delete,
    path = "/api/me/categories/{id}/series/{serie_id}",
    operation_id = "user_categories_remove_serie",
    tag = "user_categories",
    description = "Does nothing when the serie is not in it. 404 for a category that is not the caller's. A serie hidden from the caller stays, as it stays out of the list.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove_serie(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, serie_id)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                diesel::delete(
                    user_category_series::table
                        .filter(user_category_series::user_category_id.eq(id))
                        .filter(user_category_series::serie_id.eq(serie_id))
                        .filter(user_category_series::serie_id.eq_any(visible_serie_ids(visibility))),
                )
                .execute(connection)?;
                Ok(())
            })
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
