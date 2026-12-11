//! The background tasks that turn an uploaded archive into a chapter (the C# `FixNewChapterBackGroundTask` and
//! `ReplaceChapterBackGroundTask`). The pages are converted before the folder of the serie is held, which only writing
//! the file and its row needs. The uploader alone is told of a failure; nobody is when the serie or the replaced
//! chapter is gone.

use std::io::Cursor;
use std::path::PathBuf;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::chapter::{ChapterUploadFailedDto, NewChapterDto};
use manax_library::dto::issue::IssueChapterAutomaticType;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use tokio::runtime::Handle;

use crate::db::{Connection, DbError};
use crate::files;
use crate::hub::{Audience, Rated};
use crate::images::{self, ConvertedChapter};
use crate::issues::set_chapter_issue;
use crate::routes::chapters::Chapter;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::tasks::{BackgroundTask, TaskKey, TaskPriority};
use crate::visibility::{Visibility, visible_series};

const NAME: &str = "Chapter fix";

pub(crate) struct NewChapter {
    pub(crate) state: AppState,
    pub(crate) uploader_id: i64,
    pub(crate) chapter: NewChapterDto,
    pub(crate) archive: Bytes,
}

pub(crate) struct ReplaceChapter {
    pub(crate) state: AppState,
    pub(crate) uploader_id: i64,
    pub(crate) chapter_id: i64,
    pub(crate) chapter: NewChapterDto,
    pub(crate) archive: Bytes,
}

impl BackgroundTask for NewChapter {
    fn name(&self) -> &'static str {
        NAME
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::ChapterFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::NewChapter {
            serie_id: self.chapter.serie_id,
            number: self.chapter.number,
            uploader_id: self.uploader_id,
        }
    }

    fn run(self: Box<Self>) {
        let Self {
            state,
            uploader_id,
            chapter,
            archive,
        } = *self;
        let (serie_id, number) = (chapter.serie_id, chapter.number);
        let Some((title, _)) = serie_of(&state, serie_id) else {
            return;
        };
        let failed = || notify_failed(&state, uploader_id, serie_id, &title, number);
        let Some(converted) = convert(&state, &chapter, archive) else {
            return failed();
        };

        let held = Handle::current().block_on(state.serie_folders.acquire(serie_id));
        // Looked up once the folder is held: the serie may have moved to another save point meanwhile.
        let Some((_, save_point)) = serie_of(&state, serie_id) else {
            return;
        };
        let path = chapter_path(&state, &save_point, serie_id, number);
        let now = Utc::now();
        let creation = not_later(chapter.creation, now).unwrap_or(now);
        let last_modification = not_later(chapter.last_modification, now).unwrap_or(now);
        let (pages, width) = (converted.pages as i64, i64::from(converted.min_page_width));
        // Saved before the file is written: the unique serie and number turn away a chapter uploaded twice before it
        // can overwrite the file of the first.
        let saved = database(&state, move |connection| {
            diesel::insert_into(chapters::table)
                .values((
                    chapters::serie_id.eq(serie_id),
                    chapters::uploader_id.eq(uploader_id),
                    chapters::number.eq(i64::from(number)),
                    chapters::title.eq(chapter.title),
                    chapters::number_of_pages.eq(pages),
                    chapters::min_page_width.eq(width),
                    chapters::creation.eq(creation),
                    chapters::last_modification.eq(last_modification),
                ))
                .returning(Chapter::as_returning())
                .get_result::<Chapter>(connection)
        });
        let added = match saved {
            Ok(added) => added,
            Err(error) => {
                tracing::warn!(serie = serie_id, number, %error, "chapter not saved, most likely uploaded twice");
                return failed();
            }
        };
        if let Err(error) = files::write_atomically(&path, &converted.file) {
            tracing::error!(serie = serie_id, number, %error, "writing the chapter failed");
            // A chapter must not stay listed without its file.
            let id = added.id;
            if let Err(error) = database(&state, move |connection| {
                diesel::delete(chapters::table.find(id)).execute(connection)
            }) {
                tracing::error!(chapter = id, %error, "the chapter without a file could not be removed");
            }
            return failed();
        }
        drop(held);
        raise_too_small(&state, added.id, converted.min_page_width);

        // A chapter dated elsewhere (a migration) leaves a serie modified since alone.
        let dated = database(&state, move |connection| {
            connection.immediate_transaction(|connection| {
                let modified: DateTime<Utc> = series::table
                    .find(serie_id)
                    .select(series::last_modification)
                    .first(connection)?;
                if creation > modified {
                    diesel::update(series::table.find(serie_id))
                        .set(series::last_modification.eq(creation))
                        .execute(connection)?;
                }
                Ok(())
            })
        });
        if let Err(error) = dated {
            tracing::error!(serie = serie_id, %error, "the serie could not be dated");
        }
        tracing::info!("chapter {number} of serie {serie_id} added ({pages} pages), uploaded by user {uploader_id}");
        state
            .hub
            .notify(readers(serie_id), Notification::ChapterAdded(added.into_dto()));
        state.hub.series_updated(vec![serie_id]);
    }
}

