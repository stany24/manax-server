use std::path::PathBuf;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use super::MAX_LOOKUP;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files::{self, PageError};
use crate::hub::Audience;
use crate::issues;
use crate::rate_limit::PagesPermit;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::visibility::visible_serie_ids;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chapters", get(list))
        .route("/api/chapters/lookup", post(lookup))
        .route("/api/chapters/{id}", get(one).delete(delete))
        .route("/api/chapters/{id}/archive", get(archive))
        .route("/api/chapters/{id}/page-sizes", get(page_sizes))
        .route("/api/chapters/{id}/pages/{number}", get(page))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = chapters, check_for_backend(diesel::sqlite::Sqlite))]
pub(crate) struct Chapter {
    pub(crate) id: i64,
    pub(crate) serie_id: i64,
    pub(crate) number: i64,
    title: Option<String>,
    pub(crate) number_of_pages: i64,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

impl Chapter {
    pub(crate) fn into_dto(self) -> ChapterDto {
        ChapterDto {
            id: self.id,
            serie_id: self.serie_id,
            number: self.number as u32,
            title: self.title,
            number_of_pages: self.number_of_pages as u32,
            creation: self.creation,
            last_modification: self.last_modification,
        }
    }
}

/// The ids of every chapter the caller may see.
#[utoipa::path(
    get,
    path = "/api/chapters",
    operation_id = "chapters_list",
    tag = "chapters",
    description = "The ids of every chapter the caller may see.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadChapters)?;
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| -> ApiResult<Vec<i64>> {
            Ok(chapters::table
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(chapters::id)
                .select(chapters::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

#[utoipa::path(
    get,
    path = "/api/chapters/{id}",
    operation_id = "chapters_one",
    tag = "chapters",
    description = "one",
    params(("id" = i64, Path)),
    responses((status = 200, body = ChapterDto)),
    security(("bearer" = [])),
)]
async fn one(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<ChapterDto>> {
    caller.require(Permission::ReadChapters)?;
    let visibility = caller.visibility;
    let chapter = state
        .db
        .run(move |connection| -> ApiResult<Chapter> {
            chapters::table
                .find(id)
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(Chapter::as_select())
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    Ok(Json(chapter.into_dto()))
}

/// Unknown and hidden ids are left out.
#[utoipa::path(
    post,
    path = "/api/chapters/lookup",
    operation_id = "chapters_lookup",
    tag = "chapters",
    description = "Unknown and hidden ids are left out.",
    request_body = Vec<i64>,
    responses((status = 200, body = Vec<ChapterDto>)),
    security(("bearer" = [])),
)]
async fn lookup(
    State(state): State<AppState>,
    caller: Caller,
    Json(ids): Json<Vec<i64>>,
) -> ApiResult<Json<Vec<ChapterDto>>> {
    caller.require(Permission::ReadChapters)?;
    if ids.len() > MAX_LOOKUP {
        return Err(ApiError::bad_request(ErrorCode::TooManyChaptersRequested));
    }
    let visibility = caller.visibility;
    let chapters: Vec<Chapter> = state
        .db
        .run(move |connection| {
            chapters::table
                .filter(chapters::id.eq_any(&ids))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(Chapter::as_select())
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    Ok(Json(chapters.into_iter().map(Chapter::into_dto).collect()))
}

async fn chapter_file(state: &AppState, caller: &Caller, id: i64) -> ApiResult<PathBuf> {
    let visibility = caller.visibility;
    let (save_point, serie_id, number) = state
        .db
        .run(move |connection| -> ApiResult<(String, i64, i64)> {
            chapters::table
                .inner_join(series::table.inner_join(save_points::table))
                .filter(chapters::id.eq(id))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((save_points::path, series::id, chapters::number))
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    Ok(files::chapter(
        &save_point,
        serie_id,
        number,
        state.settings.current().archive_format,
    ))
}

fn page_error(chapter: i64, error: PageError) -> ApiError {
    match error {
        PageError::NoFile => ApiError::not_found(ErrorCode::ChapterFileDoesNotExist),
        PageError::NoPage => ApiError::not_found(ErrorCode::PageDoesNotExist),
        PageError::Unreadable(reason) => {
            tracing::error!(chapter, reason, "unreadable chapter file");
            ApiError::internal()
        }
    }
}

/// The cbz itself, with ranges and ETag revalidation. Rate limited per address, like the pages.
#[utoipa::path(
    get,
    path = "/api/chapters/{id}/archive",
    operation_id = "chapters_archive",
    tag = "chapters",
    description = "The cbz itself, with ranges and ETag revalidation. Rate limited per address, like the pages.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub(super) async fn archive(
    _: PagesPermit,
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(&state, &caller, id).await?;
    files::serve_file(&path, "application/x-cbz", &headers)
        .await
        .map_err(|error| page_error(id, error.into()))?
        .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterFileDoesNotExist))
}

/// With its file. 503 `ServerBusy` while the serie folder is held.
#[utoipa::path(
    delete,
    path = "/api/chapters/{id}",
    operation_id = "chapters_delete",
    tag = "chapters",
    description = "With its file. 503 `ServerBusy` while the serie folder is held.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteChapters)?;
    let visibility = caller.visibility;
    let serie_id: i64 = state
        .db
        .run(move |connection| -> ApiResult<i64> {
            chapters::table
                .find(id)
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(chapters::serie_id)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    let _folder = state.serie_folders.hold(serie_id).await?;
    // Looked up once the folder is held: the serie may have moved to another save point meanwhile.
    let path = chapter_file(&state, &caller, id).await?;
    let number: i64 = state
        .db
        .run(move |connection| -> ApiResult<i64> {
            diesel::delete(chapters::table.find(id))
                .returning(chapters::number)
                .get_result(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::error!(
            chapter = id,
            %error,
            "deleting {} failed",
            LogName::path(path.to_string_lossy())
        ),
    }
    tracing::info!(
        "{} deleted chapter {number} of serie {serie_id} ({id})",
        caller.log_name()
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadChapters),
        Notification::ChapterRemoved(id),
    );
    issues::serie_changed(&state, serie_id).await;
    state.hub.series_updated(vec![serie_id]);
    Ok(StatusCode::NO_CONTENT)
}

/// The size of every page, in page order, so a reader can lay the chapter out before any image arrives.
#[utoipa::path(
    get,
    path = "/api/chapters/{id}/page-sizes",
    operation_id = "chapters_page_sizes",
    tag = "chapters",
    description = "The size of every page, in page order, so a reader can lay the chapter out before any image arrives.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<PageSizeDto>)),
    security(("bearer" = [])),
)]
async fn page_sizes(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<PageSizeDto>>> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(&state, &caller, id).await?;
    let sizes = tokio::task::spawn_blocking(move || files::page_sizes(&path))
        .await?
        .map_err(|error| page_error(id, error))?;
    Ok(Json(sizes))
}

/// Pages are numbered from 0, in the natural order of their file names, and revalidated against their chapter file.
/// Rate limited per address.
#[utoipa::path(
    get,
    path = "/api/chapters/{id}/pages/{number}",
    operation_id = "chapters_page",
    tag = "chapters",
    description = "Pages are numbered from 0, in the natural order of their file names. Rate limited per address. \
        ETag and Last-Modified are those of the chapter file: 304 when the client's copy is current.",
    params(("id" = i64, Path), ("number" = i32, Path)),
    responses((status = 200), (status = 304)),
    security(("bearer" = [])),
)]
pub(super) async fn page(
    _: PagesPermit,
    State(state): State<AppState>,
    caller: Caller,
    Path((id, number)): Path<(i64, usize)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(&state, &caller, id).await?;
    let indexes = state.page_indexes.clone();
    tokio::task::spawn_blocking(move || files::serve_page(&path, number, &headers, &indexes))
        .await?
        .map_err(|error| page_error(id, error))
}
