//! The history of a user: when each chapter was read last and the total time spent on it, kept apart from the reads.
//! Listed as one entry per serie, the chapter read last. Removing hides the rows and keeps their time for the statistics.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::history::HistoryEntryDto;

use super::writer;
use crate::auth::Caller;
use crate::error::ApiResult;
use crate::schema::{chapters, history};
use crate::serie::Chapter;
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

/// The last `count` series the user read, those they may see, as `GET api/me/history` lists them; `before` gives the
/// older entries.
pub(crate) fn history_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
    count: usize,
    before: Option<DateTime<Utc>>,
) -> QueryResult<Vec<HistoryEntryDto>> {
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
}

/// Takes a serie out of the caller's history. Nothing to do is not an error. 403 without `WriteChapterRead`.
pub(crate) async fn unlist(state: &AppState, caller: &Caller, serie_id: i64) -> ApiResult<()> {
    let (visibility, user_id) = writer(caller)?;
    state
        .db
        .run(move |connection| {
            let of_serie = chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(chapters::id);
            diesel::update(
                history::table
                    .filter(history::user_id.eq(user_id))
                    .filter(history::chapter_id.eq_any(of_serie)),
            )
            .set(history::listed.eq(false))
            .execute(connection)?;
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
            Ok(())
        })
        .await
}
