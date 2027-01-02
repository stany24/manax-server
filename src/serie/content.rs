//! Changing what the folder of a serie holds: its chapters, its images, the folder itself. Each change goes from the held
//! folder to the last event, in this order: the row and the file, the issues, the event of what changed, then
//! [`serie_changed`]. Once started it runs to its end, even when the client gives up and its request is dropped
//! ([`AppState::to_the_end`]). What is refused whatever the folder holds (an invalid archive) is refused before it is held.

use std::collections::BTreeSet;
use std::future::Future;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{
    ChapterDto, ChapterTitleDto, NewChapterDto, NewSpecialChapterDto, SpecialChapterUpdateDto, is_special,
};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::Status;
use manax_library::dto::setting::ArchiveFormat;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use super::{Chapter, SerieChange, existing_chapter, serie_changed};
use crate::auth::Caller;
use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::files::{ChapterFile, Staged};
use crate::hub::{Audience, Rated};
use crate::images::{self, CheckedChapter};
use crate::issues;
use crate::logging::sanitize;
use crate::reads;
use crate::schema::{chapters, series, special_chapters};
use crate::state::AppState;
use crate::storage::serie_files::{HeldSerie, SerieLocation, locate};
use crate::storage::{SERIE_FOLDER_WAIT, SerieFolder, free_serie_id};
use crate::visibility::{Sight, Visibility, visible_serie_ids, visible_series};

/// Holds the folder of the serie (503 `ServerBusy` while another does), then runs the change [to its end](AppState::to_the_end).
async fn change<T, F>(state: &AppState, serie_id: i64, change: impl FnOnce(AppState, SerieFolder) -> F) -> ApiResult<T>
where
    T: Send + 'static,
    F: Future<Output = ApiResult<T>> + Send + 'static,
{
    let held = state.serie_folders.hold(serie_id).await?;
    state.to_the_end(change(state.clone(), held)).await
}

/// Creates the serie and its folder. Returns its id.
pub(crate) async fn create(state: &AppState, caller: &Caller, title: String, save_point: i64) -> ApiResult<i64> {
    let (work, caller) = (state.clone(), caller.clone());
    state
        .to_the_end(async move {
            let state = work;
            let id = state
                .db
                .run({
                    let title = title.clone();
                    move |connection| -> ApiResult<i64> {
                        let now = Utc::now();
                        let inserted = connection.immediate_transaction(|connection| {
                            diesel::insert_into(series::table)
                                .values((
                                    series::id.eq(free_serie_id(connection)?),
                                    series::save_point_id.eq(save_point),
                                    series::title.eq(&title),
                                    series::description.eq(""),
                                    series::status.eq(Status::Ongoing as i32),
                                    series::creation.eq(now),
                                    series::last_modification.eq(now),
                                ))
                                .returning(series::id)
                                .get_result(connection)
                        });
                        match inserted {
                            Ok(id) => Ok(id),
                            // Its save point was deleted since it was chosen.
                            Err(diesel::result::Error::DatabaseError(
                                diesel::result::DatabaseErrorKind::ForeignKeyViolation,
                                _,
                            )) => Err(ApiError::bad_request(ErrorCode::NoSavePointAvailable)),
                            Err(error) => Err(error.into()),
                        }
                    }
                })
                .await?;

            // Made where the serie is once its folder is held: it may have been moved off a save point being deleted.
            let Some(folder) = state.serie_folders.try_acquire(id, SERIE_FOLDER_WAIT).await else {
                // Undone, so that trying again does not create it twice.
                state
                    .db
                    .run(move |connection| -> ApiResult<usize> {
                        Ok(diesel::delete(series::table.find(id)).execute(connection)?)
                    })
                    .await?;
                return Err(ApiError::busy());
            };
            // Held to the end of the creation.
            let created = state
                .db
                .run(move |connection| -> ApiResult<_> {
                    // Whatever its rating: the caller just made it.
                    match folder.locate(connection, Visibility::Everything) {
                        Ok(serie) => Ok(Some(serie)),
                        Err(error) if error.code == ErrorCode::SerieDoesNotExist => Ok(None),
                        Err(error) => Err(error),
                    }
                })
                .await?;
            if let Some(serie) = &created
                && let Err(error) = serie.create_folder().await
            {
                tracing::error!(serie = id, %error, "creating the serie folder failed");
            }

            tracing::info!(
                "{} created serie {id} ({}) on save point {save_point}",
                caller.log_name(),
                LogName::serie(id, sanitize(&title))
            );
            serie_changed(&state, SerieChange::Created(id)).await;
            Ok(id)
        })
        .await
}

