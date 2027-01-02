//! The age-rating rule: an unrated serie is seen by everyone, a rated one by callers whose limit is at least its
//! rating's value. Series are read through [`visible_series`], and what hangs off a serie is kept to
//! [`visible_serie_ids`], so no query can leave the rule out. Libraries are rated themselves, by the same rule:
//! [`visible_libraries`], and so are tags: [`visible_tags`]. `Visibility::Everything` is for work that must cover
//! what the caller cannot see. What hangs off a chapter is read through a [`Sight`], which adds the rule of the special
//! chapters: shown while their feature is on. What a user may see is worked out here alone, for a request
//! ([`visibility_of`]) as for the readers of an event ([`by_visibility`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use diesel::dsl::{AsExprOf, Filter, sql};
use diesel::expression::{SqlLiteral, UncheckedBind};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Bool};
use diesel::sqlite::Sqlite;

use manax_library::dto::feature::FeatureType;

use crate::db::Database;
use crate::error::ApiResult;
use crate::features::Features;
use crate::schema::{age_ratings, every_chapter, every_history, every_read, libraries, series, tags, users};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Visibility {
    Everything,
    UpTo(i64),
}

impl Visibility {
    /// Narrowed to series rated at most `max`, when there is one: never widened.
    pub fn at_most(self, max: Option<i64>) -> Self {
        match (self, max) {
            (_, None) => self,
            (Self::Everything, Some(max)) => Self::UpTo(max),
            (Self::UpTo(limit), Some(max)) => Self::UpTo(limit.min(max)),
        }
    }
}

/// What the user may see: everything while the `AgeRating` feature is off, without asking the database.
pub async fn visibility_of(db: &Database, features: &Features, user: i64) -> ApiResult<Visibility> {
    if !features.is_enabled(FeatureType::AgeRating) {
        return Ok(Visibility::Everything);
    }
    db.run(move |connection| Ok(limits(connection, &[user])?.remove(&user).unwrap_or(UNRATED_ONLY)))
        .await
}

/// These users, those who may see the same together.
pub fn by_visibility(
    connection: &mut SqliteConnection,
    features: &Features,
    users: &[i64],
) -> QueryResult<BTreeMap<Visibility, HashSet<i64>>> {
    let mut groups: BTreeMap<Visibility, HashSet<i64>> = BTreeMap::new();
    if !features.is_enabled(FeatureType::AgeRating) {
        if !users.is_empty() {
            groups.insert(Visibility::Everything, users.iter().copied().collect());
        }
        return Ok(groups);
    }
    let limits = limits(connection, users)?;
    for user in users {
        let visibility = limits.get(user).copied().unwrap_or(UNRATED_ONLY);
        groups.entry(visibility).or_default().insert(*user);
    }
    Ok(groups)
}

/// What a user who no longer exists may see.
const UNRATED_ONLY: Visibility = Visibility::UpTo(i64::MIN);

/// The limit of each of these users, those who no longer exist left out.
fn limits(connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<HashMap<i64, Visibility>> {
    let found: Vec<(i64, i64)> = users::table
        .inner_join(age_ratings::table)
        .filter(users::id.eq_any(ids))
        .select((users::id, age_ratings::value))
        .load(connection)?;
    Ok(found
        .into_iter()
        .map(|(user, limit)| (user, Visibility::UpTo(limit)))
        .collect())
}

/// What one reader sees of the chapters, and of the reads and the history of them: those of the series they may see, the
/// special ones only while their feature is on. The views of the chapters of both kinds are read through it, unless the
/// chapters at hand were already seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sight {
    series: Visibility,
    specials: bool,
}

/// The rows of `$table`, one of the views over the chapters, that `$sight` shows.
macro_rules! seen {
    ($sight:expr, $table:ident) => {{
        let of_kind = $table::special.le($sight.specials);
        let filter: SeenFilter<$table::table> = match $sight.series {
            Visibility::Everything => Box::new(of_kind),
            limited => Box::new(of_kind.and($table::serie_id.eq_any(visible_serie_ids(limited)))),
        };
        $table::table.filter(filter)
    }};
}

type SeenFilter<T> = Box<dyn BoxableExpression<T, Sqlite, SqlType = Bool>>;
type Seen<T> = Filter<T, SeenFilter<T>>;
type ChapterCount = SqlLiteral<BigInt, UncheckedBind<SqlLiteral<BigInt>, AsExprOf<bool, Bool>>>;

