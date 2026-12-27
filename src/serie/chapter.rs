//! A chapter as stored.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::Text;
use manax_library::dto::chapter::{ChapterDto, LatestChapterDto};

use crate::schema::chapters;
use crate::visibility::{Visibility, visible_serie_ids};

#[derive(Queryable, Selectable)]
#[diesel(table_name = chapters, check_for_backend(diesel::sqlite::Sqlite))]
pub(crate) struct Chapter {
    pub(crate) id: i64,
    pub(crate) serie_id: i64,
    pub(crate) number: i64,
    pub(crate) title: Option<String>,
    pub(crate) number_of_pages: i64,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

impl Chapter {
    pub(crate) fn into_dto(self) -> ChapterDto {
        ChapterDto {
            id: self.id,
            serie_id: self.serie_id,
            number: self.number as u32,
            title: self.title,
            number_of_pages: self.number_of_pages as u32,
            creation: self.creation,
            last_modification: self.last_modification,
        }
    }
}

/// The ids of `count` series that got a chapter, those `visibility` shows, the newest first, from the place `first`
/// (from 0).
pub(crate) fn latest_series(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    first: i64,
    count: i64,
) -> QueryResult<Vec<i64>> {
    chapters::table
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .group_by(chapters::serie_id)
        .select(chapters::serie_id)
        .order((sql::<Text>("MAX(creation)").desc(), chapters::serie_id.desc()))
        .offset(first)
        .limit(count)
        .load(connection)
}

/// The last `count` series that got a chapter, those `visibility` shows, the newest first.
pub(crate) fn latest_chapters(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    count: i64,
) -> QueryResult<Vec<LatestChapterDto>> {
    let series = latest_series(connection, visibility, 0, count)?;
    let rows: Vec<(i64, i64, DateTime<Utc>)> = chapters::table
        .filter(chapters::serie_id.eq_any(&series))
        .select((chapters::serie_id, chapters::number, chapters::creation))
        .load(connection)?;
    let mut latest: HashMap<i64, (DateTime<Utc>, i64)> = HashMap::new();
    for (serie_id, number, creation) in rows {
        let held = latest.entry(serie_id).or_insert((creation, number));
        *held = (*held).max((creation, number));
    }
    Ok(series
        .into_iter()
        .filter_map(|serie_id| {
            let number = latest.get(&serie_id)?.1 as u32;
            Some(LatestChapterDto { serie_id, number })
        })
        .collect())
}
