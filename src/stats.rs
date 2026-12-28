//! The figures of what a user read, for the API and the web UI alike. Those of the server are the route's
//! ([`crate::routes::stats`]).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::dto::rank::RankDto;
use manax_library::dto::read::{ReadDto, is_finished};
use manax_library::dto::stats::{RankCountDto, UserStatsDto};

use crate::error::ApiResult;
use crate::reads::unsigned;
use crate::schema::{every_chapter, every_history, every_read, ranks, user_ranks};
use crate::serie::count_chapters;
use crate::visibility::{Visibility, visible_serie_ids, visible_series};

pub(crate) fn clamp_i32(count: i64) -> i32 {
    count.try_into().unwrap_or(i32::MAX)
}

/// `hh:mm:ss`, with `d.` in front from a day on: how the C# server wrote a `TimeSpan`.
fn time_span(seconds: i64) -> String {
    let days = seconds / 86_400;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    );
    if days == 0 { clock } else { format!("{days}.{clock}") }
}

/// The figures of `user_id` over the series `visibility` shows, special chapters counted with `specials`. Asks no permission.
pub(crate) fn self_stats_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
    specials: bool,
) -> ApiResult<UserStatsDto> {
    let chapters_total: i64 = every_chapter::table
        .filter(every_chapter::special.le(specials))
        .filter(every_chapter::serie_id.eq_any(visible_serie_ids(visibility)))
        .count()
        .get_result(connection)?;
    let series_total: i64 = visible_series(visibility).count().get_result(connection)?;
    // The reads of visible chapters, each with the serie and number of pages of its chapter.
    let given: Vec<(i64, i64, DateTime<Utc>, i64, i64)> = every_read::table
        .filter(every_read::user_id.eq(user_id))
        .filter(every_read::special.le(specials))
        .filter(every_read::serie_id.eq_any(visible_serie_ids(visibility)))
        .order(every_read::chapter_id)
        .select((
            every_read::chapter_id,
            every_read::page,
            every_read::date,
            every_read::serie_id,
            every_read::number_of_pages,
        ))
        .load(connection)?;

    let mut chapters_read = 0;
    // Per started serie: chapters read.
    let mut started: HashMap<i64, i64> = HashMap::new();
    for &(_, page, _, serie_id, pages) in &given {
        let read = started.entry(serie_id).or_default();
        if is_finished(unsigned(page), unsigned(pages)) {
            *read += 1;
            chapters_read += 1;
        }
    }
    // Only a started serie can be completed.
    let series_completed = count_chapters(connection, specials, started.keys().copied().collect())?
        .into_iter()
        .filter(|(serie_id, all)| started.get(serie_id) == Some(all))
        .count() as i64;
    let series_started = started.len() as i64;

    let rank_counts: Vec<(i64, i64, String, i64)> = user_ranks::table
        .inner_join(ranks::table)
        .filter(user_ranks::user_id.eq(user_id))
        .filter(user_ranks::serie_id.eq_any(visible_serie_ids(visibility)))
        .group_by(ranks::id)
        .order(ranks::value)
        .select((ranks::id, ranks::value, ranks::name, count_star()))
        .load(connection)?;

    // Removed entries included: removing hides them and keeps their time.
    let seconds: i64 = every_history::table
        .filter(every_history::user_id.eq(user_id))
        .filter(every_history::special.le(specials))
        .filter(every_history::serie_id.eq_any(visible_serie_ids(visibility)))
        .select(every_history::seconds)
        .load::<i64>(connection)?
        .into_iter()
        .fold(0, i64::saturating_add);

    Ok(UserStatsDto {
        series_total,
        series_completed,
        series_in_progress: series_started - series_completed,
        chapters_total,
        chapters_read,
        reading_time: time_span(seconds),
        ranks: rank_counts
            .into_iter()
            .map(|(id, value, name, count)| RankCountDto {
                rank: RankDto {
                    id,
                    value: value.try_into().unwrap_or(i32::MAX),
                    name,
                },
                count: clamp_i32(count),
            })
            .collect(),
        reads: given
            .into_iter()
            .map(|(chapter_id, page, date, _, _)| ReadDto {
                chapter_id,
                page: page as u32,
                date,
                user_id,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::time_span;

    #[test]
    fn time_spans_show_days_from_a_day_on() {
        assert_eq!(time_span(0), "00:00:00");
        assert_eq!(time_span(86_399), "23:59:59");
        assert_eq!(time_span(90_061), "1.01:01:01");
    }
}