/// Deletes the serie and its folder, with everything in it.
pub(crate) async fn delete(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    let caller = caller.clone();
    change(state, id, async move |state, held| {
        let visibility = caller.visibility;
        let (title, serie) = state
            .db
            .run(move |connection| -> ApiResult<_> {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let serie = held.locate(connection, visibility)?;
                    let title: String = visible_series(visibility)
                        .filter(series::id.eq(id))
                        .select(series::title)
                        .first(connection)?;
                    diesel::delete(series::table.find(id)).execute(connection)?;
                    Ok((title, serie))
                })
            })
            .await?;
        let folder = serie.folder();
        if let Err(error) = serie.remove_folder().await {
            tracing::error!(
                serie = id,
                %error,
                "deleting {} failed",
                LogName::path(folder.to_string_lossy())
            );
        }
        tracing::info!(
            "{} deleted serie {id} ({}) and {}",
            caller.log_name(),
            LogName::serie(id, sanitize(&title)),
            LogName::path(folder.to_string_lossy())
        );
        serie_changed(&state, SerieChange::Deleted(id)).await;
        Ok(())
    })
    .await
}

/// What the row of a new chapter holds of its own, by kind.
enum NewRow {
    Numbered {
        number: i64,
        title: Option<String>,
    },
    /// Goes after the special chapters already at its place.
    Special {
        after: Option<i64>,
        title: String,
    },
}

/// What both kinds of chapter store alike.
struct Common {
    serie_id: i64,
    uploader_id: i64,
    pages: i64,
    min_page_width: i64,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

impl NewRow {
    /// Writes the archive beside its place. A special chapter has no name yet: it is the id its row will get.
    async fn stage(&self, serie: &HeldSerie, format: ArchiveFormat, archive: Bytes) -> ApiResult<Staged> {
        match self {
            Self::Numbered { number, .. } => stage(serie, ChapterFile::Numbered(*number), format, archive).await,
            Self::Special { .. } => serie.stage_new_special(archive).await.map_err(|error| {
                tracing::error!(serie = serie.serie_id(), %error, "writing a special chapter failed");
                ApiError::internal()
            }),
        }
    }

    /// 409 `ChapterAlreadyExists` when the serie has the number.
    fn check_free(&self, connection: &mut SqliteConnection, serie_id: i64) -> ApiResult<()> {
        let Self::Numbered { number, .. } = self else {
            return Ok(());
        };
        let taken = chapters::table
            .filter(chapters::serie_id.eq(serie_id))
            .filter(chapters::number.eq(number));
        if diesel::select(diesel::dsl::exists(taken)).get_result(connection)? {
            return Err(ApiError::conflict(ErrorCode::ChapterAlreadyExists));
        }
        Ok(())
    }

