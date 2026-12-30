use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::LatestChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::ReadDto;
use manax_library::dto::serie::SerieDto;

use super::{narrowed, serie_edit, serie_search};
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::schema::{chapters, every_chapter, every_read, series};
use crate::serie::{MAX_LOOKUP, is_visible, latest_chapters, load_series};
use crate::state::AppState;
use crate::storage::serie_files;
use crate::visibility::visible_series;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series", get(list).post(serie_edit::create))
        .route("/api/series/lookup", post(lookup))
        .route("/api/series/latest-chapters", get(latest))
        .route("/api/series/search", post(serie_search::search))
        .route(
            "/api/series/{id}",
            get(one).put(serie_edit::update).delete(serie_edit::delete),
        )
        .route("/api/series/{id}/relations", put(serie_edit::set_relations))
        .route("/api/series/{id}/chapters", get(chapter_ids))
        .route("/api/series/{id}/chapter-numbers", get(chapter_numbers))
        .route("/api/series/{id}/reads", get(reads))
        .route("/api/series/{id}/poster", get(poster))
        .route("/api/series/{id}/banner", get(banner))
}

#[utoipa::path(
    get,
    path = "/api/series",
    operation_id = "series_list",
    tag = "series",
    description = "The ids of the series the caller may see.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadSeries)?;
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| {
            visible_series(visibility)
                .select(series::id)
                .order(series::id)
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    Ok(Json(ids))
}

/// The most series `latest-chapters` answers: each is a variable of a query.
const MAX_LATEST: i64 = 10_000;

#[utoipa::path(
    get,
    path = "/api/series/latest-chapters",
    operation_id = "series_latest_chapters",
    tag = "series",
    description = "The visible series that got a chapter last, the newest first, each with the number of that chapter.",
    params(
        ("count" = Option<i64>, Query, description = "How many series, 20 by default, 10000 at most"),
        ("maxAgeRating" = Option<i64>, Query, description = "The value of an age rating: series rated above it are left out before the count, unrated ones stay. Ignored while the AgeRating feature is off."),
    ),
    responses((status = 200, body = Vec<LatestChapterDto>)),
    security(("bearer" = [])),
)]
async fn latest(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<LatestChapterDto>>> {
    caller.require(Permission::ReadSeries)?;
    caller.require(Permission::ReadChapters)?;
    let count = match query.get("count") {
        Some(count) => count
            .parse::<i64>()
            .map_err(|_| ApiError::for_status(StatusCode::BAD_REQUEST))?,
        None => 20,
    }
    .clamp(1, MAX_LATEST);
    let visibility = narrowed(&state, &caller, &query)?;
    let latest = state
        .db
        .run(move |connection| latest_chapters(connection, visibility, count).map_err(ApiError::from))
        .await?;
    Ok(Json(latest))
}

#[utoipa::path(
    get,
    path = "/api/series/{id}",
    operation_id = "series_one",
    tag = "series",
    description = "404 for a serie hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 200, body = SerieDto)),
    security(("bearer" = [])),
)]
async fn one(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<SerieDto>> {
    caller.require(Permission::ReadSeries)?;
    let context = caller.read_context(&state.features);
    let serie = state
        .db
        .run(move |connection| load_series(connection, &context, &[id]).map_err(ApiError::from))
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))?;
    Ok(Json(serie))
}

#[utoipa::path(
    post,
    path = "/api/series/lookup",
    operation_id = "series_lookup",
    tag = "series",
    description = "At most 1000 ids (400 `TooManySeriesRequested`). Unknown and hidden ids are left out.",
    request_body = Vec<i64>,
    responses((status = 200, body = Vec<SerieDto>)),
    security(("bearer" = [])),
)]
async fn lookup(
    State(state): State<AppState>,
    caller: Caller,
    Json(ids): Json<Vec<i64>>,
) -> ApiResult<Json<Vec<SerieDto>>> {
    caller.require(Permission::ReadSeries)?;
    if ids.len() > MAX_LOOKUP {
        return Err(ApiError::bad_request(ErrorCode::TooManySeriesRequested));
    }
    let context = caller.read_context(&state.features);
    let series = state
        .db
        .run(move |connection| load_series(connection, &context, &ids).map_err(ApiError::from))
        .await?;
    Ok(Json(series))
}

