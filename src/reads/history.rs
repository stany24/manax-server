//! The history of a user: when each chapter was read last and the total time spent on it, kept apart from the reads.
//! Listed as one entry per serie, the chapter read last. Removing hides the rows and keeps their time for the statistics.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::history::HistoryEntryDto;

use super::writer;
use crate::auth::Caller;
use crate::error::ApiResult;
use crate::schema::{every_history, history, special_history};
use crate::serie::{load_chapters, place_of};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

/// The most one report adds: the reader reports far more often than this.
const MAX_REPORT_SECONDS: u32 = 3600;

/// Adds a report to the history: the chapter is listed again, read last at the latest date reported.
pub(super) fn record(
    connection: &mut SqliteConnection,
    user_id: i64,
    chapter_id: i64,
    date: DateTime<Utc>,
    seconds: u32,
) -> QueryResult<()> {
    by_kind!(chapter_id, history or special_history as table => {
        let existing: Option<(DateTime<Utc>, i64)> = table::table
            .find((chapter_id, user_id))
            .select((table::date, table::seconds))
            .first(connection)
            .optional()?;
        let (last, total) = existing.unwrap_or((date, 0));
        diesel::replace_into(table::table)
            .values((
                table::chapter_id.eq(chapter_id),
                table::user_id.eq(user_id),
                table::date.eq(last.max(date)),
                table::seconds.eq(total.saturating_add(i64::from(seconds.min(MAX_REPORT_SECONDS)))),
                table::listed.eq(true),
            ))
            .execute(connection)?;
    });
    Ok(())
}

/// The last `count` series the user read, those they may see, as `GET api/me/history` lists them; `before` gives the
/// older entries.
pub(crate) fn history_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
    specials: bool,
    count: usize,
    before: Option<DateTime<Utc>>,
) -> QueryResult<Vec<HistoryEntryDto>> {
    type Row = (i64, Option<i64>, Option<i64>, i64, DateTime<Utc>);
    let mut rows: Vec<Row> = every_history::table
        .filter(every_history::user_id.eq(user_id))
        .filter(every_history::listed.eq(true))
        .filter(every_history::special.le(specials))
        .filter(every_history::serie_id.eq_any(visible_serie_ids(visibility)))
        .select((
            every_history::serie_id,
            every_history::place,
            every_history::position,
            every_history::chapter_id,
            every_history::date,
        ))
        .load(connection)?;
    // Latest first, the furthest chapter first among those of one date: each serie is its first row.
    rows.sort_by(|a, b| {
        b.4.cmp(&a.4)
            .then_with(|| place_of(b.1, b.2).cmp(&place_of(a.1, a.2)))
            .then(b.0.cmp(&a.0))
    });
    let mut series = HashSet::new();
    let picked: Vec<(i64, DateTime<Utc>)> = rows
        .into_iter()
        .filter(|&(serie_id, ..)| series.insert(serie_id))
        // After the pick: a serie already listed must not come back with an older chapter.
        .filter(|&(.., date)| before.is_none_or(|before| date < before))
        .take(count)
        .map(|(_, _, _, chapter_id, date)| (chapter_id, date))
        .collect();

    let mut chapters = load_chapters(connection, picked.iter().map(|&(id, _)| id).collect())?;
    Ok(picked
        .into_iter()
        .filter_map(|(id, date)| {
            let chapter = chapters.remove(&id)?;
            Some(HistoryEntryDto { chapter, date })
        })
        .collect())
}

/// Takes a serie out of the caller's history. Nothing to do is not an error. 403 without `WriteChapterRead`.
pub(crate) async fn unlist(state: &AppState, caller: &Caller, serie_id: i64) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    state
        .db
        .run(move |connection| {
            let listed: Vec<i64> = every_history::table
                .filter(every_history::user_id.eq(user_id))
                .filter(every_history::serie_id.eq(serie_id))
                .filter(every_history::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(every_history::chapter_id)
                .load(connection)?;
            for chapter_id in listed {
                by_kind!(chapter_id, history or special_history as table => {
                    diesel::update(table::table.find((chapter_id, user_id)))
                        .set(table::listed.eq(false))
                        .execute(connection)?
                });
            }
            Ok(())
        })
        .await
}

/// Clears the caller's whole history, series hidden from them included. 403 without `WriteChapterRead`.
pub(crate) async fn unlist_all(state: &AppState, caller: &Caller) -> ApiResult<()> {
    let (_, user_id) = writer(caller)?;
    state
        .db
        .run(move |connection| {
            diesel::update(history::table.filter(history::user_id.eq(user_id)))
                .set(history::listed.eq(false))
                .execute(connection)?;
            diesel::update(special_history::table.filter(special_history::user_id.eq(user_id)))
                .set(special_history::listed.eq(false))
                .execute(connection)?;
            Ok(())
        })
        .await
}