    /// Returns the id of the chapter and its file.
    fn insert(self, connection: &mut SqliteConnection, common: &Common) -> ApiResult<(i64, ChapterFile)> {
        match self {
            Self::Numbered { number, title } => {
                let id = diesel::insert_into(chapters::table)
                    .values((
                        chapters::serie_id.eq(common.serie_id),
                        chapters::uploader_id.eq(common.uploader_id),
                        chapters::number.eq(number),
                        chapters::title.eq(title),
                        chapters::number_of_pages.eq(common.pages),
                        chapters::min_page_width.eq(common.min_page_width),
                        chapters::creation.eq(common.creation),
                        chapters::last_modification.eq(common.last_modification),
                    ))
                    .returning(chapters::id)
                    .get_result(connection)
                    .map_err(ApiError::taken(ErrorCode::ChapterAlreadyExists))?;
                Ok((id, ChapterFile::Numbered(number)))
            }
            Self::Special { after, title } => {
                let position = next_position(connection, common.serie_id, after)?;
                let id = diesel::insert_into(special_chapters::table)
                    .values((
                        special_chapters::serie_id.eq(common.serie_id),
                        special_chapters::uploader_id.eq(common.uploader_id),
                        special_chapters::after_number.eq(after),
                        special_chapters::position.eq(position),
                        special_chapters::title.eq(title),
                        special_chapters::number_of_pages.eq(common.pages),
                        special_chapters::min_page_width.eq(common.min_page_width),
                        special_chapters::creation.eq(common.creation),
                        special_chapters::last_modification.eq(common.last_modification),
                    ))
                    .returning(special_chapters::id)
                    .get_result(connection)?;
                Ok((id, ChapterFile::Special(id)))
            }
        }
    }
}

/// Adds the numbered chapter to its serie.
pub(crate) async fn add_chapter(
    state: &AppState,
    caller: &Caller,
    chapter: NewChapterDto,
    archive: Bytes,
) -> ApiResult<()> {
    let row = NewRow::Numbered {
        number: i64::from(chapter.number),
        title: chapter.title,
    };
    let dates = (chapter.creation, chapter.last_modification);
    add(state, caller, chapter.serie_id, row, dates, archive).await
}

/// Adds the special chapter to its serie, after those already at its place.
pub(crate) async fn add_special(
    state: &AppState,
    caller: &Caller,
    chapter: NewSpecialChapterDto,
    archive: Bytes,
) -> ApiResult<()> {
    let row = NewRow::Special {
        after: chapter.after.map(i64::from),
        title: special_title(&chapter.title)?,
    };
    let dates = (chapter.creation, chapter.last_modification);
    add(state, caller, chapter.serie_id, row, dates, archive).await
}

/// Adds a chapter of either kind: 404 `SerieDoesNotExist` when the caller may not see the serie. `creation` and
/// `last_modification` are now when not given.
async fn add(
    state: &AppState,
    caller: &Caller,
    serie_id: i64,
    row: NewRow,
    (creation, last_modification): (Option<DateTime<Utc>>, Option<DateTime<Utc>>),
    archive: Bytes,
) -> ApiResult<()> {
    let (uploader_id, visibility) = (caller.user_id(), caller.visibility);
    // Checked before the archive is read, then again once the folder is held.
    let row = state
        .db
        .run(move |connection| -> ApiResult<_> {
            locate(connection, visibility, serie_id)?;
            row.check_free(connection, serie_id)?;
            Ok(row)
        })
        .await?;
    let (checked, archive) = check(state, archive).await?;
    change(state, serie_id, async move |state, held| {
        let format = state.settings.current().archive_format;
        let (pages, width) = (checked.pages as i64, checked.min_page_width);
        let (serie, row) = state
            .db
            .run(move |connection| -> ApiResult<_> {
                row.check_free(connection, serie_id)?;
                Ok((held.locate(connection, visibility)?, row))
            })
            .await?;
        let staged = row.stage(&serie, format, archive).await?;
        let location = SerieLocation::clone(&serie);
        let (added, file) = state
            .db
            .run(move |connection| -> ApiResult<_> {
                let now = Utc::now();
                let common = Common {
                    serie_id,
                    uploader_id,
                    pages,
                    min_page_width: i64::from(width),
                    creation: not_later(creation, now).unwrap_or(now),
                    last_modification: not_later(last_modification, now).unwrap_or(now),
                };
                // Saved before the file is in place: the unique serie and number turn away a chapter uploaded twice before
                // it can overwrite the file of the first. Both or neither, even after a crash: the row counts once the file
                // is there.
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let (id, file) = row.insert(connection, &common)?;
                    // A chapter dated elsewhere (a migration) leaves a serie modified since alone.
                    serie_got_chapter(connection, serie_id, common.creation)?;
                    let added = stored(connection, id)?;
                    staged
                        .commit_as(&location.chapter(file, format))
                        .map_err(|error| unstored(serie_id, file, error))?;
                    Ok((added, file))
                })
            })
            .await?;
        drop(serie);
        pages_changed(&state, file, added.id, width).await;
        tracing::info!("chapter {file} of serie {serie_id} added ({pages} pages), uploaded by user {uploader_id}");
        state.hub.notify(
            readers(serie_id, Permission::ReadChapters),
            Notification::ChapterAdded(added),
        );
        let change = SerieChange::Chapters {
            id: serie_id,
            number: number_of(file),
        };
        serie_changed(&state, change).await;
        Ok(())
    })
    .await
}

