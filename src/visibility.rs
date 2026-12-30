//! The age-rating rule: an unrated serie is seen by everyone, a rated one by callers whose limit is at least its
//! rating's value. Series are read through [`visible_series`], and what hangs off a serie is kept to
//! [`visible_serie_ids`], so no query can leave the rule out. Libraries are rated themselves, by the same rule:
//! [`visible_libraries`], and so are tags: [`visible_tags`]. `Visibility::Everything` is for work that must cover
//! what the caller cannot see. What a user may see is worked out here alone, for a request ([`visibility_of`]) as for
//! the readers of an event ([`by_visibility`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::Bool;
use diesel::sqlite::Sqlite;

use manax_library::dto::feature::FeatureType;

use crate::db::Database;
use crate::error::ApiResult;
use crate::features::Features;
use crate::schema::{age_ratings, libraries, series, tags, users};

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

/// What one reader gets of a serie.
#[derive(Debug, Clone, Copy)]
pub struct ReadContext {
    pub visibility: Visibility,
    /// Whether the `Persons` feature is on; off, series have no credits.
    pub credits: bool,
    /// Whether the `SpecialChapters` feature is on; off, special chapters are not counted.
    pub specials: bool,
}

impl ReadContext {
    pub fn new(visibility: Visibility, features: &Features) -> Self {
        Self {
            visibility,
            credits: features.is_enabled(FeatureType::Persons),
            specials: features.specials(),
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

    use super::{Visibility, by_visibility, visibility_of, visible_serie_ids};
    use crate::db::{Connection, Database, DbError};
    use crate::features::Features;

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
