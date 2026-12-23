//! `POST api/series/search`, and [`page`]: the lists of series of the catalog and the web UI, filtered by the same
//! search, ordered and cut into pages here. Tags and libraries hidden from the caller match no filter, and what the
//! caller may not read filters nothing ([`keep_allowed`]). Rank filters are the caller's own ranks.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use diesel::dsl::{count_star, sql};
use diesel::prelude::*;
use diesel::sql_types::BigInt;
use diesel::sqlite::Sqlite;
use manax_library::dto::action::Action;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::is_finished;
use manax_library::dto::search::{ReadStatus, Search};

use crate::auth::Caller;
use crate::db::lowercase;
use crate::error::{ApiError, ApiResult};
use crate::features::Features;
use crate::reads::unsigned;
use crate::schema::{alternative_titles, chapters, libraries, reads, serie_persons, serie_tags, series, user_ranks};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_series, visible_tag_ids};

const LIKE_ESCAPE: char = '\\';

/// The ids of the visible series passing every filter, by id. A filter on what the caller may not read is ignored.
#[utoipa::path(
    post,
    path = "/api/series/search",
    operation_id = "series_search",
    tag = "series",
    description = "The ids of the visible series passing every filter, by id. A filter on what the caller may not read is ignored.",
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
    keep_allowed(&caller, &state.features, &mut search, &mut RoleCredits::default());
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let ids = state
        .db
        .run(move |connection| matching(connection, visibility, &search, user_id).map_err(ApiError::from))
        .await?;
    Ok(Json(ids))
}

/// Drops the filters on what the caller may not read, by its permission or its feature: they would tell which series
/// hold it. The list is then as without them.
pub(crate) fn keep_allowed(caller: &Caller, features: &Features, search: &mut Search, credits: &mut RoleCredits) {
    let reads = |permission| caller.allow(features, permission).is_ok();
    if !reads(Permission::ReadLibraries) {
        search.included_libraries.clear();
        search.excluded_libraries.clear();
    }
    if !reads(Permission::ReadTags) {
        search.included_tags.clear();
        search.excluded_tags.clear();
    }
    if !reads(Permission::ReadPersons) {
        search.included_persons.clear();
        search.excluded_persons.clear();
        *credits = RoleCredits::default();
    }
    if !reads(Permission::ReadAgeRatings) {
        search.included_age_ratings.clear();
        search.excluded_age_ratings.clear();
    }
    if !reads(Permission::ReadRanks) {
        search.included_ranks.clear();
        search.excluded_ranks.clear();
    }
    if caller.allow_action(features, Action::ReadProgress).is_err() {
        search.included_read_statuses.clear();
    }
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

/// What a list of series is ordered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum OrderKey {
    /// Case ignored.
    #[default]
    Title,
    /// The date of the last change.
    Updated,
    Created,
    /// How many chapters it has.
    Chapters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Order {
    pub key: OrderKey,
    pub descending: bool,
}

/// Persons asked for in a role, as `(role, person)`. The persons given for one role keep the series having any of them,
/// and the roles all have to be met.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RoleCredits {
    pub included: Vec<(i64, i64)>,
    pub excluded: Vec<(i64, i64)>,
}

/// A page of a list of series.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wanted {
    pub search: Search,
    pub credits: RoleCredits,
    pub order: Order,
    /// The place of its first serie in the list, from 0.
    pub first: i64,
    /// Its series, at most.
    pub count: i64,
}

pub(crate) struct Page {
    /// In order.
    pub ids: Vec<i64>,
    /// How many series the whole list has.
    pub total: i64,
}

