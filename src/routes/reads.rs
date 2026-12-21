//! Reading progress of the signed-in user (`api/me`). One row per chapter and user; `page` is the 0-based page the
//! reader stopped on, so a chapter is finished at its number of pages minus 1. A finished read is final until it is
//! deleted. Reads of chapters hidden from the caller are neither read nor changed.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::action::Action;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{
    ChapterProgress, ContinueReadingDto, ReadCreateDto, ReadDto, SerieProgressDto, is_finished, last_page,
    reading_position,
};
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::routes::history;
use crate::schema::{chapters, reads};
use crate::serie::Chapter;
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

const MAX_CONTINUE_READING: i64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/continue-reading", get(continue_reading))
        .route("/api/me/progress", get(progress))
        .route("/api/me/reads", post(read))
        .route("/api/me/reads/before/{id}", post(read_previous))
        .route("/api/me/reads/{id}", delete(unread))
}

/// A stored page or count of pages, as the library's finished-chapter rule takes it. Neither is negative.
pub(crate) fn unsigned(column: i64) -> u32 {
    u32::try_from(column).unwrap_or(0)
}

/// The visible chapter's serie, number and number of pages.
fn visible_chapter(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> ApiResult<(i64, i64, i64)> {
    chapters::table
        .find(id)
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((chapters::serie_id, chapters::number, chapters::number_of_pages))
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
}

fn store(
    connection: &mut SqliteConnection,
    user_id: i64,
    chapter_id: i64,
    page: i64,
    date: DateTime<Utc>,
) -> ApiResult<ReadDto> {
    diesel::insert_into(reads::table)
        .values((
            reads::chapter_id.eq(chapter_id),
            reads::user_id.eq(user_id),
            reads::page.eq(page),
            reads::date.eq(date),
        ))
        .on_conflict((reads::chapter_id, reads::user_id))
        .do_update()
        .set((reads::page.eq(page), reads::date.eq(date)))
        .execute(connection)?;
    Ok(ReadDto {
        chapter_id,
        page: page as u32,
        date,
        user_id,
    })
}

/// Replaces the page reached before, unless the chapter was already finished. A date later than now is now.
/// Without `mark` it also enters the history, with its `seconds`, finished chapter or not.
#[utoipa::path(
    post,
    path = "/api/me/reads",
    operation_id = "reads_read",
    tag = "reads",
    description = "Replaces the page reached before, unless the chapter was already finished. A date later than now is now. Without `mark` it also enters the history, with its `seconds`, finished chapter or not.",
    request_body = ReadCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller, Json(create): Json<ReadCreateDto>) -> ApiResult<()> {
    caller.require(Permission::WriteChapterRead)?;
    record(&state, caller.visibility, caller.user_id(), create).await
}

/// The rules of `POST api/me/reads`, for the API and the web UI alike: the caller's permission is checked before.
pub(crate) async fn record(
    state: &AppState,
    visibility: Visibility,
    user_id: i64,
    create: ReadCreateDto,
) -> ApiResult<()> {
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Option<ReadDto>> {
                    let (_, _, pages) = visible_chapter(connection, visibility, create.chapter_id)?;
                    let pages = unsigned(pages);
                    let existing: Option<i64> = reads::table
                        .find((create.chapter_id, user_id))
                        .select(reads::page)
                        .first(connection)
                        .optional()?;
                    let now = Utc::now();
                    let date = create.date.filter(|date| *date < now).unwrap_or(now);
                    if !create.mark {
                        history::record(connection, user_id, create.chapter_id, date, create.seconds)?;
                    }
                    // A finished chapter stays finished, with the date it was read on, until it is marked as unread.
                    if existing.is_some_and(|page| is_finished(unsigned(page), pages)) {
                        return Ok(None);
                    }
                    let page = i64::from(create.page.min(last_page(pages)));
                    store(connection, user_id, create.chapter_id, page, date).map(Some)
                })
            },
            async move |state, read| {
                if let Some(read) = read {
                    state
                        .hub
                        .notify(Audience::User(user_id), Notification::ReadCreated(read));
                }
            },
        )
        .await
}

/// Finishes every chapter of the serie numbered before this one. Finished ones keep the date they were read on.
#[utoipa::path(
    post,
    path = "/api/me/reads/before/{id}",
    operation_id = "reads_read_previous",
    tag = "reads",
    description = "Finishes every chapter of the serie numbered before this one. Finished ones keep the date they were read on.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn read_previous(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<()> {
    caller.require(Permission::WriteChapterRead)?;
    record_before(&state, caller.visibility, caller.user_id(), id).await
}