/// What the replacement of a chapter changes besides its file.
enum Replacement {
    Numbered {
        title: Option<String>,
        /// Kept when not given.
        creation: Option<DateTime<Utc>>,
        last_modification: Option<DateTime<Utc>>,
    },
    /// Its title and place are kept.
    Special,
}

impl Replacement {
    fn update(self, connection: &mut SqliteConnection, id: i64, pages: i64, min_page_width: i64) -> QueryResult<usize> {
        let now = Utc::now();
        match self {
            Self::Numbered {
                title,
                creation,
                last_modification,
            } => diesel::update(chapters::table.find(id))
                .set((
                    chapters::title.eq(title),
                    chapters::number_of_pages.eq(pages),
                    chapters::min_page_width.eq(min_page_width),
                    not_later(creation, now).map(|creation| chapters::creation.eq(creation)),
                    chapters::last_modification.eq(not_later(last_modification, now).unwrap_or(now)),
                ))
                .execute(connection),
            Self::Special => diesel::update(special_chapters::table.find(id))
                .set((
                    special_chapters::number_of_pages.eq(pages),
                    special_chapters::min_page_width.eq(min_page_width),
                    special_chapters::last_modification.eq(now),
                ))
                .execute(connection),
        }
    }
}

/// Replaces the file of the chapter the serie has at this number, with its title and the dates given.
pub(crate) async fn replace_chapter(
    state: &AppState,
    caller: &Caller,
    chapter: NewChapterDto,
    archive: Bytes,
) -> ApiResult<()> {
    let (serie_id, number, visibility) = (chapter.serie_id, i64::from(chapter.number), caller.visibility);
    let id = state
        .db
        .run(move |connection| -> ApiResult<i64> {
            chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::number.eq(number))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(chapters::id)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    let replacement = Replacement::Numbered {
        title: chapter.title,
        creation: chapter.creation,
        last_modification: chapter.last_modification,
    };
    replace(state, caller, serie_id, id, replacement, archive).await
}

/// Replaces the file of the special chapter, its title and place kept.
pub(crate) async fn replace_special(state: &AppState, caller: &Caller, id: i64, archive: Bytes) -> ApiResult<()> {
    let serie_id = find_special(state, caller, id).await?.serie_id;
    replace(state, caller, serie_id, id, Replacement::Special, archive).await
}

/// Replaces the file of a chapter of either kind: 404 `ChapterDoesNotExist` when the caller may not see it.
async fn replace(
    state: &AppState,
    caller: &Caller,
    serie_id: i64,
    id: i64,
    replacement: Replacement,
    archive: Bytes,
) -> ApiResult<()> {
    let sight = caller.sight(&state.features);
    let (checked, archive) = check(state, archive).await?;
    change(state, serie_id, async move |state, held| {
        let format = state.settings.current().archive_format;
        let (pages, width) = (checked.pages as i64, checked.min_page_width);
        let (serie, file) = state
            .db
            .run(move |connection| -> ApiResult<_> {
                // Looked up again once the folder is held: the chapter may be gone, or hidden from the caller.
                let file = existing_chapter(connection, sight, id)?.file();
                Ok((held.locate(connection, sight.series())?, file))
            })
            .await?;
        let staged = stage(&serie, file, format, archive).await?;
        let (replaced, moved) = state
            .db
            .run(move |connection| -> ApiResult<_> {
                // The file goes in place last, the row being undone if it cannot: the previous one survives until then.
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let before = stored(connection, id)?.number_of_pages;
                    replacement.update(connection, id, pages, i64::from(width))?;
                    let replaced = stored(connection, id)?;
                    let moved = reads::move_to_replacement(connection, id, before, replaced.number_of_pages)?;
                    staged.commit().map_err(|error| unstored(serie_id, file, error))?;
                    Ok((replaced, moved))
                })
            })
            .await?;
        drop(serie);
        pages_changed(&state, file, id, width).await;
        tracing::info!("chapter {file} of serie {serie_id} replaced ({pages} pages)");
        state.hub.notify(
            readers(serie_id, Permission::ReadChapters),
            Notification::ChapterUpdated(replaced),
        );
        reads::announce_moved(&state, moved);
        let change = SerieChange::Chapters {
            id: serie_id,
            number: None,
        };
        serie_changed(&state, change).await;
        Ok(())
    })
    .await
}

