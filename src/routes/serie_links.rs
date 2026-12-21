//! Which serie the chapters found in a folder of an uploader's disk go to (`api/serie-links`). A link is keyed by the
//! folder's path, sent as a query parameter as it holds slashes. Links to series hidden from the caller are neither
//! listed, re-pointed nor deleted.

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use diesel::dsl::max;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie_link::{SerieLinkCandidateDto, SerieLinkDto};
use manax_library::logging::LogName;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{alternative_titles, chapters, serie_links, series};
use crate::serie::is_visible;
use crate::state::AppState;
use crate::visibility::{visible_serie_ids, visible_series};

const MAX_CANDIDATES: usize = 20;

/// The shortest name that may match as part of another.
const MIN_PARTIAL_NAME_LENGTH: usize = 3;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/serie-links", get(list).put(set).delete(remove))
        .route("/api/serie-links/candidates", get(candidates))
}

/// A missing parameter is answered as unreadable JSON is.
fn parameter<'a>(query: &'a HashMap<String, String>, name: &str) -> ApiResult<&'a str> {
    query
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| ApiError::for_status(StatusCode::BAD_REQUEST))
}

#[utoipa::path(
    get,
    path = "/api/serie-links",
    operation_id = "serie_links_list",
    tag = "serie_links",
    description = "The upload folders linked to a serie the caller may see, by folder.",
    responses((status = 200, body = Vec<SerieLinkDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<SerieLinkDto>>> {
    caller.require(Permission::UploadChapter)?;
    let visibility = caller.visibility;
    let links = state
        .db
        .run(move |connection| -> ApiResult<Vec<(String, i64)>> {
            Ok(serie_links::table
                .filter(serie_links::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(serie_links::directory)
                .select((serie_links::directory, serie_links::serie_id))
                .load(connection)?)
        })
        .await?;
    Ok(Json(
        links
            .into_iter()
            .map(|(directory, serie_id)| SerieLinkDto { directory, serie_id })
            .collect(),
    ))
}

/// Creates the link of the folder or re-points it.
#[utoipa::path(
    put,
    path = "/api/serie-links",
    operation_id = "serie_links_set",
    tag = "serie_links",
    description = "Creates the link of the folder or re-points it.",
    request_body = SerieLinkDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set(State(state): State<AppState>, caller: Caller, Json(link): Json<SerieLinkDto>) -> ApiResult<()> {
    caller.require(Permission::UploadChapter)?;
    if !link.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidSerieLinkData));
    }
    let visibility = caller.visibility;
    let SerieLinkDto { directory, serie_id } = link.clone();
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                if !is_visible(connection, visibility, serie_id)? {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                let existing: Option<i64> = serie_links::table
                    .find(&directory)
                    .select(serie_links::serie_id)
                    .first(connection)
                    .optional()?;
                // A link to a serie the caller may not see is not theirs to re-point: they were never shown it.
                if let Some(existing) = existing
                    && !is_visible(connection, visibility, existing)?
                {
                    return Err(ApiError::conflict(ErrorCode::SerieLinkAlreadyExists));
                }
                diesel::replace_into(serie_links::table)
                    .values((
                        serie_links::directory.eq(&directory),
                        serie_links::serie_id.eq(serie_id),
                    ))
                    .execute(connection)?;
                Ok(())
            })
        })
        .await?;
    tracing::info!(
        "{} linked upload folder {} to serie {}",
        caller.log_name(),
        LogName::folder(sanitize(&link.directory)),
        link.serie_id
    );
    Ok(())
}

