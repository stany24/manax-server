//! How far each user got in the chapters, and their history: the rules, for the API and the web UI alike. One row per
//! chapter and user; `page` is the 0-based page the reader stopped on, so a chapter is finished at its number of pages
//! minus 1. A finished read is final until it is deleted. Reads of chapters hidden from the user are neither read nor
//! changed, nor are those of special chapters while their feature is off. A change asks for the caller and checks their permission; what is only read asks for the user.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, MAX_BATCH_SERIES, SeriesReadDto};
use manax_library::dto::chapter::ChapterPlace;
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
use crate::schema::{every_chapter, every_read, users};
use crate::serie::{count_chapters, load_chapters, place_of};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

/// Runs `$body` with `$table` the table of the chapter `$id` names: `$numbered`, or `$special` for a special chapter.
macro_rules! by_kind {
    ($id:expr, $numbered:ident or $special:ident as $table:ident => $body:expr) => {
        if manax_library::dto::chapter::is_special($id) {
            use crate::schema::$special as $table;
            $body
        } else {
            use crate::schema::$numbered as $table;
            $body
        }
    };
}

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

/// A chapter as its reads need it.
struct Found {
    serie_id: i64,
    place: ChapterPlace,
    pages: u32,
}

/// The chapter, when the caller may see it: a special one only with `specials`.
fn visible_chapter(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    specials: bool,
    id: i64,
) -> ApiResult<Found> {
    let (serie_id, place, position, pages): (i64, Option<i64>, Option<i64>, i64) = every_chapter::table
        .filter(every_chapter::id.eq(id))
        .filter(every_chapter::special.le(specials))
        .filter(every_chapter::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((
            every_chapter::serie_id,
            every_chapter::place,
            every_chapter::position,
            every_chapter::number_of_pages,
        ))
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))?;
    Ok(Found {
        serie_id,
        place: place_of(place, position),
        pages: unsigned(pages),
    })
}

fn store(
    connection: &mut SqliteConnection,
    user_id: i64,
    chapter_id: i64,
    page: u32,
    date: DateTime<Utc>,
) -> ApiResult<ReadDto> {
    by_kind!(chapter_id, reads or special_reads as table => {
        diesel::replace_into(table::table)
            .values((
                table::chapter_id.eq(chapter_id),
                table::user_id.eq(user_id),
                table::page.eq(i64::from(page)),
                table::date.eq(date),
            ))
            .execute(connection)?
    });
    Ok(ReadDto {
        chapter_id,
        page,
        date,
        user_id,
    })
}

/// Returns whether there was one.
fn remove(connection: &mut SqliteConnection, user_id: i64, chapter_id: i64) -> QueryResult<bool> {
    let deleted = by_kind!(chapter_id, reads or special_reads as table => {
        diesel::delete(table::table.find((chapter_id, user_id))).execute(connection)?
    });
    Ok(deleted > 0)
}

/// The page the user reached in the chapter, `None` when they never opened it. Asks nothing of the chapter.
pub(crate) fn page_reached(
    connection: &mut SqliteConnection,
    user_id: i64,
    chapter_id: i64,
) -> QueryResult<Option<u32>> {
    let page: Option<i64> = every_read::table
        .filter(every_read::chapter_id.eq(chapter_id))
        .filter(every_read::user_id.eq(user_id))
        .select(every_read::page)
        .first(connection)
        .optional()?;
    Ok(page.map(unsigned))
}

/// The pages the user reached in the chapters of these series, by chapter.
fn pages_reached(connection: &mut SqliteConnection, user_id: i64, series: &[i64]) -> QueryResult<HashMap<i64, u32>> {
    let found: Vec<(i64, i64)> = every_read::table
        .filter(every_read::user_id.eq(user_id))
        .filter(every_read::serie_id.eq_any(series))
        .select((every_read::chapter_id, every_read::page))
        .load(connection)?;
    Ok(found.into_iter().map(|(id, page)| (id, unsigned(page))).collect())
}

/// Moves every user's read of a chapter whose file was replaced, `before` and `now` being its numbers of pages. The dates
/// and the history stay: nobody read anything. Returns the reads moved, for [`announce_moved`]. In the transaction of the
/// caller.
pub(crate) fn move_to_replacement(
    connection: &mut SqliteConnection,
    chapter_id: i64,
    before: u32,
    now: u32,
) -> ApiResult<Vec<ReadDto>> {
    if before == now {
        return Ok(Vec::new());
    }
    let reads: Vec<(i64, i64, DateTime<Utc>)> = every_read::table
        .filter(every_read::chapter_id.eq(chapter_id))
        .select((every_read::user_id, every_read::page, every_read::date))
        .order(every_read::user_id)
        .load(connection)?;
    let mut moved = Vec::new();
    for (user_id, page, date) in reads {
        let page = unsigned(page);
        let target = page_in_replacement(page, before, now);
        if target != page {
            moved.push(store(connection, user_id, chapter_id, target, date)?);
        }
    }
    Ok(moved)
}