/// Checks the pages of a chapter just written. The issues are about numbered chapters alone.
async fn pages_changed(state: &AppState, file: ChapterFile, id: i64, min_page_width: u32) {
    if let ChapterFile::Numbered(_) = file {
        issues::chapter_stored(state, id, min_page_width).await;
    }
}

/// `None` for a special chapter.
fn number_of(file: ChapterFile) -> Option<i64> {
    match file {
        ChapterFile::Numbered(number) => Some(number),
        ChapterFile::Special(_) => None,
    }
}

/// Changes the titles of the numbered chapters the caller may see, nothing else of them: their dates and their serie's stay.
/// The folders are not held, no file changes.
pub(crate) async fn set_chapter_titles(
    state: &AppState,
    caller: &Caller,
    titles: Vec<ChapterTitleDto>,
) -> ApiResult<()> {
    let caller = caller.clone();
    let visibility = caller.visibility;
    let work = move |connection: &mut Connection| {
        connection.immediate_transaction(|connection| -> ApiResult<Vec<ChapterDto>> {
            let mut changed = Vec::new();
            for ChapterTitleDto { id, title } in titles {
                let title = title.filter(|title| !title.trim().is_empty());
                let current: Option<Option<String>> = chapters::table
                    .find(id)
                    .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                    .select(chapters::title)
                    .first(connection)
                    .optional()?;
                if current.is_none_or(|current| current == title) {
                    continue;
                }
                diesel::update(chapters::table.find(id))
                    .set(chapters::title.eq(title))
                    .execute(connection)?;
                changed.push(stored(connection, id)?);
            }
            Ok(changed)
        })
    };
    let follow = async move |state: AppState, changed: Vec<ChapterDto>| {
        tracing::info!("{} changed the titles of {} chapters", caller.log_name(), changed.len());
        let series: BTreeSet<i64> = changed.iter().map(|chapter| chapter.serie_id).collect();
        for chapter in changed {
            state.hub.notify(
                readers(chapter.serie_id, Permission::ReadChapters),
                Notification::ChapterUpdated(chapter),
            );
        }
        for serie_id in series {
            serie_changed(
                &state,
                SerieChange::Chapters {
                    id: serie_id,
                    number: None,
                },
            )
            .await;
        }
    };
    state.change(work, follow).await
}

/// The chapter of either kind, or 404 `ChapterDoesNotExist` when there is none for the caller: a special one only while
/// their feature is on.
async fn find(state: &AppState, caller: &Caller, id: i64) -> ApiResult<Chapter> {
    let sight = caller.sight(&state.features);
    state
        .db
        .run(move |connection| existing_chapter(connection, sight, id))
        .await
}

