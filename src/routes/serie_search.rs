//! `POST api/series/search`. Tags hidden from the caller match no filter. Rank filters
//! are the caller's own ranks.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use diesel::dsl::count_star;
use diesel::prelude::*;
use diesel::sqlite::Sqlite;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::is_finished;
use manax_library::dto::search::{ReadStatus, Search};

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::routes::reads::unsigned;
use crate::schema::{alternative_titles, chapters, reads, serie_persons, serie_tags, series, user_ranks};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series, visible_tag_ids};

const LIKE_ESCAPE: char = '\\';

/// The ids of the visible series passing every filter, by id.
#[utoipa::path(
    post,
    path = "/api/series/search",
    operation_id = "series_search",
    tag = "series",
    description = "The ids of the visible series passing every filter, by id.",
    request_body = Search,
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
pub async fn search(
    State(state): State<AppState>,
    caller: Caller,
    Json(mut search): Json<Search>,
) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadSeries)?;
    if !state.features.is_enabled(FeatureType::Persons) {
        search.included_persons.clear();
        search.excluded_persons.clear();
    }
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let ids = state
        .db
        .run(move |connection| matching(connection, visibility, &search, user_id).map_err(ApiError::from))
        .await?;
    Ok(Json(ids))
}

fn matching(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    search: &Search,
    user_id: i64,
) -> QueryResult<Vec<i64>> {
    let ids: Vec<i64> = filtered(visibility, search, user_id)
        .select(series::id)
        .order(series::id)
        .load(connection)?;
    by_chapters(connection, search, user_id, ids)
}

