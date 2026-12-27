//! The categories of the signed-in user (`api/me/categories`), by the rules of [`crate::categories`].

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use manax_library::dto::batch::{BatchResultDto, SeriesCategoriesDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::{UserCategoryCreateDto, UserCategoryDto, UserCategoryUpdateDto};

use crate::auth::Caller;
use crate::categories::{self, categories_of};
use crate::error::ApiResult;
use crate::state::AppState;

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
    let id = categories::create(&state, &caller, wanted).await?;
    Ok((StatusCode::CREATED, Json(id)))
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
    categories::rename(&state, &caller, id, wanted).await?;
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
    categories::delete(&state, &caller, id).await?;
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
    categories::order(&state, &caller, ids).await?;
    Ok(StatusCode::OK)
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
    Ok(Json(categories::change_series(&state, &caller, change).await?))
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
    categories::add_serie(&state, &caller, id, serie_id).await?;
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
    categories::remove_serie(&state, &caller, id, serie_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
