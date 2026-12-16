//! Reading history of the signed-in user (`api/me/history`), kept apart from reads: one row per chapter and user, with
//! when it was read last and the total time spent on it. Listed as one entry per serie, the chapter read last.
//! Removing hides the rows and keeps their time for the statistics.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::action::Action;
use manax_library::dto::history::HistoryEntryDto;
use manax_library::dto::permission::Permission;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::schema::{chapters, history};
use crate::serie::Chapter;
use crate::state::AppState;
use crate::visibility::visible_serie_ids;

const MAX_ENTRIES: i64 = 100;
/// The most one report adds: the reader reports far more often than this.
const MAX_REPORT_SECONDS: u32 = 3600;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/history", get(list).delete(clear))
        .route("/api/me/history/{serie_id}", delete(remove))
}

/// Adds a report to the history: the chapter is listed again, read last at the latest date reported.
pub(super) fn record(
    connection: &mut SqliteConnection,
    user_id: i64,
    chapter_id: i64,
    date: DateTime<Utc>,
    seconds: u32,
) -> QueryResult<()> {
    let existing: Option<(DateTime<Utc>, i64)> = history::table
        .find((chapter_id, user_id))
        .select((history::date, history::seconds))
        .first(connection)
        .optional()?;
    let (last, total) = existing.unwrap_or((date, 0));
    diesel::replace_into(history::table)
        .values((
            history::chapter_id.eq(chapter_id),
            history::user_id.eq(user_id),
            history::date.eq(last.max(date)),
            history::seconds.eq(total.saturating_add(i64::from(seconds.min(MAX_REPORT_SECONDS)))),
            history::listed.eq(true),
        ))
        .execute(connection)?;
    Ok(())
}

/// The series the caller read, last read first, each with the chapter read last. `before` gives the older entries.
#[utoipa::path(
    get,
    path = "/api/me/history",
    operation_id = "history_list",
    tag = "history",
    description = "The series the caller read, last read first, each with the chapter read last. `before` gives the older entries.",
    responses((status = 200, body = Vec<HistoryEntryDto>)),
    security(("bearer" = [])),
)]
async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<HistoryEntryDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let invalid = || ApiError::for_status(StatusCode::BAD_REQUEST);
    let count = match query.get("count") {
        Some(count) => count.parse::<i64>().map_err(|_| invalid())?,
        None => 20,
    }
    .clamp(1, MAX_ENTRIES) as usize;
    let before = query
        .get("before")
        .map(|date| DateTime::parse_from_rfc3339(date).map_err(|_| invalid()))
        .transpose()?
        .map(|date| date.to_utc());
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let entries = state
        .db
        .run(move |connection| -> ApiResult<Vec<HistoryEntryDto>> {
            let mut rows: Vec<(i64, i64, i64, DateTime<Utc>)> = history::table
                .inner_join(chapters::table)
                .filter(history::user_id.eq(user_id))
                .filter(history::listed.eq(true))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((chapters::serie_id, chapters::number, history::chapter_id, history::date))
                .load(connection)?;
            // Latest first, the furthest chapter first among those of one date: each serie is its first row.
            rows.sort_by(|a, b| b.3.cmp(&a.3).then(b.1.cmp(&a.1)).then(b.0.cmp(&a.0)));
            let mut series = HashSet::new();
            let picked: Vec<(i64, DateTime<Utc>)> = rows
                .into_iter()
                .filter(|&(serie_id, ..)| series.insert(serie_id))
                // After the pick: a serie already listed must not come back with an older chapter.
                .filter(|&(.., date)| before.is_none_or(|before| date < before))
                .take(count)
                .map(|(_, _, chapter_id, date)| (chapter_id, date))
                .collect();

            let mut chapters: HashMap<i64, Chapter> = chapters::table
                .filter(chapters::id.eq_any(picked.iter().map(|&(id, _)| id)))
                .select(Chapter::as_select())
                .load(connection)?
                .into_iter()
                .map(|chapter| (chapter.id, chapter))
                .collect();
            Ok(picked
                .into_iter()
                .filter_map(|(id, date)| {
                    let chapter = chapters.remove(&id)?.into_dto();
                    Some(HistoryEntryDto { chapter, date })
                })
                .collect())
        })
        .await?;
    Ok(Json(entries))
}

/// Takes a serie out of the caller's history. The time spent on it still counts. Nothing to do is not an error.
#[utoipa::path(
    delete,
    path = "/api/me/history/{serie_id}",
    operation_id = "history_remove",
    tag = "history",
    description = "Takes a serie out of the caller's history. The time spent on it still counts. Nothing to do is not an error.",
    params(("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove(State(state): State<AppState>, caller: Caller, Path(serie_id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteChapterRead)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| -> ApiResult<usize> {
            let of_serie = chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(chapters::id);
            Ok(diesel::update(
                history::table
                    .filter(history::user_id.eq(user_id))
                    .filter(history::chapter_id.eq_any(of_serie)),
            )
            .set(history::listed.eq(false))
            .execute(connection)?)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Clears the caller's whole history, series hidden from them included. The time spent still counts.
#[utoipa::path(
    delete,
    path = "/api/me/history",
    operation_id = "history_clear",
    tag = "history",
    description = "Clears the caller's whole history, series hidden from them included. The time spent still counts.",
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn clear(State(state): State<AppState>, caller: Caller) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteChapterRead)?;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| -> ApiResult<usize> {
            Ok(diesel::update(history::table.filter(history::user_id.eq(user_id)))
                .set(history::listed.eq(false))
                .execute(connection)?)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
