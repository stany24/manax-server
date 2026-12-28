//! Statistics: the signed-in user's reading (`api/me/stats`) and the server's (`api/stats`).
//! The user's figures cover what they may see; the server's are the whole server's, except the libraries named and
//! the never read series listed, which the caller may see.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};

use crate::auth::Caller;
use crate::error::ApiResult;
use crate::schema::{every_chapter, every_read, save_points, series, users};
use crate::state::AppState;
use crate::stats::{clamp_i32, self_stats_of};
use crate::storage::{deletion, disk};
use crate::visibility::{visible_libraries, visible_serie_ids};

/// Users who signed in within this many days are active.
const ACTIVE_DAYS: i64 = 7;
const NO_LIBRARY: &str = "No library";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/me/stats", get(self_stats))
        .route("/api/stats", get(server_stats))
}

#[utoipa::path(
    get,
    path = "/api/me/stats",
    operation_id = "stats_self_stats",
    tag = "stats",
    description = "What the caller read, among the series they may see.",
    responses((status = 200, body = UserStatsDto)),
    security(("bearer" = [])),
)]
async fn self_stats(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<UserStatsDto>> {
    caller.require(Permission::ReadSelfStats)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let specials = state.features.specials();
    let stats = state
        .db
        .run(move |connection| self_stats_of(connection, user_id, visibility, specials))
        .await?;
    Ok(Json(stats))
}

#[utoipa::path(
    get,
    path = "/api/stats",
    operation_id = "stats_server_stats",
    tag = "stats",
    description = "The whole server's figures, hidden series counted; the libraries and never-read series named are those the caller may see.",
    responses((status = 200, body = ServerStatsDto)),
    security(("bearer" = [])),
)]
async fn server_stats(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<ServerStatsDto>> {
    caller.require(Permission::ReadServerStats)?;
    let specials = state.features.specials();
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
                let read_series = every_read::table
                    .filter(every_read::special.le(specials))
                    .select(every_read::serie_id)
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
                    every_chapter::table
                        .filter(every_chapter::special.le(specials))
                        .count()
                        .get_result::<i64>(connection)?,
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