/// The visible series passing every filter that SQL alone decides: all but the chapter counts and read statuses, which
/// [`by_chapters`] applies.
pub(super) fn filtered(visibility: Visibility, search: &Search, user_id: i64) -> series::BoxedQuery<'static, Sqlite> {
    let mut query = visible_series(visibility);
    if !search.included_libraries.is_empty() {
        query = query.filter(series::library_id.eq_any(search.included_libraries.clone()));
    }
    if !search.excluded_libraries.is_empty() {
        query = query.filter(
            series::library_id
                .is_null()
                .or(series::library_id.ne_all(search.excluded_libraries.clone())),
        );
    }
    if !search.included_tags.is_empty() {
        query = query.filter(
            series::id.eq_any(
                serie_tags::table
                    .filter(serie_tags::tag_id.eq_any(search.included_tags.clone()))
                    .filter(serie_tags::tag_id.eq_any(visible_tag_ids(visibility)))
                    .select(serie_tags::serie_id),
            ),
        );
    }
    if !search.excluded_tags.is_empty() {
        query = query.filter(
            series::id.ne_all(
                serie_tags::table
                    .filter(serie_tags::tag_id.eq_any(search.excluded_tags.clone()))
                    .filter(serie_tags::tag_id.eq_any(visible_tag_ids(visibility)))
                    .select(serie_tags::serie_id),
            ),
        );
    }
    if !search.included_persons.is_empty() {
        query = query.filter(
            series::id.eq_any(
                serie_persons::table
                    .filter(serie_persons::person_id.eq_any(search.included_persons.clone()))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    if !search.excluded_persons.is_empty() {
        query = query.filter(
            series::id.ne_all(
                serie_persons::table
                    .filter(serie_persons::person_id.eq_any(search.excluded_persons.clone()))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    if !search.included_statuses.is_empty() {
        let statuses: Vec<i32> = search.included_statuses.iter().map(|status| *status as i32).collect();
        query = query.filter(series::status.eq_any(statuses));
    }
    if !search.excluded_statuses.is_empty() {
        let statuses: Vec<i32> = search.excluded_statuses.iter().map(|status| *status as i32).collect();
        query = query.filter(series::status.ne_all(statuses));
    }
    if !search.included_age_ratings.is_empty() {
        query = query.filter(series::age_rating_id.eq_any(search.included_age_ratings.clone()));
    }
    if !search.excluded_age_ratings.is_empty() {
        query = query.filter(
            series::age_rating_id
                .is_null()
                .or(series::age_rating_id.ne_all(search.excluded_age_ratings.clone())),
        );
    }
    if !search.included_ranks.is_empty() {
        query = query.filter(
            series::id.eq_any(
                user_ranks::table
                    .filter(user_ranks::user_id.eq(user_id))
                    .filter(user_ranks::rank_id.eq_any(search.included_ranks.clone()))
                    .select(user_ranks::serie_id),
            ),
        );
    }
    if !search.excluded_ranks.is_empty() {
        query = query.filter(
            series::id.ne_all(
                user_ranks::table
                    .filter(user_ranks::user_id.eq(user_id))
                    .filter(user_ranks::rank_id.eq_any(search.excluded_ranks.clone()))
                    .select(user_ranks::serie_id),
            ),
        );
    }
    let text = search.query.trim();
    if !text.is_empty() {
        // LIKE ignores the case of ASCII letters only.
        let pattern = format!("%{}%", escape_like(text));
        query = query.filter(
            series::title
                .like(pattern.clone())
                .escape(LIKE_ESCAPE)
                .or(series::description.like(pattern.clone()).escape(LIKE_ESCAPE))
                .or(series::id.eq_any(
                    alternative_titles::table
                        .filter(alternative_titles::name.like(pattern).escape(LIKE_ESCAPE))
                        .select(alternative_titles::serie_id),
                )),
        );
    }
    query
}

/// Keeps of `ids` those within the chapter bounds and read statuses of the search.
pub(super) fn by_chapters(
    connection: &mut SqliteConnection,
    search: &Search,
    user_id: i64,
    ids: Vec<i64>,
) -> QueryResult<Vec<i64>> {
    if !counts_chapters(search) {
        return Ok(ids);
    }

    // Counted for the series left only, and only when a filter needs it.
    let counts = per_serie(
        chapters::table
            .filter(chapters::serie_id.eq_any(&ids))
            .group_by(chapters::serie_id)
            .select((chapters::serie_id, count_star()))
            .load(connection)?,
    );
    let started = per_serie(
        reads::table
            .inner_join(chapters::table)
            .filter(reads::user_id.eq(user_id))
            .filter(chapters::serie_id.eq_any(&ids))
            .group_by(chapters::serie_id)
            .select((chapters::serie_id, count_star()))
            .load(connection)?,
    );
    // A chapter only counts as read once finished (the library's `is_finished`).
    let mut finished: HashMap<i64, i64> = HashMap::new();
    for (serie_id, page, pages) in reads::table
        .inner_join(chapters::table)
        .filter(reads::user_id.eq(user_id))
        .filter(chapters::serie_id.eq_any(&ids))
        .select((chapters::serie_id, reads::page, chapters::number_of_pages))
        .load::<(i64, i64, i64)>(connection)?
    {
        *finished.entry(serie_id).or_default() += i64::from(is_finished(unsigned(page), unsigned(pages)));
    }
    let count_of = |counts: &HashMap<i64, i64>, id: i64| counts.get(&id).copied().unwrap_or(0);
    Ok(ids
        .into_iter()
        .filter(|id| {
            let chapters = count_of(&counts, *id);
            chapters >= i64::from(search.min_chapters)
                && chapters <= i64::from(search.max_chapters)
                && (search.included_read_statuses.is_empty()
                    || search.included_read_statuses.contains(&read_status(
                        chapters,
                        count_of(&started, *id),
                        count_of(&finished, *id),
                    )))
        })
        .collect())
}

fn per_serie(rows: Vec<(i64, i64)>) -> HashMap<i64, i64> {
    rows.into_iter().collect()
}

/// Whether a bound on the chapters or on what was read is set: by default every serie passes both.
pub(super) fn counts_chapters(search: &Search) -> bool {
    let mut statuses = search.included_read_statuses.clone();
    statuses.sort_unstable_by_key(|status| *status as i32);
    statuses.dedup();
    search.min_chapters > 0 || search.max_chapters < i32::MAX || (!statuses.is_empty() && statuses.len() < 3)
}

/// What the user typed is matched literally, so its LIKE wildcards are escaped.
fn escape_like(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, LIKE_ESCAPE | '%' | '_') {
            escaped.push(LIKE_ESCAPE);
        }
        escaped.push(character);
    }
    escaped
}

fn read_status(chapters: i64, started: i64, finished: i64) -> ReadStatus {
    if started == 0 {
        ReadStatus::Unread
    } else if finished >= chapters {
        ReadStatus::Completed
    } else {
        ReadStatus::InProgress
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_are_escaped() {
        assert_eq!(escape_like(r"50%_a\b"), r"50\%\_a\\b");
    }

    #[test]
    fn read_status_needs_every_chapter_finished() {
        assert_eq!(read_status(3, 0, 0), ReadStatus::Unread);
        assert_eq!(read_status(3, 3, 2), ReadStatus::InProgress);
        assert_eq!(read_status(3, 3, 3), ReadStatus::Completed);
    }

    #[test]
    fn default_search_counts_nothing() {
        assert!(!counts_chapters(&Search::default()));
        assert!(counts_chapters(&Search {
            included_read_statuses: vec![ReadStatus::Unread],
            ..Search::default()
        }));
        assert!(counts_chapters(&Search {
            min_chapters: 1,
            ..Search::default()
        }));
    }
}