/// The rules of `POST api/me/reads/before/{id}`, for the API and the web UI alike.
pub(crate) async fn record_before(state: &AppState, visibility: Visibility, user_id: i64, id: i64) -> ApiResult<()> {
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Vec<ReadDto>> {
                    let (serie_id, number, _) = visible_chapter(connection, visibility, id)?;
                    let previous: Vec<(i64, i64, Option<i64>)> = chapters::table
                        .left_join(reads::table.on(reads::chapter_id.eq(chapters::id).and(reads::user_id.eq(user_id))))
                        .filter(chapters::serie_id.eq(serie_id))
                        .filter(chapters::number.lt(number))
                        .order(chapters::number)
                        .select((chapters::id, chapters::number_of_pages, reads::page.nullable()))
                        .load(connection)?;
                    let now = Utc::now();
                    let mut changed = Vec::new();
                    for (chapter_id, pages, page) in previous {
                        let pages = unsigned(pages);
                        if page.is_some_and(|page| is_finished(unsigned(page), pages)) {
                            continue;
                        }
                        changed.push(store(
                            connection,
                            user_id,
                            chapter_id,
                            i64::from(last_page(pages)),
                            now,
                        )?);
                    }
                    Ok(changed)
                })
            },
            async move |state, changed| {
                for read in changed {
                    state
                        .hub
                        .notify(Audience::User(user_id), Notification::ReadCreated(read));
                }
            },
        )
        .await
}

/// Forgets how far the caller read the chapter. Nothing to do is not an error.
#[utoipa::path(
    delete,
    path = "/api/me/reads/{id}",
    operation_id = "reads_unread",
    tag = "reads",
    description = "Forgets how far the caller read the chapter. Nothing to do is not an error.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn unread(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteChapterRead)?;
    forget(&state, caller.visibility, caller.user_id(), id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The rules of `DELETE api/me/reads/{id}`, for the API and the web UI alike.
pub(crate) async fn forget(state: &AppState, visibility: Visibility, user_id: i64, id: i64) -> ApiResult<()> {
    state
        .change(
            move |connection| -> ApiResult<usize> {
                Ok(diesel::delete(
                    reads::table
                        .filter(reads::chapter_id.eq(id))
                        .filter(reads::user_id.eq(user_id))
                        .filter(
                            reads::chapter_id.eq_any(
                                chapters::table
                                    .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                                    .select(chapters::id),
                            ),
                        ),
                )
                .execute(connection)?)
            },
            async move |state, deleted| {
                if deleted > 0 {
                    state.hub.notify(Audience::User(user_id), Notification::ReadDeleted(id));
                }
            },
        )
        .await
}

/// The series the caller is reading, last read first, each with the first unfinished chapter numbered at or after
/// the one read last. Where the caller is in a serie is the chapter read last, even an earlier one read again; of
/// chapters marked together (same date) the furthest. A serie with nothing left to read from there is finished.
#[utoipa::path(
    get,
    path = "/api/me/continue-reading",
    operation_id = "reads_continue_reading",
    tag = "reads",
    description = "The series the caller is reading, last read first, each with the first unfinished chapter numbered at or after the one read last. Where the caller is in a serie is the chapter read last, even an earlier one read again; of chapters marked together (same date) the furthest. A serie with nothing left to read from there is finished.",
    responses((status = 200, body = Vec<ContinueReadingDto>)),
    security(("bearer" = [])),
)]
async fn continue_reading(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Vec<ContinueReadingDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let count = match query.get("count") {
        Some(count) => count
            .parse::<i64>()
            .map_err(|_| ApiError::for_status(StatusCode::BAD_REQUEST))?,
        None => 20,
    }
    .clamp(1, MAX_CONTINUE_READING) as usize;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let items = state
        .db
        .run(move |connection| continue_reading_of(connection, visibility, user_id, count))
        .await?;
    Ok(Json(items))
}