/// Deletes the chapter, numbered or special, and its file.
pub(crate) async fn delete_chapter(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    let serie_id = find(state, caller, id).await?.serie_id;
    let caller = caller.clone();
    change(state, serie_id, async move |state, held| {
        // Looked up again once the folder is held: the chapter may be gone.
        let file = find(&state, &caller, id).await?.file();
        let serie = state
            .db
            .run(move |connection| -> ApiResult<_> {
                // Located before the row goes: a failure leaves the chapter whole.
                let serie = held.locate(connection, Visibility::Everything)?;
                if is_special(id) {
                    diesel::delete(special_chapters::table.find(id)).execute(connection)?;
                } else {
                    diesel::delete(chapters::table.find(id)).execute(connection)?;
                }
                Ok(serie)
            })
            .await?;
        let format = state.settings.current().archive_format;
        if let Err(error) = serie.remove_chapter(file, format).await {
            tracing::error!(
                chapter = id,
                %error,
                "deleting {} failed",
                LogName::path(serie.chapter(file, format).to_string_lossy())
            );
        }
        tracing::info!(
            "{} deleted chapter {file} of serie {serie_id} ({id})",
            caller.log_name()
        );
        state.hub.notify(
            Audience::Permission(Permission::ReadChapters),
            Notification::ChapterRemoved(id),
        );
        let number = number_of(file);
        serie_changed(&state, SerieChange::Chapters { id: serie_id, number }).await;
        Ok(())
    })
    .await
}

/// The title of a special chapter, which stands for its number: 400 `InvalidChapterData` for a blank one.
fn special_title(title: &str) -> ApiResult<String> {
    match title.trim() {
        "" => Err(ApiError::bad_request(ErrorCode::InvalidChapterData)),
        title => Ok(title.to_owned()),
    }
}

/// The position after the special chapters already at this place.
fn next_position(connection: &mut SqliteConnection, serie_id: i64, after: Option<i64>) -> QueryResult<i64> {
    let last: Option<i64> = special_chapters::table
        .filter(special_chapters::serie_id.eq(serie_id))
        .filter(special_chapters::after_number.is(after))
        .select(diesel::dsl::max(special_chapters::position))
        .first(connection)?;
    Ok(last.map_or(0, |last| last + 1))
}

/// Changes the title and the place of the special chapter. One that moves goes after those already there. Its folder is
/// not held, no file changes.
pub(crate) async fn update_special(
    state: &AppState,
    caller: &Caller,
    id: i64,
    update: SpecialChapterUpdateDto,
) -> ApiResult<()> {
    let title = special_title(&update.title)?;
    let serie_id = find_special(state, caller, id).await?.serie_id;
    let caller = caller.clone();
    let work = move |connection: &mut Connection| {
        connection.immediate_transaction(|connection| -> ApiResult<ChapterDto> {
            let (current, position): (Option<i64>, i64) = special_chapters::table
                .find(id)
                .select((special_chapters::after_number, special_chapters::position))
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))?;
            let after = update.after.map(i64::from);
            let position = if after == current {
                position
            } else {
                next_position(connection, serie_id, after)?
            };
            diesel::update(special_chapters::table.find(id))
                .set((
                    special_chapters::title.eq(title),
                    special_chapters::after_number.eq(after),
                    special_chapters::position.eq(position),
                ))
                .execute(connection)?;
            stored(connection, id)
        })
    };
    let follow = async move |state: AppState, updated: ChapterDto| {
        tracing::info!("{} changed special chapter {id} of serie {serie_id}", caller.log_name());
        state.hub.notify(
            readers(serie_id, Permission::ReadChapters),
            Notification::ChapterUpdated(updated),
        );
        serie_changed(
            &state,
            SerieChange::Chapters {
                id: serie_id,
                number: None,
            },
        )
        .await;
    };
    state.change(work, follow).await
}

/// [`find`], for a special chapter alone.
async fn find_special(state: &AppState, caller: &Caller, id: i64) -> ApiResult<Chapter> {
    if !is_special(id) {
        return Err(ApiError::not_found(ErrorCode::ChapterDoesNotExist));
    }
    find(state, caller, id).await
}

/// The chapter of either kind, whoever may see it.
fn any_chapter(connection: &mut SqliteConnection, id: i64) -> ApiResult<Chapter> {
    existing_chapter(connection, Sight::EVERYTHING, id)
}

/// The chapter just written, as told.
fn stored(connection: &mut SqliteConnection, id: i64) -> ApiResult<ChapterDto> {
    any_chapter(connection, id).map(Chapter::into_dto)
}

/// A serie changes with its newest chapter, unless it did since. In the transaction of the caller.
fn serie_got_chapter(connection: &mut SqliteConnection, serie_id: i64, creation: DateTime<Utc>) -> QueryResult<()> {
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
}

