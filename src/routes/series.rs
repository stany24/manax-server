use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::ReadDto;
use manax_library::dto::serie::{
    AlternativeTitleDto, SerieDto, SeriePersonDto, SerieRelationDto, SerieRelationType, Status,
};

use super::persons::serie_person_pairs;
use super::tags::serie_tag_pairs;
use super::{MAX_LOOKUP, serie_edit, serie_search};
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::schema::{alternative_titles, chapters, reads, save_points, serie_relations, series, similar_series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids, visible_series};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series", get(list).post(serie_edit::create))
        .route("/api/series/lookup", post(lookup))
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

/// What hangs off a serie in its DTO.
#[derive(Default)]
struct Links {
    alternative_titles: Vec<AlternativeTitleDto>,
    relations: Vec<SerieRelationDto>,
    similar_serie_ids: Vec<i64>,
    tag_ids: Vec<i64>,
    persons: Vec<SeriePersonDto>,
}

impl Serie {
    fn into_dto(self, chapter_count: i64, links: Links) -> SerieDto {
        SerieDto {
            id: self.id,
            persons: links.persons,
            tag_ids: links.tag_ids,
            library_id: self.library_id,
            title: self.title,
            description: self.description,
            status: status_of(self.status),
            creation: self.creation,
            last_modification: self.last_modification,
            age_rating_id: self.age_rating_id,
            is_age_rating_manual: self.is_age_rating_manual,
            alternative_titles: links.alternative_titles,
            relations: links.relations,
            similar_serie_ids: links.similar_serie_ids,
            chapter_count: chapter_count as i32,
        }
    }
}

pub(crate) fn status_of(stored: i32) -> Status {
    match stored {
        1 => Status::Completed,
        2 => Status::Hiatus,
        3 => Status::Cancelled,
        _ => Status::Ongoing,
    }
}

pub(crate) fn relation_type_of(stored: i32) -> SerieRelationType {
    match stored {
        0 => SerieRelationType::Prequel,
        2 => SerieRelationType::SideStory,
        3 => SerieRelationType::MainStory,
        4 => SerieRelationType::SpinOff,
        _ => SerieRelationType::Sequel,
    }
}

/// The alternative titles, relations, similar series, tags and credits (only with `credits`) of these series, links to
/// series and tags hidden from the caller left out.
fn load_links(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
    credits: bool,
) -> QueryResult<HashMap<i64, Links>> {
    let mut links: HashMap<i64, Links> = HashMap::new();
    let titles: Vec<(i64, i64, String, String)> = alternative_titles::table
        .filter(alternative_titles::serie_id.eq_any(ids))
        .order(alternative_titles::id)
        .select((
            alternative_titles::serie_id,
            alternative_titles::id,
            alternative_titles::name,
            alternative_titles::language,
        ))
        .load(connection)?;
    for (serie_id, id, name, language) in titles {
        links
            .entry(serie_id)
            .or_default()
            .alternative_titles
            .push(AlternativeTitleDto { id, name, language });
    }
    let relations: Vec<(i64, i64, i32)> = serie_relations::table
        .filter(serie_relations::serie_id.eq_any(ids))
        .filter(serie_relations::related_serie_id.eq_any(visible_serie_ids(visibility)))
        .order((serie_relations::serie_id, serie_relations::related_serie_id))
        .select((
            serie_relations::serie_id,
            serie_relations::related_serie_id,
            serie_relations::relation_type,
        ))
        .load(connection)?;
    for (serie_id, related_serie_id, relation_type) in relations {
        links.entry(serie_id).or_default().relations.push(SerieRelationDto {
            related_serie_id,
            relation_type: relation_type_of(relation_type),
        });
    }
    for (serie_id, similar_id) in similar_pairs(connection, visibility, ids)? {
        links.entry(serie_id).or_default().similar_serie_ids.push(similar_id);
    }
    for (serie_id, tag_id) in serie_tag_pairs(connection, visibility, ids)? {
        links.entry(serie_id).or_default().tag_ids.push(tag_id);
    }
    if credits {
        for (serie_id, credit) in serie_person_pairs(connection, ids)? {
            links.entry(serie_id).or_default().persons.push(credit);
        }
    }
    for serie in links.values_mut() {
        serie.similar_serie_ids.sort_unstable();
        serie.similar_serie_ids.dedup();
    }
    Ok(links)
}