impl BackgroundTask for ReplaceChapter {
    fn name(&self) -> &'static str {
        NAME
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::ChapterFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::ChapterReplacement {
            chapter_id: self.chapter_id,
        }
    }

    fn run(self: Box<Self>) {
        let Self {
            state,
            uploader_id,
            chapter_id,
            chapter,
            archive,
        } = *self;
        let (serie_id, number) = (chapter.serie_id, chapter.number);
        let Some((title, _)) = serie_of(&state, serie_id) else {
            return;
        };
        let failed = || notify_failed(&state, uploader_id, serie_id, &title, number);
        let Some(converted) = convert(&state, &chapter, archive) else {
            return failed();
        };

        let _held = Handle::current().block_on(state.serie_folders.acquire(serie_id));
        let Some((_, save_point)) = serie_of(&state, serie_id) else {
            return;
        };
        let found = database(&state, move |connection| {
            chapters::table
                .find(chapter_id)
                .select(chapters::creation)
                .first::<DateTime<Utc>>(connection)
                .optional()
        });
        let creation = match found {
            Ok(Some(creation)) => creation,
            Ok(None) => return,
            Err(error) => {
                tracing::error!(chapter = chapter_id, %error, "cannot read the replaced chapter");
                return failed();
            }
        };
        // The previous file survives until the new one is complete.
        let path = chapter_path(&state, &save_point, serie_id, number);
        if let Err(error) = files::write_atomically(&path, &converted.file) {
            tracing::error!(serie = serie_id, number, %error, "writing the chapter failed");
            return failed();
        }
        let now = Utc::now();
        let creation = not_later(chapter.creation, now).unwrap_or(creation);
        let last_modification = not_later(chapter.last_modification, now).unwrap_or(now);
        let pages = converted.pages as i64;
        let min_page_width = converted.min_page_width;
        let saved = database(&state, move |connection| {
            diesel::update(chapters::table.find(chapter_id))
                .set((
                    chapters::title.eq(chapter.title),
                    chapters::number_of_pages.eq(pages),
                    chapters::min_page_width.eq(i64::from(converted.min_page_width)),
                    chapters::creation.eq(creation),
                    chapters::last_modification.eq(last_modification),
                ))
                .returning(Chapter::as_returning())
                .get_result::<Chapter>(connection)
        });
        match saved {
            Ok(replaced) => {
                raise_too_small(&state, chapter_id, min_page_width);
                tracing::info!("chapter {number} of serie {serie_id} replaced ({pages} pages)");
                state
                    .hub
                    .notify(readers(serie_id), Notification::ChapterUpdated(replaced.into_dto()));
            }
            Err(error) => {
                tracing::error!(chapter = chapter_id, %error, "the replaced chapter could not be saved");
                failed();
            }
        }
    }
}

/// Raises or clears the issue of a chapter whose narrowest page is `min_page_width` wide.
fn raise_too_small(state: &AppState, chapter_id: i64, min_page_width: u32) {
    let min = state.settings.current().min_chapter_width;
    let set = database(state, move |connection| {
        set_chapter_issue(
            connection,
            chapter_id,
            IssueChapterAutomaticType::ImageTooSmall,
            min_page_width < min,
        )
    });
    if let Err(error) = set {
        tracing::error!(chapter = chapter_id, %error, "the issue of a narrow chapter could not be saved");
    }
}

fn database<T: Send + 'static>(
    state: &AppState,
    work: impl FnOnce(&mut Connection) -> QueryResult<T> + Send + 'static,
) -> Result<T, DbError> {
    Handle::current().block_on(state.db.run(move |connection| work(connection).map_err(DbError::from)))
}

/// The title and save point of the serie; None when it is gone (logged).
fn serie_of(state: &AppState, serie_id: i64) -> Option<(String, String)> {
    let found = database(state, move |connection| {
        visible_series(Visibility::Everything)
            .filter(series::id.eq(serie_id))
            .inner_join(save_points::table)
            .select((series::title, save_points::path))
            .first::<(String, String)>(connection)
            .optional()
    });
    match found {
        Ok(Some(serie)) => Some(serie),
        Ok(None) => {
            tracing::error!(serie = serie_id, "serie of an uploaded chapter not found");
            None
        }
        Err(error) => {
            tracing::error!(serie = serie_id, %error, "cannot read the serie of an uploaded chapter");
            None
        }
    }
}

fn convert(state: &AppState, chapter: &NewChapterDto, archive: Bytes) -> Option<ConvertedChapter> {
    let settings = state.settings.current();
    images::convert_chapter(
        Cursor::new(archive),
        settings.image_format,
        settings.image_quality,
        settings.max_chapter_width,
    )
    .inspect_err(|error| {
        tracing::warn!(
            serie = chapter.serie_id,
            number = chapter.number,
            %error,
            "the pages of the chapter could not be read"
        );
    })
    .ok()
}

fn chapter_path(state: &AppState, save_point: &str, serie_id: i64, number: u32) -> PathBuf {
    files::chapter(
        save_point,
        serie_id,
        i64::from(number),
        state.settings.current().archive_format,
    )
}

/// The given date, none when later than now.
fn not_later(date: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    date.filter(|date| *date < now)
}

fn readers(serie_id: i64) -> Audience {
    Audience::Rated {
        permission: Permission::ReadChapters,
        content: Rated::Serie(serie_id),
        hidden: None,
    }
}

fn notify_failed(state: &AppState, uploader_id: i64, serie_id: i64, title: &str, number: u32) {
    state.hub.notify(
        Audience::User(uploader_id),
        Notification::ChapterUploadFailed(ChapterUploadFailedDto {
            serie_id,
            serie_title: title.to_owned(),
            number,
        }),
    );
}