/// A picture of a serie.
#[derive(Clone, Copy)]
pub(crate) enum Image {
    Poster,
    Banner,
}

impl Image {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Poster => "poster",
            Self::Banner => "banner",
        }
    }

    fn path(self, serie: &SerieLocation) -> PathBuf {
        match self {
            Self::Poster => serie.poster(),
            Self::Banner => serie.banner(),
        }
    }

    /// 412 when only a first image was wanted and there is one.
    pub(crate) fn check_absent(self, serie: &SerieLocation, only_when_absent: bool) -> ApiResult<()> {
        if only_when_absent && self.path(serie).exists() {
            let code = match self {
                Self::Poster => ErrorCode::PosterAlreadyExists,
                Self::Banner => ErrorCode::BannerAlreadyExists,
            };
            return Err(ApiError::new(StatusCode::PRECONDITION_FAILED, code));
        }
        Ok(())
    }
}

/// Writes the image, already checked, over the one there unless `only_when_absent`. Returns whether there was none.
pub(crate) async fn set_image(
    state: &AppState,
    caller: &Caller,
    id: i64,
    image: Image,
    bytes: Bytes,
    only_when_absent: bool,
) -> ApiResult<bool> {
    let caller = caller.clone();
    change(state, id, async move |state, held| {
        let visibility = caller.visibility;
        let serie = state
            .db
            .run(move |connection| held.locate(connection, visibility))
            .await?;
        image.check_absent(&serie, only_when_absent)?;
        let path = image.path(&serie);
        let created = !path.exists();
        let (serie, written) = tokio::task::spawn_blocking(move || {
            let written = match image {
                Image::Poster => serie.write_poster(&bytes),
                Image::Banner => serie.write_banner(&bytes),
            };
            (serie, written)
        })
        .await?;
        written.map_err(|error| unwritten(&path, error))?;
        if let Image::Poster = image {
            issues::poster_changed(&state, id, path).await;
        }
        drop(serie);
        tracing::info!("{} set the {} of serie {id}", caller.log_name(), image.name());
        let notification = match image {
            Image::Poster => Notification::PosterUpdated(id),
            Image::Banner => Notification::BannerUpdated(id),
        };
        state.hub.notify(readers(id, Permission::ReadSeries), notification);
        Ok(created)
    })
    .await
}

/// Writes the archive beside the file of the chapter, before a connection is taken to put it in place: as large as they
/// are, a few at once would leave the other requests without one.
async fn stage(serie: &HeldSerie, file: ChapterFile, format: ArchiveFormat, archive: Bytes) -> ApiResult<Staged> {
    serie
        .stage_chapter(file, format, archive)
        .await
        .map_err(|error| unstored(serie.serie_id(), file, error))
}

fn unstored(serie_id: i64, file: ChapterFile, error: std::io::Error) -> ApiError {
    tracing::error!(serie = serie_id, chapter = %file, %error, "writing the chapter failed");
    ApiError::internal()
}

fn unwritten(path: &Path, error: std::io::Error) -> ApiError {
    tracing::error!(%error, "cannot write {}", LogName::path(path.to_string_lossy()));
    ApiError::internal()
}

async fn check(state: &AppState, archive: Bytes) -> ApiResult<(CheckedChapter, Bytes)> {
    let settings = state.settings.current();
    let max_pages = state.limits.current().max_chapter_pages;
    tokio::task::spawn_blocking(move || {
        images::check_chapter(
            Cursor::new(&archive[..]),
            settings.image_format,
            settings.max_chapter_width,
            max_pages,
        )
        .map(|checked| (checked, archive))
    })
    .await?
    .map_err(|error| {
        tracing::warn!(%error, "chapter refused");
        ApiError::bad_request(ErrorCode::InvalidChapterData)
    })
}

/// The given date, none when later than now.
fn not_later(date: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    date.filter(|date| *date < now)
}

/// Those holding the permission who may see the serie.
fn readers(serie_id: i64, permission: Permission) -> Audience {
    Audience::Rated {
        permission,
        content: Rated::Serie(serie_id),
        hidden: None,
    }
}