/// `(serie, similar serie)` for these series, whichever way each pair is stored, hidden similar series left out.
pub(crate) fn similar_pairs(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<Vec<(i64, i64)>> {
    let mut pairs: Vec<(i64, i64)> = similar_series::table
        .filter(similar_series::serie_id.eq_any(ids))
        .filter(similar_series::similar_serie_id.eq_any(visible_serie_ids(visibility)))
        .select((similar_series::serie_id, similar_series::similar_serie_id))
        .load(connection)?;
    pairs.extend(
        similar_series::table
            .filter(similar_series::similar_serie_id.eq_any(ids))
            .filter(similar_series::serie_id.eq_any(visible_serie_ids(visibility)))
            .select((similar_series::similar_serie_id, similar_series::serie_id))
            .load::<(i64, i64)>(connection)?,
    );
    Ok(pairs)
}

/// The visible series of these ids, with their chapter counts. Unknown and hidden ids are left out, and so are the
/// links to hidden series. `credits`: whether the `Persons` feature is on; off, the series have no credits.
pub(crate) fn load_series(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
    credits: bool,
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
    let found_ids: Vec<i64> = found.iter().map(|serie| serie.id).collect();
    let mut links = load_links(connection, visibility, &found_ids, credits)?;
    Ok(found
        .into_iter()
        .map(|serie| {
            let count = counts.get(&serie.id).copied().unwrap_or(0);
            let links = links.remove(&serie.id).unwrap_or_default();
            serie.into_dto(count, links)
        })
        .collect())
}

pub(crate) fn is_visible(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> QueryResult<bool> {
    let found: Option<i64> = visible_series(visibility)
        .filter(series::id.eq(id))
        .select(series::id)
        .first(connection)
        .optional()?;
    Ok(found.is_some())
}

#[utoipa::path(
    get,
    path = "/api/series",
    operation_id = "series_list",
    tag = "series",
    description = "list",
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

#[utoipa::path(
    get,
    path = "/api/series/{id}",
    operation_id = "series_one",
    tag = "series",
    description = "one",
    params(("id" = i64, Path)),
    responses((status = 200, body = SerieDto)),
    security(("bearer" = [])),
)]
async fn one(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<SerieDto>> {
    caller.require(Permission::ReadSeries)?;
    let visibility = caller.visibility;
    let credits = state.features.is_enabled(FeatureType::Persons);
    let serie = state
        .db
        .run(move |connection| load_series(connection, visibility, &[id], credits).map_err(ApiError::from))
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
    description = "lookup",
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
    let visibility = caller.visibility;
    let credits = state.features.is_enabled(FeatureType::Persons);
    let series = state
        .db
        .run(move |connection| load_series(connection, visibility, &ids, credits).map_err(ApiError::from))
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
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let reads = state
        .db
        .run(move |connection| -> ApiResult<Vec<(i64, i64, DateTime<Utc>)>> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(reads::table
                .inner_join(chapters::table)
                .filter(chapters::serie_id.eq(id))
                .filter(reads::user_id.eq(user_id))
                .order(chapters::number)
                .select((reads::chapter_id, reads::page, reads::date))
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
enum Image {
    Poster,
    Banner,
}

#[utoipa::path(
    get,
    path = "/api/series/{id}/poster",
    operation_id = "series_poster",
    tag = "series",
    description = "poster",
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
    description = "banner",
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

async fn image(state: AppState, caller: Caller, id: i64, headers: HeaderMap, image: Image) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    if let Image::Banner = image {
        state.features.require(FeatureType::Banners)?;
    }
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
    let (path, missing) = match image {
        Image::Poster => (files::poster(&save_point, id), ErrorCode::SerieHasNoPoster),
        Image::Banner => (files::banner(&save_point, id), ErrorCode::SerieHasNoBanner),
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