#[utoipa::path(
    delete,
    path = "/api/serie-links",
    operation_id = "serie_links_remove",
    tag = "serie_links",
    description = "Unlinks the folder given as `directory`. 404 when it has no link to a serie the caller may see.",
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    let directory = parameter(&query, "directory")?.to_owned();
    let visibility = caller.visibility;
    let removed = directory.clone();
    let serie_id = state
        .db
        .run(move |connection| -> ApiResult<Option<i64>> {
            Ok(diesel::delete(
                serie_links::table
                    .filter(serie_links::directory.eq(&removed))
                    .filter(serie_links::serie_id.eq_any(visible_serie_ids(visibility))),
            )
            .returning(serie_links::serie_id)
            .get_result(connection)
            .optional()?)
        })
        .await?
        .ok_or_else(|| ApiError::not_found(ErrorCode::SerieLinkDoesNotExist))?;
    tracing::info!(
        "{} removed the link of upload folder {} to serie {}",
        caller.log_name(),
        LogName::folder(sanitize(&directory)),
        serie_id
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Series the folder could be linked to: by its name and, with `firstChapter`, by which series end just before it.
/// Series matching by name come first, then by the chapter, then by title.
#[utoipa::path(
    get,
    path = "/api/serie-links/candidates",
    operation_id = "serie_links_candidates",
    tag = "serie_links",
    description = "Series the folder could be linked to: by its name and, with `firstChapter`, by which series end just before it. Series matching by name come first, then by the chapter, then by title.",
    responses((status = 200, body = Vec<SerieLinkCandidateDto>)),
    security(("bearer" = [])),
)]
async fn candidates(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<SerieLinkCandidateDto>>> {
    caller.require(Permission::UploadChapter)?;
    let name = normalize(parameter(&query, "directory")?);
    let first_chapter = query
        .get("firstChapter")
        .map(|number| number.parse::<u32>())
        .transpose()
        .map_err(|_| ApiError::for_status(StatusCode::BAD_REQUEST))?;
    let visibility = caller.visibility;
    let (titles, alternatives, last_chapters) = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let titles: Vec<(i64, String)> = visible_series(visibility)
                .select((series::id, series::title))
                .load(connection)?;
            let alternatives: Vec<(i64, String)> = alternative_titles::table
                .filter(alternative_titles::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((alternative_titles::serie_id, alternative_titles::name))
                .load(connection)?;
            let last_chapters: Vec<(i64, Option<i64>)> = chapters::table
                .group_by(chapters::serie_id)
                .select((chapters::serie_id, max(chapters::number)))
                .load(connection)?;
            Ok((titles, alternatives, last_chapters))
        })
        .await?;

    let mut scores: HashMap<i64, u8> = HashMap::new();
    for (id, title) in titles.iter().chain(&alternatives) {
        let score = scores.entry(*id).or_default();
        *score = (*score).max(name_score(&name, &normalize(title)));
    }
    let last_chapters: HashMap<i64, u32> = last_chapters
        .into_iter()
        .filter_map(|(id, number)| Some((id, u32::try_from(number?).ok()?)))
        .collect();
    let continued: HashSet<i64> = match first_chapter.and_then(|first| first.checked_sub(1)) {
        Some(previous) => last_chapters
            .iter()
            .filter(|(_, last)| **last == previous)
            .map(|(id, _)| *id)
            .collect(),
        None => HashSet::new(),
    };

    let mut best: Vec<(u8, String, SerieLinkCandidateDto)> = titles
        .into_iter()
        .filter_map(|(id, title)| {
            let name_score = scores.get(&id).copied().unwrap_or_default();
            let matches_chapter = continued.contains(&id);
            (name_score > 0 || matches_chapter).then(|| {
                let candidate = SerieLinkCandidateDto {
                    serie_id: id,
                    last_chapter: last_chapters.get(&id).copied(),
                    matches_name: name_score > 0,
                    matches_chapter,
                };
                (
                    name_score * 2 + u8::from(matches_chapter),
                    title.to_uppercase(),
                    candidate,
                )
            })
        })
        .collect();
    best.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(Json(
        best.into_iter()
            .take(MAX_CANDIDATES)
            .map(|(_, _, candidate)| candidate)
            .collect(),
    ))
}

/// 2 for the same name, 1 when the words of one are inside the other.
fn name_score(directory: &str, title: &str) -> u8 {
    if directory.is_empty() || title.is_empty() {
        return 0;
    }
    if directory == title {
        return 2;
    }
    if directory.chars().count().min(title.chars().count()) < MIN_PARTIAL_NAME_LENGTH {
        return 0;
    }
    let directory = format!(" {directory} ");
    let title = format!(" {title} ");
    u8::from(directory.contains(&title) || title.contains(&directory))
}

/// The words of the name (its letters and digits), lowercase, separated by one space.
fn normalize(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
