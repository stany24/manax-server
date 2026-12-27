//! How far each user got in the chapters, and their history: the rules, for the API and the web UI alike. One row per
//! chapter and user; `page` is the 0-based page the reader stopped on, so a chapter is finished at its number of pages
//! minus 1. A finished read is final until it is deleted. Reads of chapters hidden from the user are neither read nor
//! changed. A change asks for the caller and checks their permission; what is only read asks for the user.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, MAX_BATCH_SERIES, SeriesReadDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{
    ChapterProgress, ContinueReadingDto, ReadCreateDto, ReadDto, SerieProgressDto, is_finished, last_page,
    reading_position,
};
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::batch;
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::schema::{chapters, reads, users};
use crate::serie::Chapter;
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

mod history;

pub(crate) use history::{history_of, unlist, unlist_all};

/// What a caller who may change their reads sees, and who they are.
fn writer(caller: &Caller) -> ApiResult<(Visibility, i64)> {
    caller.require(Permission::WriteChapterRead)?;
    Ok((caller.visibility, caller.user_id()))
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

/// Replaces the page reached before, unless the chapter was already finished. A date later than now is now. Without
/// `mark` it also enters the history, with its `seconds`, finished chapter or not. 403 without `WriteChapterRead`.
pub(crate) async fn record(state: &AppState, caller: &Caller, create: ReadCreateDto) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    save(state, visibility, user_id, create, false).await
}

/// Records what another user read elsewhere, for a migration: a read as far or further is left alone, and so is the
/// history. 403 for all but the owner, 404 for an unknown user.
pub(crate) async fn record_for(
    state: &AppState,
    caller: &Caller,
    user_id: i64,
    create: ReadCreateDto,
) -> ApiResult<()> {
    caller.require_owner(state).await?;
    save(state, caller.visibility, user_id, create, true).await
}

async fn save(
    state: &AppState,
    visibility: Visibility,
    user_id: i64,
    create: ReadCreateDto,
    imported: bool,
) -> ApiResult<()> {
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Option<ReadDto>> {
                    let (_, _, pages) = visible_chapter(connection, visibility, create.chapter_id)?;
                    let pages = unsigned(pages);
                    if imported && users::table.find(user_id).count().get_result::<i64>(connection)? == 0 {
                        return Err(ApiError::not_found(ErrorCode::UserDoesNotExist));
                    }
                    let existing: Option<i64> = reads::table
                        .find((create.chapter_id, user_id))
                        .select(reads::page)
                        .first(connection)
                        .optional()?;
                    let now = Utc::now();
                    let date = create.date.filter(|date| *date < now).unwrap_or(now);
                    if !create.mark && !imported {
                        history::record(connection, user_id, create.chapter_id, date, create.seconds)?;
                    }
                    // A finished chapter stays finished, with the date it was read on, until it is marked as unread.
                    if existing.is_some_and(|page| is_finished(unsigned(page), pages)) {
                        return Ok(None);
                    }
                    let page = i64::from(create.page.min(last_page(pages)));
                    if imported && existing.is_some_and(|existing| existing >= page) {
                        return Ok(None);
                    }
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

/// Finishes every chapter of the serie numbered before this one. Finished ones keep the date they were read on. 403
/// without `WriteChapterRead`.
pub(crate) async fn record_before(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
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

/// Forgets how far the user read the chapter. Nothing to do is not an error. 403 without `WriteChapterRead`.
pub(crate) async fn forget(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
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

/// Finishes every chapter of the series, finished ones keeping the date they were read on, or forgets how far the
/// user read any of them. The history is left alone. 403 without `WriteChapterRead`.
pub(crate) async fn mark_series(state: &AppState, caller: &Caller, mark: SeriesReadDto) -> ApiResult<BatchResultDto> {
    let (visibility, user_id) = writer(caller)?;
    let ids = batch::serie_ids(mark.serie_ids, MAX_BATCH_SERIES)?;
    let read = mark.read;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let (found, failed) = batch::visible(connection, visibility, &ids)?;
                    let chapters: Vec<(i64, i64, i64, Option<i64>)> = chapters::table
                        .left_join(reads::table.on(reads::chapter_id.eq(chapters::id).and(reads::user_id.eq(user_id))))
                        .filter(chapters::serie_id.eq_any(&found))
                        .select((
                            chapters::serie_id,
                            chapters::id,
                            chapters::number_of_pages,
                            reads::page.nullable(),
                        ))
                        .load(connection)?;
                    let now = Utc::now();
                    let mut changed = BTreeSet::new();
                    for (serie_id, chapter_id, pages, page) in chapters {
                        let pages = unsigned(pages);
                        if read {
                            if page.is_some_and(|page| is_finished(unsigned(page), pages)) {
                                continue;
                            }
                            store(connection, user_id, chapter_id, i64::from(last_page(pages)), now)?;
                        } else {
                            if page.is_none() {
                                continue;
                            }
                            diesel::delete(reads::table.find((chapter_id, user_id))).execute(connection)?;
                        }
                        changed.insert(serie_id);
                    }
                    Ok((changed, failed))
                })
            },
            async move |state, (changed, failed)| {
                if !changed.is_empty() {
                    let series = changed.into_iter().collect();
                    state
                        .hub
                        .notify(Audience::User(user_id), Notification::ReadsChanged(series));
                }
                BatchResultDto { failed }
            },
        )
        .await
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

/// How far the user is in each visible serie they started, of those in `only` when given: its chapters, and how many of
/// them are finished. Series without a read are left out.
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
