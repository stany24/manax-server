//! The history of a user: when each chapter was read last and the total time spent on it, kept apart from the reads.

use chrono::{DateTime, Utc};
use diesel::prelude::*;

use crate::schema::history;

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
