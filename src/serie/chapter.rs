//! A chapter as stored, numbered or special.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use diesel::dsl::{count_star, sql};
use diesel::prelude::*;
use diesel::sql_types::Text;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{ChapterDto, ChapterPlace, LatestChapterDto, SpecialPlaceDto};

use crate::error::{ApiError, ApiResult};
use crate::files::ChapterFile;
use crate::reads::unsigned;
use crate::schema::{chapters, every_chapter};
use crate::visibility::{Sight, Visibility, visible_serie_ids};

/// A chapter of either kind. For a special one, `position` is there and `place` is the number it comes after.
#[derive(Queryable, Selectable)]
#[diesel(table_name = every_chapter, check_for_backend(diesel::sqlite::Sqlite))]
pub(crate) struct Chapter {
    pub(crate) id: i64,
    pub(crate) serie_id: i64,
    place: Option<i64>,
    position: Option<i64>,
    pub(crate) title: Option<String>,
    pub(crate) number_of_pages: i64,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

impl Chapter {
    /// `None` for a special chapter.
    pub(crate) fn number(&self) -> Option<u32> {
        self.place.filter(|_| self.position.is_none()).map(unsigned)
    }

    fn special(&self) -> Option<SpecialPlaceDto> {
        self.position.map(|position| SpecialPlaceDto {
            after: self.place.map(unsigned),
            position: unsigned(position),
        })
    }

    pub(crate) fn file(&self) -> ChapterFile {
        match (self.position, self.place) {
            (None, Some(number)) => ChapterFile::Numbered(number),
            _ => ChapterFile::Special(self.id),
        }
    }

    pub(crate) fn into_dto(self) -> ChapterDto {
        ChapterDto {
            id: self.id,
            serie_id: self.serie_id,
            number: self.number(),
            special: self.special(),
            title: self.title,
            number_of_pages: self.number_of_pages as u32,
            creation: self.creation,
            last_modification: self.last_modification,
        }
    }
}

/// The place of a chapter in its serie, from the columns of the views.
pub(crate) fn place_of(place: Option<i64>, position: Option<i64>) -> ChapterPlace {
    match position {
        Some(position) => ChapterPlace::special(SpecialPlaceDto {
            after: place.map(unsigned),
            position: unsigned(position),
        }),
        None => ChapterPlace::numbered(place.map_or(0, unsigned)),
    }
}

/// The chapter, when `sight` shows it.
pub(crate) fn find_chapter(connection: &mut SqliteConnection, sight: Sight, id: i64) -> QueryResult<Option<Chapter>> {
    sight
        .chapters()
        .filter(every_chapter::id.eq(id))
        .select(Chapter::as_select())
        .first(connection)
        .optional()
}

/// [`find_chapter`], or 404 `ChapterDoesNotExist`.
pub(crate) fn existing_chapter(connection: &mut SqliteConnection, sight: Sight, id: i64) -> ApiResult<Chapter> {
    find_chapter(connection, sight, id)?.ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
}

/// The chapters of these ids, by id. Asks nothing: whoever has the ids may see them.
pub(crate) fn load_chapters(connection: &mut SqliteConnection, ids: Vec<i64>) -> QueryResult<HashMap<i64, ChapterDto>> {
    Ok(every_chapter::table
        .filter(every_chapter::id.eq_any(ids))
        .select(Chapter::as_select())
        .load(connection)?
        .into_iter()
        .map(|chapter| (chapter.id, chapter.into_dto()))
        .collect())
}

/// How many chapters `sight` shows of each of these series. Series without any are left out.
pub(crate) fn count_chapters(
    connection: &mut SqliteConnection,
    sight: Sight,
    series: Vec<i64>,
) -> QueryResult<Vec<(i64, i64)>> {
    sight
        .chapters()
        .filter(every_chapter::serie_id.eq_any(series))
        .group_by(every_chapter::serie_id)
        .select((every_chapter::serie_id, count_star()))
        .load(connection)
}

/// The ids of `count` series that got a numbered chapter, those `visibility` shows, the newest first, from the place `first`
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

/// The last `count` series that got a numbered chapter, those `visibility` shows, the newest first.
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
