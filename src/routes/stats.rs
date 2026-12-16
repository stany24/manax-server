//! Statistics: the signed-in user's reading (`api/me/stats`) and the server's (`api/stats`).
//! The user's figures cover what they may see; the server's are the whole server's, except the libraries named and
//! the never read series listed, which the caller may see.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::RankDto;
use manax_library::dto::read::{ReadDto, is_finished};
use manax_library::dto::stats::{RankCountDto, ServerStatsDto, UserStatsDto};

use crate::auth::Caller;
use crate::error::ApiResult;
use crate::routes::reads::unsigned;
use crate::schema::{chapters, history, ranks, reads, save_points, series, user_ranks, users};
use crate::state::AppState;
use crate::storage::{deletion, disk};
use crate::visibility::{visible_libraries, visible_serie_ids, visible_series};

/// Users who signed in within this many days are active.
const ACTIVE_DAYS: i64 = 7;
const NO_LIBRARY: &str = "No library";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/stats", get(self_stats))
        .route("/api/stats", get(server_stats))
}

fn clamp_i32(count: i64) -> i32 {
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

#[utoipa::path(
    get,
    path = "/api/me/stats",
    operation_id = "stats_self_stats",
    tag = "stats",
    description = "self_stats",
    responses((status = 200, body = UserStatsDto)),
    security(("bearer" = [])),
)]
async fn self_stats(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<UserStatsDto>> {
    caller.require(Permission::ReadSelfStats)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let stats = state
        .db
        .run(move |connection| -> ApiResult<UserStatsDto> {
            let chapters_total: i64 = chapters::table
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .count()
                .get_result(connection)?;
            let series_total: i64 = visible_series(visibility).count().get_result(connection)?;
            // The reads of visible chapters, each with the serie and number of pages of its chapter.
            let given: Vec<(i64, i64, DateTime<Utc>, i64, i64)> = reads::table
                .inner_join(chapters::table)
                .filter(reads::user_id.eq(user_id))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(reads::chapter_id)
                .select((
                    reads::chapter_id,
                    reads::page,
                    reads::date,
                    chapters::serie_id,
                    chapters::number_of_pages,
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
            let series_completed = chapters::table
                .filter(chapters::serie_id.eq_any(started.keys()))
                .group_by(chapters::serie_id)
                .select((chapters::serie_id, count_star()))
                .load::<(i64, i64)>(connection)?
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
            let seconds: i64 = history::table
                .inner_join(chapters::table)
                .filter(history::user_id.eq(user_id))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(history::seconds)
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
        })
        .await?;
    Ok(Json(stats))
}

#[utoipa::path(
    get,
    path = "/api/stats",
    operation_id = "stats_server_stats",
    tag = "stats",
    description = "server_stats",
    responses((status = 200, body = ServerStatsDto)),
    security(("bearer" = [])),
)]
async fn server_stats(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<ServerStatsDto>> {
    caller.require(Permission::ReadServerStats)?;
    let visibility = caller.visibility;
    let (series_count, chapters_count, users_count, active_users, per_library, without_library, never_read, folders) =
        state
            .db
            .run(move |connection| -> ApiResult<_> {
                let since = Utc::now() - Duration::days(ACTIVE_DAYS);
                let names: HashMap<i64, String> = visible_libraries(visibility)
                    .select((crate::schema::libraries::id, crate::schema::libraries::name))
                    .load::<(i64, String)>(connection)?
                    .into_iter()
                    .collect();
                // The whole server's figures, hidden series counted; only the names are the caller's.
                // (Read straight from the table: hidden series must count.)
                let per_library: Vec<(Option<i64>, i64)> = series::table
                    .group_by(series::library_id)
                    .select((series::library_id, count_star()))
                    .load(connection)?;
                let read_series = reads::table
                    .inner_join(chapters::table)
                    .select(chapters::serie_id)
                    .distinct()
                    .load::<i64>(connection)?;
                let read_series: HashSet<i64> = read_series.into_iter().collect();
                let never_read: Vec<i64> = visible_serie_ids(visibility)
                    .order(series::id)
                    .load::<i64>(connection)?
                    .into_iter()
                    .filter(|id| !read_series.contains(id))
                    .collect();
                let mut in_libraries = BTreeMap::new();
                let mut without_library = 0;
                let mut series_count = 0;
                for (library, count) in per_library {
                    series_count += count;
                    match library {
                        None => without_library += count,
                        Some(id) => {
                            if let Some(name) = names.get(&id) {
                                in_libraries.insert(name.clone(), clamp_i32(count));
                            }
                        }
                    }
                }
                Ok((
                    series_count,
                    chapters::table.count().get_result::<i64>(connection)?,
                    users::table.count().get_result::<i64>(connection)?,
                    users::table
                        .filter(users::last_login.gt(since))
                        .count()
                        .get_result::<i64>(connection)?,
                    in_libraries,
                    without_library,
                    never_read,
                    save_points::table
                        .select(save_points::path)
                        .load::<String>(connection)?,
                ))
            })
            .await?;
    let mut series_in_libraries = per_library;
    if without_library != 0 {
        series_in_libraries.insert(NO_LIBRARY.into(), clamp_i32(without_library));
    }

    // Walks every file of the save points.
    let (disk_size, available_disk_size) = tokio::task::spawn_blocking(move || {
        let stop = AtomicBool::new(false);
        let existing: Vec<&String> = folders.iter().filter(|path| Path::new(path).is_dir()).collect();
        let size = existing.iter().fold(0u64, |sum, path| {
            sum.saturating_add(deletion::size_of(Path::new(path), &stop))
        });
        // Save points on one disk share its free space.
        let mut disks = HashSet::new();
        let available = existing
            .iter()
            .filter(|path| disks.insert(disk::disk_of(Path::new(path))))
            .filter_map(|path| disk::space(Path::new(path)))
            .fold(0u64, |sum, space| sum.saturating_add(space.available));
        (size, available)
    })
    .await
    .unwrap_or_default();

    Ok(Json(ServerStatsDto {
        disk_size: i64::try_from(disk_size).unwrap_or(i64::MAX),
        available_disk_size: i64::try_from(available_disk_size).unwrap_or(i64::MAX),
        series: clamp_i32(series_count),
        series_in_libraries,
        never_read_serie_ids: never_read,
        chapters: clamp_i32(chapters_count),
        users: clamp_i32(users_count),
        active_users: clamp_i32(active_users),
    }))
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
