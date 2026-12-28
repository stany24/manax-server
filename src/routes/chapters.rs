use std::path::PathBuf;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{
    ChapterDto, ChapterTitleDto, MAX_CHAPTER_TITLES, PageSizeDto, SpecialChapterUpdateDto,
};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files::{self, PageError};
use crate::rate_limit::PagesPermit;
use crate::schema::every_chapter;
use crate::serie::{Chapter, MAX_LOOKUP, content, find_chapter};
use crate::state::AppState;
use crate::storage::serie_files;
use crate::visibility::visible_serie_ids;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chapters", get(list))
        .route("/api/chapters/lookup", post(lookup))
        .route("/api/chapters/titles", put(set_titles))
        .route("/api/chapters/specials/{id}", put(update_special))
        .route("/api/chapters/{id}", get(one).delete(delete))
        .route("/api/chapters/{id}/archive", get(archive))
        .route("/api/chapters/{id}/page-sizes", get(page_sizes))
        .route("/api/chapters/{id}/pages/{number}", get(page))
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
    let (visibility, specials) = (caller.visibility, state.features.specials());
    let ids = state
        .db
        .run(move |connection| -> ApiResult<Vec<i64>> {
            Ok(every_chapter::table
                .filter(every_chapter::special.le(specials))
                .filter(every_chapter::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(every_chapter::id)
                .select(every_chapter::id)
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
    description = "404 for a chapter of a serie hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 200, body = ChapterDto)),
    security(("bearer" = [])),
)]
async fn one(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<ChapterDto>> {
    caller.require(Permission::ReadChapters)?;
    let (visibility, specials) = (caller.visibility, state.features.specials());
    let chapter = state
        .db
        .run(move |connection| -> ApiResult<Chapter> {
            find_chapter(connection, visibility, specials, id)?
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
    let (visibility, specials) = (caller.visibility, state.features.specials());
    let chapters: Vec<Chapter> = state
        .db
        .run(move |connection| {
            every_chapter::table
                .filter(every_chapter::id.eq_any(ids))
                .filter(every_chapter::special.le(specials))
                .filter(every_chapter::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(Chapter::as_select())
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    Ok(Json(chapters.into_iter().map(Chapter::into_dto).collect()))
}

/// A missing or blank title removes the one there. The files and the dates stay as they are. Unknown and hidden ids are
/// left out, and so are special chapters.
#[utoipa::path(
    put,
    path = "/api/chapters/titles",
    operation_id = "chapters_set_titles",
    tag = "chapters",
    description = "At most 100 chapters, else 400 `TooManyChaptersRequested`. A missing or blank title removes the one there. The files and the dates stay as they are. Unknown and hidden ids are left out, and so are special chapters.",
    request_body = Vec<ChapterTitleDto>,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn set_titles(
    State(state): State<AppState>,
    caller: Caller,
    Json(titles): Json<Vec<ChapterTitleDto>>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    if titles.len() > MAX_CHAPTER_TITLES {
        return Err(ApiError::bad_request(ErrorCode::TooManyChaptersRequested));
    }
    content::set_chapter_titles(&state, &caller, titles).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn chapter_file(state: &AppState, caller: &Caller, id: i64) -> ApiResult<PathBuf> {
    let (visibility, specials) = (caller.visibility, state.features.specials());
    let (serie, file) = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let chapter = find_chapter(connection, visibility, specials, id)?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))?;
            Ok((
                serie_files::locate(connection, visibility, chapter.serie_id)?,
                chapter.file(),
            ))
        })
        .await?;
    Ok(serie.chapter(file, state.settings.current().archive_format))
}

/// Changes the title and the place of a special chapter. One that moves goes after those already there.
#[utoipa::path(
    put,
    path = "/api/chapters/specials/{id}",
    operation_id = "chapters_update_special",
    tag = "chapters",
    description = "Changes the title and the place of a special chapter. One that moves goes after those already there. 400 `InvalidChapterData` for a blank title, 403 `FeatureDisabled` without the `SpecialChapters` feature.",
    params(("id" = i64, Path)),
    request_body = SpecialChapterUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn update_special(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(update): Json<SpecialChapterUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    state.features.require(FeatureType::SpecialChapters)?;
    content::update_special(&state, &caller, id, update).await?;
    Ok(StatusCode::NO_CONTENT)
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
    responses((status = 200), (status = 206)),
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
    content::delete_chapter(&state, &caller, id).await?;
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
    sizes_of(&state, &caller, id).await.map(Json)
}

/// The size of every page of a chapter the caller may see: for the API and the web UI. 403 without `ReadChapters`.
pub(crate) async fn sizes_of(state: &AppState, caller: &Caller, id: i64) -> ApiResult<Vec<PageSizeDto>> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(state, caller, id).await?;
    tokio::task::spawn_blocking(move || files::page_sizes(&path))
        .await?
        .map_err(|error| page_error(id, error))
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
    serve_page(&state, &caller, id, number, headers).await
}

/// The page `number` of a chapter the caller may see, under the permit the route took: for the API and the web UI. 403
/// without `ReadChapters`.
pub(crate) async fn serve_page(
    state: &AppState,
    caller: &Caller,
    id: i64,
    number: usize,
    headers: HeaderMap,
) -> ApiResult<Response> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(state, caller, id).await?;
    let indexes = state.page_indexes.clone();
    tokio::task::spawn_blocking(move || files::serve_page(&path, number, &headers, &indexes))
        .await?
        .map_err(|error| page_error(id, error))
}