impl Sight {
    /// For work on a chapter whoever may see it.
    pub const EVERYTHING: Self = Self {
        series: Visibility::Everything,
        specials: true,
    };

    pub fn new(series: Visibility, features: &Features) -> Self {
        Self {
            series,
            specials: features.is_enabled(FeatureType::SpecialChapters),
        }
    }

    /// The series whose chapters are seen.
    pub fn series(self) -> Visibility {
        self.series
    }

    /// As [`Visibility::at_most`].
    pub fn at_most(self, max: Option<i64>) -> Self {
        Self {
            series: self.series.at_most(max),
            ..self
        }
    }

    /// The same chapters of every serie, hidden ones included: for the figures of the whole server.
    pub fn of_every_serie(self) -> Self {
        Self {
            series: Visibility::Everything,
            ..self
        }
    }

    pub fn chapters(self) -> Seen<every_chapter::table> {
        seen!(self, every_chapter)
    }

    /// The reads of every user.
    pub fn reads(self) -> Seen<every_read::table> {
        seen!(self, every_read)
    }

    /// The history of every user, what they took out of it included.
    pub fn history(self) -> Seen<every_history::table> {
        seen!(self, every_history)
    }

    /// How many chapters a serie has, to order a query of `series`. Asks nothing of the serie.
    pub fn chapter_count(self) -> ChapterCount {
        sql::<BigInt>("(SELECT COUNT(*) FROM every_chapter WHERE every_chapter.serie_id = series.id AND special <= ")
            .bind::<Bool, _>(self.specials)
            .sql(")")
    }
}

/// What one reader gets of a serie.
#[derive(Debug, Clone, Copy)]
pub struct ReadContext {
    /// The chapters counted are those seen.
    pub sight: Sight,
    /// Whether the `Persons` feature is on; off, series have no credits.
    pub credits: bool,
}

impl ReadContext {
    pub fn new(visibility: Visibility, features: &Features) -> Self {
        Self {
            sight: Sight::new(visibility, features),
            credits: features.is_enabled(FeatureType::Persons),
        }
    }
}

type SerieFilter = Box<dyn BoxableExpression<series::table, Sqlite, SqlType = Bool>>;

fn serie_filter(visibility: Visibility) -> SerieFilter {
    match visibility {
        Visibility::Everything => Box::new(sql::<Bool>("1")),
        Visibility::UpTo(limit) => Box::new(
            series::age_rating_id.is_null().or(series::age_rating_id
                .eq_any(
                    age_ratings::table
                        .filter(age_ratings::value.le(limit))
                        .select(age_ratings::id.nullable()),
                )
                .assume_not_null()),
        ),
    }
}

/// The series the caller may see.
pub fn visible_series(visibility: Visibility) -> series::BoxedQuery<'static, Sqlite> {
    series::table.filter(serie_filter(visibility)).into_boxed()
}

/// The ids of the series the caller may see, to filter what hangs off a serie with `serie_id.eq_any(...)`.
pub fn visible_serie_ids(visibility: Visibility) -> series::BoxedQuery<'static, Sqlite, diesel::sql_types::BigInt> {
    visible_series(visibility).select(series::id)
}

type LibraryFilter = Box<dyn BoxableExpression<libraries::table, Sqlite, SqlType = Bool>>;

fn library_filter(visibility: Visibility) -> LibraryFilter {
    match visibility {
        Visibility::Everything => Box::new(sql::<Bool>("1")),
        Visibility::UpTo(limit) => Box::new(
            libraries::age_rating_id.is_null().or(libraries::age_rating_id
                .eq_any(
                    age_ratings::table
                        .filter(age_ratings::value.le(limit))
                        .select(age_ratings::id.nullable()),
                )
                .assume_not_null()),
        ),
    }
}

/// The libraries the caller may see.
pub fn visible_libraries(visibility: Visibility) -> libraries::BoxedQuery<'static, Sqlite> {
    libraries::table.filter(library_filter(visibility)).into_boxed()
}

type TagFilter = Box<dyn BoxableExpression<tags::table, Sqlite, SqlType = Bool>>;