/// Tells each user of their read moved by [`move_to_replacement`].
pub(crate) fn announce_moved(state: &AppState, moved: Vec<ReadDto>) {
    for read in moved {
        state
            .hub
            .notify(Audience::User(read.user_id), Notification::ReadCreated(read));
    }
}

/// Where a read at `page` (from 0) of a chapter of `before` pages goes in its replacement of `now` pages. A finished one
/// stays finished. Another keeps its share of the chapter, rounded down so that no page is skipped, and stays unfinished,
/// unless the replacement has a single page.
fn page_in_replacement(page: u32, before: u32, now: u32) -> u32 {
    if is_finished(page, before) {
        return last_page(now);
    }
    // Counted from 1, as the user sees it. Below `now`, as the page is below `before`.
    let reached = (u64::from(page) + 1) * u64::from(now) / u64::from(before);
    (reached as u32).clamp(1, last_page(now).max(1)) - 1
}

/// Replaces the page reached before, unless the chapter was already finished. A date later than now is now. Without
/// `mark` it also enters the history, with its `seconds`, finished chapter or not. 403 without `WriteChapterRead`.
pub(crate) async fn record(state: &AppState, caller: &Caller, create: ReadCreateDto) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    save(state, visibility, user_id, create, Source::Api).await
}

/// [`record`] for a report of the web reader, which sends the first page of a chapter it does not finish only when the
/// chapter is left there: nothing is recorded then, no history either, and the read the chapter had is removed.
pub(crate) async fn record_from_reader(state: &AppState, caller: &Caller, create: ReadCreateDto) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    save(state, visibility, user_id, create, Source::WebReader).await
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
    save(state, caller.visibility, user_id, create, Source::Migration).await
}

/// Where a read to record comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Api,
    WebReader,
    Migration,
}

async fn save(
    state: &AppState,
    visibility: Visibility,
    user_id: i64,
    create: ReadCreateDto,
    source: Source,
) -> ApiResult<()> {
    let imported = source == Source::Migration;
    let specials = state.features.specials();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Option<Notification>> {
                    let pages = visible_chapter(connection, visibility, specials, create.chapter_id)?.pages;
                    if imported && users::table.find(user_id).count().get_result::<i64>(connection)? == 0 {
                        return Err(ApiError::not_found(ErrorCode::UserDoesNotExist));
                    }
                    let existing = page_reached(connection, user_id, create.chapter_id)?;
                    let finished = existing.is_some_and(|page| is_finished(page, pages));
                    if source == Source::WebReader && create.page == 0 && !finished && !is_finished(0, pages) {
                        let removed = remove(connection, user_id, create.chapter_id)?;
                        return Ok(removed.then_some(Notification::ReadDeleted(create.chapter_id)));
                    }
                    let now = Utc::now();
                    let date = create.date.filter(|date| *date < now).unwrap_or(now);
                    if !create.mark && !imported {
                        history::record(connection, user_id, create.chapter_id, date, create.seconds)?;
                    }
                    // A finished chapter stays finished, with the date it was read on, until it is marked as unread.
                    if finished {
                        return Ok(None);
                    }
                    let page = create.page.min(last_page(pages));
                    if imported && existing.is_some_and(|existing| existing >= page) {
                        return Ok(None);
                    }
                    let read = store(connection, user_id, create.chapter_id, page, date)?;
                    Ok(Some(Notification::ReadCreated(read)))
                })
            },
            async move |state, event| {
                if let Some(event) = event {
                    state.hub.notify(Audience::User(user_id), event);
                }
            },
        )
        .await
}

