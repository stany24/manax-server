//! The age-rating rule: an unrated serie is seen by everyone, a rated one by callers whose limit is at least its
//! rating's value. Series are read through [`visible_series`], and what hangs off a serie is kept to
//! [`visible_serie_ids`], so no query can leave the rule out. Libraries are rated themselves, by the same rule:
//! [`visible_libraries`]. `Visibility::Everything` is for work that must cover
//! what the caller cannot see.

use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::Bool;
use diesel::sqlite::Sqlite;

use crate::schema::{age_ratings, libraries, series};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Everything,
    UpTo(i64),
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