fn tag_filter(visibility: Visibility) -> TagFilter {
    match visibility {
        Visibility::Everything => Box::new(sql::<Bool>("1")),
        Visibility::UpTo(limit) => Box::new(
            tags::age_rating_id.is_null().or(tags::age_rating_id
                .eq_any(
                    age_ratings::table
                        .filter(age_ratings::value.le(limit))
                        .select(age_ratings::id.nullable()),
                )
                .assume_not_null()),
        ),
    }
}

/// The tags the caller may see.
pub fn visible_tags(visibility: Visibility) -> tags::BoxedQuery<'static, Sqlite> {
    tags::table.filter(tag_filter(visibility)).into_boxed()
}

/// The ids of the tags the caller may see, to filter the tags of a serie with `tag_id.eq_any(...)`.
pub fn visible_tag_ids(visibility: Visibility) -> tags::BoxedQuery<'static, Sqlite, diesel::sql_types::BigInt> {
    visible_tags(visibility).select(tags::id)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Arc;

    use diesel::connection::SimpleConnection;
    use diesel::prelude::*;
    use manax_library::dto::feature::{Feature, FeatureType};
    use tempfile::TempDir;

    use super::{Sight, Visibility, by_visibility, visibility_of, visible_serie_ids};
    use crate::db::{Connection, Database, DbError};
    use crate::features::Features;
    use crate::schema::{every_chapter, every_history, every_read};

    struct Fixture {
        db: Database,
        features: Arc<Features>,
        _folder: TempDir,
    }

    impl Fixture {
        /// Users 1 and 2 up to 12, 3 up to 18. Series 1 unrated, 2 rated 12, 3 rated 18.
        async fn new(age_rating: bool) -> Self {
            let folder = TempDir::new().unwrap();
            let db = Database::open(&folder.path().join("manax.db")).unwrap();
            let features = Features::load(folder.path()).unwrap();
            features
                .set(&[Feature {
                    key: FeatureType::AgeRating,
                    value: age_rating,
                }])
                .unwrap();
            let fixture = Self {
                db,
                features: Arc::new(features),
                _folder: folder,
            };
            fixture
                .run(|connection| {
                    connection.batch_execute(
                        "INSERT INTO age_ratings (id, name, value) VALUES (112, 'Up to 12', 12), (118, 'Up to 18', 18);
                         INSERT INTO users (id, username, password_hash, role, creation, age_rating_id) VALUES
                            (1, 'one', '', 1, '2026-01-01 00:00:00', 112),
                            (2, 'two', '', 1, '2026-01-01 00:00:00', 112),
                            (3, 'three', '', 1, '2026-01-01 00:00:00', 118);
                         INSERT INTO save_points (id, path, creation) VALUES (1, '/save', '2026-01-01 00:00:00');
                         INSERT INTO series (id, save_point_id, age_rating_id, title, status, creation, last_modification)
                         VALUES (1, 1, NULL, 'One', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
                                (2, 1, 112, 'Two', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
                                (3, 1, 118, 'Three', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00');",
                    )
                })
                .await;
            fixture
        }

        async fn run<T: Send + 'static>(
            &self,
            work: impl FnOnce(&mut Connection) -> QueryResult<T> + Send + 'static,
        ) -> T {
            self.db
                .run(move |connection| work(connection).map_err(DbError::from))
                .await
                .unwrap()
        }

        async fn groups(&self, users: &[i64]) -> BTreeMap<Visibility, HashSet<i64>> {
            let (features, users) = (self.features.clone(), users.to_vec());
            self.run(move |connection| by_visibility(connection, &features, &users))
                .await
        }

        async fn series(&self, visibility: Visibility) -> HashSet<i64> {
            self.run(move |connection| Ok(visible_serie_ids(visibility).load(connection)?.into_iter().collect()))
                .await
        }
    }

    #[tokio::test]
    async fn users_are_grouped_by_what_they_may_see() {
        let fixture = Fixture::new(true).await;
        let groups = fixture.groups(&[1, 2, 3, 99]).await;
        let expected = BTreeMap::from([
            (Visibility::UpTo(i64::MIN), HashSet::from([99])),
            (Visibility::UpTo(12), HashSet::from([1, 2])),
            (Visibility::UpTo(18), HashSet::from([3])),
        ]);
        assert_eq!(groups, expected);
        for (visibility, users) in expected {
            for user in users {
                let alone = visibility_of(&fixture.db, &fixture.features, user).await.unwrap();
                assert_eq!(alone, visibility, "user {user}");
            }
        }
    }

    #[tokio::test]
    async fn everyone_sees_everything_while_off() {
        let fixture = Fixture::new(false).await;
        assert_eq!(
            fixture.groups(&[1, 99]).await,
            BTreeMap::from([(Visibility::Everything, HashSet::from([1, 99]))])
        );
        assert!(fixture.groups(&[]).await.is_empty());
        let alone = visibility_of(&fixture.db, &fixture.features, 99).await.unwrap();
        assert_eq!(alone, Visibility::Everything);
        assert_eq!(fixture.series(alone).await, HashSet::from([1, 2, 3]));
    }

    #[tokio::test]
    async fn a_serie_is_seen_up_to_its_rating() {
        let fixture = Fixture::new(true).await;
        assert_eq!(fixture.series(Visibility::UpTo(i64::MIN)).await, HashSet::from([1]));
        assert_eq!(fixture.series(Visibility::UpTo(12)).await, HashSet::from([1, 2]));
        assert_eq!(fixture.series(Visibility::UpTo(18)).await, HashSet::from([1, 2, 3]));
    }

    /// A chapter, its read and its history are seen or hidden together, by their serie and by their kind.
    #[tokio::test]
    async fn a_sight_keeps_to_its_series_and_its_kinds_of_chapter() {
        let fixture = Fixture::new(true).await;
        // In each serie a numbered chapter and a special one, both read.
        fixture
            .run(|connection| {
                connection.batch_execute(
                    "INSERT INTO chapters (id, serie_id, number, number_of_pages, min_page_width, creation, last_modification)
                         SELECT id, id, 1, 5, 0, creation, creation FROM series;
                     INSERT INTO special_chapters (serie_id, position, title, number_of_pages, min_page_width, creation,
                            last_modification)
                         SELECT id, 0, 'Bonus', 5, 0, creation, creation FROM series;
                     INSERT INTO reads (chapter_id, user_id, page, date) SELECT id, 1, 2, creation FROM chapters;
                     INSERT INTO special_reads (chapter_id, user_id, page, date)
                         SELECT id, 1, 2, creation FROM special_chapters;
                     INSERT INTO history (chapter_id, user_id, date, seconds, listed)
                         SELECT id, 1, creation, 1, 1 FROM chapters;
                     INSERT INTO special_history (chapter_id, user_id, date, seconds, listed)
                         SELECT id, 1, creation, 1, 1 FROM special_chapters;",
                )
            })
            .await;
        let sight = |series, specials| Sight { series, specials };
        let up_to = Visibility::UpTo(12);
        for (sight, expected) in [
            (sight(up_to, false), vec![(1, false), (2, false)]),
            (sight(up_to, true), vec![(1, false), (1, true), (2, false), (2, true)]),
            (
                sight(up_to, false).of_every_serie(),
                vec![(1, false), (2, false), (3, false)],
            ),
            (Sight::EVERYTHING.at_most(Some(0)), vec![(1, false), (1, true)]),
            (
                Sight::EVERYTHING,
                vec![(1, false), (1, true), (2, false), (2, true), (3, false), (3, true)],
            ),
        ] {
            let seen: [Vec<(i64, bool)>; 3] = fixture
                .run(move |connection| {
                    Ok([
                        sight
                            .chapters()
                            .select((every_chapter::serie_id, every_chapter::special))
                            .load(connection)?,
                        sight
                            .reads()
                            .select((every_read::serie_id, every_read::special))
                            .load(connection)?,
                        sight
                            .history()
                            .select((every_history::serie_id, every_history::special))
                            .load(connection)?,
                    ])
                })
                .await;
            for mut rows in seen {
                rows.sort_unstable();
                assert_eq!(rows, expected, "{sight:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_rating_that_no_longer_exists_hides() {
        let fixture = Fixture::new(true).await;
        fixture
            .run(|connection| {
                connection.batch_execute(
                    "PRAGMA foreign_keys = OFF;
                     UPDATE series SET age_rating_id = 999 WHERE id = 2;
                     PRAGMA foreign_keys = ON;",
                )
            })
            .await;
        assert_eq!(fixture.series(Visibility::UpTo(18)).await, HashSet::from([1, 3]));
    }
}