/// Finishes every chapter of the serie before this one, special ones included. Finished ones keep the date they were read on. 403
/// without `WriteChapterRead`.
pub(crate) async fn record_before(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    let specials = state.features.specials();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Vec<ReadDto>> {
                    let until = visible_chapter(connection, visibility, specials, id)?;
                    let chapters: Vec<(i64, Option<i64>, Option<i64>, i64)> = every_chapter::table
                        .filter(every_chapter::serie_id.eq(until.serie_id))
                        .filter(every_chapter::special.le(specials))
                        .order((every_chapter::place, every_chapter::position))
                        .select((
                            every_chapter::id,
                            every_chapter::place,
                            every_chapter::position,
                            every_chapter::number_of_pages,
                        ))
                        .load(connection)?;
                    let reached = pages_reached(connection, user_id, &[until.serie_id])?;
                    let now = Utc::now();
                    let mut changed = Vec::new();
                    for (chapter_id, place, position, pages) in chapters {
                        if place_of(place, position) >= until.place {
                            break;
                        }
                        let pages = unsigned(pages);
                        if reached.get(&chapter_id).is_some_and(|page| is_finished(*page, pages)) {
                            continue;
                        }
                        changed.push(store(connection, user_id, chapter_id, last_page(pages), now)?);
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
    let specials = state.features.specials();
    state
        .change(
            move |connection| -> ApiResult<bool> {
                match visible_chapter(connection, visibility, specials, id) {
                    Ok(_) => Ok(remove(connection, user_id, id)?),
                    Err(error) if error.code == ErrorCode::ChapterDoesNotExist => Ok(false),
                    Err(error) => Err(error),
                }
            },
            async move |state, deleted| {
                if deleted {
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
    let specials = state.features.specials();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let (found, failed) = batch::visible(connection, visibility, &ids)?;
                    let chapters: Vec<(i64, i64, i64)> = every_chapter::table
                        .filter(every_chapter::serie_id.eq_any(&found))
                        .filter(every_chapter::special.le(specials))
                        .select((
                            every_chapter::serie_id,
                            every_chapter::id,
                            every_chapter::number_of_pages,
                        ))
                        .load(connection)?;
                    let reached = pages_reached(connection, user_id, &found)?;
                    let now = Utc::now();
                    let mut changed = BTreeSet::new();
                    for (serie_id, chapter_id, pages) in chapters {
                        let pages = unsigned(pages);
                        let page = reached.get(&chapter_id);
                        if read {
                            if page.is_some_and(|page| is_finished(*page, pages)) {
                                continue;
                            }
                            store(connection, user_id, chapter_id, last_page(pages), now)?;
                        } else {
                            if page.is_none() {
                                continue;
                            }
                            remove(connection, user_id, chapter_id)?;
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

/// The series the user is reading, last read first, at most `count`, each with the chapter to continue on, which may be
/// a special one with `specials`.
pub(crate) fn continue_reading_of(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    specials: bool,
    user_id: i64,
    count: usize,
) -> ApiResult<Vec<ContinueReadingDto>> {
    let read: Vec<(i64, i64, i64, DateTime<Utc>)> = every_read::table
        .filter(every_read::user_id.eq(user_id))
        .filter(every_read::special.le(specials))
        .filter(every_read::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((
            every_read::serie_id,
            every_read::chapter_id,
            every_read::page,
            every_read::date,
        ))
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
    for (serie_id, chapter_id, pages) in every_chapter::table
        .filter(every_chapter::serie_id.eq_any(&serie_ids))
        .filter(every_chapter::special.le(specials))
        .order((every_chapter::serie_id, every_chapter::place, every_chapter::position))
        .select((
            every_chapter::serie_id,
            every_chapter::id,
            every_chapter::number_of_pages,
        ))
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

    let mut chapters = load_chapters(connection, picked.iter().map(|&(id, _)| id).collect())?;
    let items = picked
        .into_iter()
        .filter_map(|(id, read)| {
            let chapter = chapters.remove(&id)?;
            Some(ContinueReadingDto { chapter, read })
        })
        .collect();
    Ok(items)
}

/// How far the user is in each visible serie they started, of those in `only` when given: its chapters, and how many of
/// them are finished, special ones included with `specials`. Series without a read are left out.
pub(crate) fn progress_of(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    specials: bool,
    user_id: i64,
    only: Option<&[i64]>,
) -> ApiResult<Vec<SerieProgressDto>> {
    let mut query = every_read::table
        .filter(every_read::user_id.eq(user_id))
        .filter(every_read::special.le(specials))
        .filter(every_read::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((every_read::serie_id, every_read::page, every_read::number_of_pages))
        .into_boxed();
    if let Some(only) = only {
        query = query.filter(every_read::serie_id.eq_any(only));
    }
    let read: Vec<(i64, i64, i64)> = query.load(connection)?;
    let mut finished: HashMap<i64, u32> = HashMap::new();
    for (serie_id, page, pages) in read {
        *finished.entry(serie_id).or_default() += u32::from(is_finished(unsigned(page), unsigned(pages)));
    }
    let counts = count_chapters(connection, specials, finished.keys().copied().collect())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_keeps_its_share_of_a_replaced_chapter() {
        // Finished, whatever the sizes.
        assert_eq!(page_in_replacement(19, 20, 22), 21);
        assert_eq!(page_in_replacement(4, 5, 40), 39);
        assert_eq!(page_in_replacement(19, 20, 12), 11);
        assert_eq!(page_in_replacement(0, 1, 3), 2);
        // Partly read: pages 15 of 20, 9 of 12 and 22 of 30.
        assert_eq!(page_in_replacement(14, 20, 12), 8);
        assert_eq!(page_in_replacement(14, 20, 30), 21);
        // Never before the first page, nor finished by the replacement.
        assert_eq!(page_in_replacement(0, 20, 3), 0);
        assert_eq!(page_in_replacement(18, 20, 200), 189);
        for before in 2..30 {
            for now in 2..30 {
                for page in 0..before - 1 {
                    assert!(!is_finished(page_in_replacement(page, before, now), now));
                }
            }
        }
        // A single page is finished by any read.
        assert_eq!(page_in_replacement(7, 20, 1), 0);
    }
}
