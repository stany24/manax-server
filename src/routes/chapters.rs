use std::path::PathBuf;

use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::permission::Permission;

use super::MAX_LOOKUP;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files::{self, PageError};
use crate::rate_limit::PagesPermit;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::visibility::visible_serie_ids;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chapters/lookup", post(lookup))
        .route("/api/chapters/{id}", get(one))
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

/// The size of every page, in page order, so a reader can lay the chapter out before any image arrives.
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

/// Pages are numbered from 0, in the natural order of their file names. Rate limited per address.
async fn page(
    _: PagesPermit,
    State(state): State<AppState>,
    caller: Caller,
    Path((id, number)): Path<(i64, usize)>,
) -> ApiResult<Response> {
    caller.require(Permission::ReadChapters)?;
    let path = chapter_file(&state, &caller, id).await?;
    let (bytes, media_type) = tokio::task::spawn_blocking(move || files::read_page(&path, number))
        .await?
        .map_err(|error| page_error(id, error))?;
    Ok(([(header::CONTENT_TYPE, HeaderValue::from_static(media_type))], bytes).into_response())
}
