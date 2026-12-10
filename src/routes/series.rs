use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{SerieDto, Status};

use super::MAX_LOOKUP;
use crate::auth::Caller;
use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series", get(list))
        .route("/api/series/lookup", post(lookup))
        .route("/api/series/{id}", get(one))
        .route("/api/series/{id}/chapters", get(chapter_ids))
        .route("/api/series/{id}/poster", get(poster))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = series, check_for_backend(diesel::sqlite::Sqlite))]
struct Serie {
    id: i64,
    library_id: Option<i64>,
    age_rating_id: Option<i64>,
    is_age_rating_manual: bool,
    title: String,
    description: String,
    status: i32,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

impl Serie {
    fn into_dto(self, chapter_count: i64) -> SerieDto {
        SerieDto {
            id: self.id,
            persons: Vec::new(),
            tag_ids: Vec::new(),
            library_id: self.library_id,
            title: self.title,
            description: self.description,
            status: match self.status {
                1 => Status::Completed,
                2 => Status::Hiatus,
                3 => Status::Cancelled,
                _ => Status::Ongoing,
            },
            creation: self.creation,
            last_modification: self.last_modification,
            age_rating_id: self.age_rating_id,
            is_age_rating_manual: self.is_age_rating_manual,
            alternative_titles: Vec::new(),
            relations: Vec::new(),
            similar_serie_ids: Vec::new(),
            chapter_count: chapter_count as i32,
        }
    }
}

/// The visible series of these ids, with their chapter counts. Unknown and hidden ids are left out.
pub(crate) fn load_series(
    connection: &mut Connection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<Vec<SerieDto>> {
    let found: Vec<Serie> = visible_series(visibility)
        .filter(series::id.eq_any(ids))
        .select(Serie::as_select())
        .load(connection)?;
    let counts: HashMap<i64, i64> = chapters::table
        .filter(chapters::serie_id.eq_any(found.iter().map(|serie| serie.id)))
        .group_by(chapters::serie_id)
        .select((chapters::serie_id, count_star()))
        .load::<(i64, i64)>(connection)?
        .into_iter()
        .collect();
    Ok(found
        .into_iter()
        .map(|serie| {
            let count = counts.get(&serie.id).copied().unwrap_or(0);
            serie.into_dto(count)
        })
        .collect())
}

fn is_visible(connection: &mut Connection, visibility: Visibility, id: i64) -> QueryResult<bool> {
    let found: Option<i64> = visible_series(visibility)
        .filter(series::id.eq(id))
        .select(series::id)
        .first(connection)
        .optional()?;
    Ok(found.is_some())
}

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

async fn one(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<SerieDto>> {
    caller.require(Permission::ReadSeries)?;
    let visibility = caller.visibility;
    let serie = state
        .db
        .run(move |connection| load_series(connection, visibility, &[id]).map_err(ApiError::from))
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))?;
    Ok(Json(serie))
}

async fn lookup(
    State(state): State<AppState>,
    caller: Caller,
    Json(ids): Json<Vec<i64>>,
) -> ApiResult<Json<Vec<SerieDto>>> {
    caller.require(Permission::ReadSeries)?;
    if ids.len() > MAX_LOOKUP {
        return Err(ApiError::bad_request(ErrorCode::TooManySeriesRequested));
    }
    let visibility = caller.visibility;
    let series = state
        .db
        .run(move |connection| load_series(connection, visibility, &ids).map_err(ApiError::from))
        .await?;
    Ok(Json(series))
}

/// By number.
async fn chapter_ids(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadChapters)?;
    let visibility = caller.visibility;
    let ids = state
        .db
        .run(move |connection| -> ApiResult<Vec<i64>> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(chapters::table
                .filter(chapters::serie_id.eq(id))
                .order(chapters::number)
                .select(chapters::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

async fn poster(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    let visibility = caller.visibility;
    let save_point: String = state
        .db
        .run(move |connection| -> ApiResult<String> {
            visible_series(visibility)
                .inner_join(save_points::table)
                .filter(series::id.eq(id))
                .select(save_points::path)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))
        })
        .await?;
    match files::serve_image(&files::poster(&save_point, id), &headers).await {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(ApiError::not_found(ErrorCode::SerieHasNoPoster)),
        Err(error) => {
            tracing::error!(serie = id, %error, "unreadable poster");
            Err(ApiError::internal())
        }
    }
}