/// By number.
#[utoipa::path(
    get,
    path = "/api/series/{id}/chapters",
    operation_id = "series_chapter_ids",
    tag = "series",
    description = "By number.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn chapter_ids(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadChapters)?;
    let specials = state.features.specials();
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| -> ApiResult<Vec<i64>> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(every_chapter::table
                .filter(every_chapter::serie_id.eq(id))
                .filter(every_chapter::special.le(specials))
                .order((every_chapter::place, every_chapter::position))
                .select(every_chapter::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

/// By number.
#[utoipa::path(
    get,
    path = "/api/series/{id}/chapter-numbers",
    operation_id = "series_chapter_numbers",
    tag = "series",
    description = "By number.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn chapter_numbers(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadChapters)?;
    let visibility = caller.visibility;
    let numbers = state
        .db
        .run(move |connection| -> ApiResult<Vec<i64>> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(chapters::table
                .filter(chapters::serie_id.eq(id))
                .order(chapters::number)
                .select(chapters::number)
                .load(connection)?)
        })
        .await?;
    Ok(Json(numbers))
}

/// How far the caller read each chapter of the serie, one per chapter started.
#[utoipa::path(
    get,
    path = "/api/series/{id}/reads",
    operation_id = "series_reads",
    tag = "series",
    description = "How far the caller read each chapter of the serie, one per chapter started.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<ReadDto>)),
    security(("bearer" = [])),
)]
async fn reads(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<Vec<ReadDto>>> {
    caller.require(Permission::ReadChapterRead)?;
    let specials = state.features.specials();
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let reads = state
        .db
        .run(move |connection| -> ApiResult<Vec<(i64, i64, DateTime<Utc>)>> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(every_read::table
                .filter(every_read::serie_id.eq(id))
                .filter(every_read::user_id.eq(user_id))
                .filter(every_read::special.le(specials))
                .order((every_read::place, every_read::position))
                .select((every_read::chapter_id, every_read::page, every_read::date))
                .load(connection)?)
        })
        .await?;
    Ok(Json(
        reads
            .into_iter()
            .map(|(chapter_id, page, date)| ReadDto {
                chapter_id,
                page: page as u32,
                date,
                user_id,
            })
            .collect(),
    ))
}

#[derive(Clone, Copy)]
pub(crate) enum Image {
    Poster,
    Banner,
}

#[utoipa::path(
    get,
    path = "/api/series/{id}/poster",
    operation_id = "series_poster",
    tag = "series",
    description = "Revalidated by ETag. 404 for a hidden serie, or `SerieHasNoPoster`.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub(super) async fn poster(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    image(state, caller, id, headers, Image::Poster).await
}

#[utoipa::path(
    get,
    path = "/api/series/{id}/banner",
    operation_id = "series_banner",
    tag = "series",
    description = "Revalidated by ETag. 404 for a hidden serie, or `SerieHasNoBanner`.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn banner(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    image(state, caller, id, headers, Image::Banner).await
}

pub(crate) async fn image(
    state: AppState,
    caller: Caller,
    id: i64,
    headers: HeaderMap,
    image: Image,
) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    if let Image::Banner = image {
        state.features.require(FeatureType::Banners)?;
    }
    let visibility = caller.visibility;
    let serie = state
        .db
        .run(move |connection| serie_files::locate(connection, visibility, id))
        .await?;
    let (path, missing) = match image {
        Image::Poster => (serie.poster(), ErrorCode::SerieHasNoPoster),
        Image::Banner => (serie.banner(), ErrorCode::SerieHasNoBanner),
    };
    match files::serve_image(&path, &headers).await {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(ApiError::not_found(missing)),
        Err(error) => {
            tracing::error!(serie = id, %error, "unreadable {}", match image {
                Image::Poster => "poster",
                Image::Banner => "banner",
            });
            Err(ApiError::internal())
        }
    }
}