/// The series the user is reading, last read first, at most `count`, each with the chapter to continue on.
pub(crate) fn continue_reading_of(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    user_id: i64,
    count: usize,
) -> ApiResult<Vec<ContinueReadingDto>> {
    let read: Vec<(i64, i64, i64, DateTime<Utc>)> = reads::table
        .inner_join(chapters::table)
        .filter(reads::user_id.eq(user_id))
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((chapters::serie_id, reads::chapter_id, reads::page, reads::date))
        .load(connection)?;

    // Per serie: the date of its last read, for the order of the list.
    let mut last_dates: HashMap<i64, DateTime<Utc>> = HashMap::new();
    let mut pages_read: HashMap<i64, (i64, DateTime<Utc>)> = HashMap::new();
    for &(serie_id, chapter_id, page, date) in &read {
        pages_read.insert(chapter_id, (page, date));
        let last = last_dates.entry(serie_id).or_insert(date);
        *last = (*last).max(date);
    }
    let mut order: Vec<(i64, DateTime<Utc>)> = last_dates.into_iter().collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));

    // Only the sizes of the chapters: whole rows are loaded for those returned alone.
    let serie_ids: Vec<i64> = order.iter().map(|&(serie_id, _)| serie_id).collect();
    let mut by_serie: HashMap<i64, Vec<ChapterProgress>> = HashMap::new();
    for (serie_id, chapter_id, pages) in chapters::table
        .filter(chapters::serie_id.eq_any(&serie_ids))
        .order((chapters::serie_id, chapters::number))
        .select((chapters::serie_id, chapters::id, chapters::number_of_pages))
        .load::<(i64, i64, i64)>(connection)?
    {
        by_serie.entry(serie_id).or_default().push(ChapterProgress {
            chapter_id,
            number_of_pages: unsigned(pages),
            read: pages_read.get(&chapter_id).map(|&(page, date)| (unsigned(page), date)),
        });
    }

    let picked: Vec<(i64, Option<ReadDto>)> = order
        .iter()
        .filter_map(|(serie_id, _)| {
            let id = reading_position(by_serie.get(serie_id)?).next?;
            let read = pages_read.get(&id).map(|&(page, date)| ReadDto {
                chapter_id: id,
                page: page as u32,
                date,
                user_id,
            });
            Some((id, read))
        })
        .take(count)
        .collect();

    let mut chapters: HashMap<i64, Chapter> = chapters::table
        .filter(chapters::id.eq_any(picked.iter().map(|&(id, _)| id)))
        .select(Chapter::as_select())
        .load(connection)?
        .into_iter()
        .map(|chapter| (chapter.id, chapter))
        .collect();
    let items = picked
        .into_iter()
        .filter_map(|(id, read)| {
            let chapter = chapters.remove(&id)?.into_dto();
            Some(ContinueReadingDto { chapter, read })
        })
        .collect();
    Ok(items)
}

/// How far the caller is in each visible serie they started (a chapter read, even one page): its chapters, and how
/// many of them are finished. Series without a read are left out.
#[utoipa::path(
    get,
    path = "/api/me/progress",
    operation_id = "reads_progress",
    tag = "reads",
    description = "How far the caller is in each visible serie they started (a chapter read, even one page): its chapters, and how many of them are finished. Series without a read are left out.",
    responses((status = 200, body = Vec<SerieProgressDto>)),
    security(("bearer" = [])),
)]
async fn progress(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<SerieProgressDto>>> {
    caller.allow_action(&state.features, Action::ReadProgress)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let items = state
        .db
        .run(move |connection| progress_of(connection, visibility, user_id, None))
        .await?;
    Ok(Json(items))
}

/// The rule of `api/me/progress`, for the series in `only` when given: the web UI marks its cards with it.
pub(crate) fn progress_of(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    user_id: i64,
    only: Option<&[i64]>,
) -> ApiResult<Vec<SerieProgressDto>> {
    let mut query = reads::table
        .inner_join(chapters::table)
        .filter(reads::user_id.eq(user_id))
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((chapters::serie_id, reads::page, chapters::number_of_pages))
        .into_boxed();
    if let Some(only) = only {
        query = query.filter(chapters::serie_id.eq_any(only));
    }
    let read: Vec<(i64, i64, i64)> = query.load(connection)?;
    let mut finished: HashMap<i64, u32> = HashMap::new();
    for (serie_id, page, pages) in read {
        *finished.entry(serie_id).or_default() += u32::from(is_finished(unsigned(page), unsigned(pages)));
    }
    let counts: Vec<(i64, i64)> = chapters::table
        .filter(chapters::serie_id.eq_any(finished.keys().copied().collect::<Vec<_>>()))
        .group_by(chapters::serie_id)
        .select((chapters::serie_id, diesel::dsl::count_star()))
        .load(connection)?;
    let mut items: Vec<SerieProgressDto> = counts
        .into_iter()
        .map(|(serie_id, count)| SerieProgressDto {
            serie_id,
            chapters: count as u32,
            finished: finished.get(&serie_id).copied().unwrap_or_default(),
        })
        .collect();
    items.sort_by_key(|item| item.serie_id);
    Ok(items)
}