/// The visible series passing the search and the credits, the page asked for.
pub(crate) fn page(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    user_id: i64,
    wanted: &Wanted,
) -> QueryResult<Page> {
    let search = &wanted.search;
    let by_sql = || with_credits(filtered(visibility, search, user_id), &wanted.credits);
    let counted = if counts_chapters(search) {
        let ids = by_sql().select(series::id).load(connection)?;
        Some(by_chapters(connection, search, user_id, ids)?)
    } else {
        None
    };
    let selected = || match &counted {
        Some(ids) => visible_series(visibility).filter(series::id.eq_any(ids.clone())),
        None => by_sql(),
    };
    Ok(Page {
        total: selected().count().get_result(connection)?,
        ids: ordered(selected(), wanted.order)
            .select(series::id)
            .offset(wanted.first)
            .limit(wanted.count)
            .load(connection)?,
    })
}

/// Ties are broken by the id, in the direction of the order, so that a serie is never on two pages, or on none, while
/// the list is being paged.
fn ordered(query: series::BoxedQuery<'static, Sqlite>, order: Order) -> series::BoxedQuery<'static, Sqlite> {
    let title = || lowercase(series::title);
    let chapters = || sql::<BigInt>("(SELECT COUNT(*) FROM chapters WHERE chapters.serie_id = series.id)");
    let query = match (order.key, order.descending) {
        (OrderKey::Title, false) => query.order(title().asc()),
        (OrderKey::Title, true) => query.order(title().desc()),
        (OrderKey::Updated, false) => query.order(series::last_modification.asc()),
        (OrderKey::Updated, true) => query.order(series::last_modification.desc()),
        (OrderKey::Created, false) => query.order(series::creation.asc()),
        (OrderKey::Created, true) => query.order(series::creation.desc()),
        (OrderKey::Chapters, false) => query.order(chapters().asc()),
        (OrderKey::Chapters, true) => query.order(chapters().desc()),
    };
    if order.descending {
        query.then_order_by(series::id.desc())
    } else {
        query.then_order_by(series::id.asc())
    }
}

/// The series having a credit of the persons asked for in each role, and none of those excluded: a person asked in a role
/// the serie gives them elsewhere is not enough.
fn with_credits(
    mut query: series::BoxedQuery<'static, Sqlite>,
    credits: &RoleCredits,
) -> series::BoxedQuery<'static, Sqlite> {
    let by_role = |credits: &[(i64, i64)]| {
        let mut roles: Vec<(i64, Vec<i64>)> = Vec::new();
        for (role, person) in credits {
            match roles.iter_mut().find(|(id, _)| id == role) {
                Some((_, people)) => people.push(*person),
                None => roles.push((*role, vec![*person])),
            }
        }
        roles
    };
    for (role, people) in by_role(&credits.included) {
        query = query.filter(
            series::id.eq_any(
                serie_persons::table
                    .filter(serie_persons::person_role_id.eq(role))
                    .filter(serie_persons::person_id.eq_any(people))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    for (role, people) in by_role(&credits.excluded) {
        query = query.filter(
            series::id.ne_all(
                serie_persons::table
                    .filter(serie_persons::person_role_id.eq(role))
                    .filter(serie_persons::person_id.eq_any(people))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    query
}

/// The visible series passing every filter that SQL alone decides: all but the chapter counts and read statuses, which
/// [`by_chapters`] applies.
fn filtered(visibility: Visibility, search: &Search, user_id: i64) -> series::BoxedQuery<'static, Sqlite> {
    let mut query = visible_series(visibility);
    // A hidden library is no library of the caller's: naming it would tell which visible series it holds.
    let visible_of = |ids: &[i64]| {
        visible_libraries(visibility)
            .filter(libraries::id.eq_any(ids.to_vec()))
            .select(libraries::id.nullable())
    };
    if !search.included_libraries.is_empty() {
        query = query.filter(series::library_id.eq_any(visible_of(&search.included_libraries)));
    }
    if !search.excluded_libraries.is_empty() {
        query = query.filter(
            series::library_id
                .is_null()
                .or(series::library_id.ne_all(visible_of(&search.excluded_libraries))),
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
fn by_chapters(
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
fn counts_chapters(search: &Search) -> bool {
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
