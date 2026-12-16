//! The age-rating rule: an unrated serie is seen by everyone, a rated one by callers whose limit is at least its
//! rating's value. Series are read through [`visible_series`], and what hangs off a serie is kept to
//! [`visible_serie_ids`], so no query can leave the rule out. Libraries are rated themselves, by the same rule:
//! [`visible_libraries`], and so are tags: [`visible_tags`]. `Visibility::Everything` is for work that must cover
//! what the caller cannot see.

use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::Bool;
use diesel::sqlite::Sqlite;

use manax_library::dto::feature::FeatureType;

use crate::features::Features;
use crate::schema::{age_ratings, libraries, series, tags};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Everything,
    UpTo(i64),
}

/// What one reader gets of a serie.
#[derive(Debug, Clone, Copy)]
pub struct ReadContext {
    pub visibility: Visibility,
    /// Whether the `Persons` feature is on; off, series have no credits.
    pub credits: bool,
}

impl ReadContext {
    pub fn new(visibility: Visibility, features: &Features) -> Self {
        Self {
            visibility,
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
