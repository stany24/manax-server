//! A chapter as stored.

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::chapter::ChapterDto;

use crate::schema::chapters;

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
