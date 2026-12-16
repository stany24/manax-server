//! Turning an uploaded archive into a chapter, done in the request. The archive is checked before the folder of the serie is
//! held, which only writing the file and its row needs, and stored as it was sent.

use std::io::Cursor;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::issue::IssueChapterAutomaticType;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;

use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::hub::{Audience, Rated};
use crate::images::{self, CheckedChapter};
use crate::issues::set_chapter_issue;
use crate::schema::{chapters, save_points, series};
use crate::serie::{Chapter, SerieChange, serie_changed};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series};

/// Adds the chapter to its serie.
pub(crate) async fn add(state: &AppState, uploader_id: i64, chapter: NewChapterDto, archive: Bytes) -> ApiResult<()> {
    let (checked, archive) = check(state, archive).await?;
    let held = state.serie_folders.hold(chapter.serie_id).await?;
    let settings = state.settings.current();
    let (serie_id, number) = (chapter.serie_id, chapter.number);
    let (pages, width) = (checked.pages as i64, checked.min_page_width);
    // On a blocking thread to its end, even when the request is dropped: a chapter must not stay without its file.
    let added = state
        .db
        .run(move |connection| -> ApiResult<Chapter> {
            let _held = held;
            let path = files::chapter(
                &save_point_of(connection, serie_id)?,
                serie_id,
                i64::from(number),
                settings.archive_format,
            );
            let now = Utc::now();
            let creation = not_later(chapter.creation, now).unwrap_or(now);
            let last_modification = not_later(chapter.last_modification, now).unwrap_or(now);
            // Saved before the file is written: the unique serie and number turn away a chapter uploaded twice before
            // it can overwrite the file of the first.
            let added = diesel::insert_into(chapters::table)
                .values((
                    chapters::serie_id.eq(serie_id),
                    chapters::uploader_id.eq(uploader_id),
                    chapters::number.eq(i64::from(number)),
                    chapters::title.eq(chapter.title),
                    chapters::number_of_pages.eq(pages),
                    chapters::min_page_width.eq(i64::from(width)),
                    chapters::creation.eq(creation),
                    chapters::last_modification.eq(last_modification),
                ))
                .returning(Chapter::as_returning())
                .get_result::<Chapter>(connection)
                .map_err(ApiError::taken(ErrorCode::ChapterAlreadyExists))?;
            if let Err(error) = files::write_atomically(&path, &archive) {
                tracing::error!(serie = serie_id, number, %error, "writing the chapter failed");
                diesel::delete(chapters::table.find(added.id)).execute(connection)?;
                return Err(ApiError::internal());
            }
            // A chapter dated elsewhere (a migration) leaves a serie modified since alone.
            connection.immediate_transaction(|connection| -> QueryResult<()> {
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
            })?;
            Ok(added)
        })
        .await?;
    raise_too_small(state, added.id, width).await?;
    tracing::info!("chapter {number} of serie {serie_id} added ({pages} pages), uploaded by user {uploader_id}");
    state
        .hub
        .notify(readers(serie_id), Notification::ChapterAdded(added.into_dto()));
    serie_changed(state, SerieChange::Chapters(serie_id)).await;
    Ok(())
}

/// Replaces the file of the chapter.
pub(crate) async fn replace(
    state: &AppState,
    chapter_id: i64,
    chapter: NewChapterDto,
    archive: Bytes,
) -> ApiResult<()> {
    let (checked, archive) = check(state, archive).await?;
    let held = state.serie_folders.hold(chapter.serie_id).await?;
    let settings = state.settings.current();
    let (serie_id, number) = (chapter.serie_id, chapter.number);
    let (pages, width) = (checked.pages as i64, checked.min_page_width);
    let replaced = state
        .db
        .run(move |connection| -> ApiResult<Chapter> {
            let _held = held;
            // Looked up once the folder is held: the chapter may be gone, the serie moved to another save point.
            let creation = chapters::table
                .find(chapter_id)
                .select(chapters::creation)
                .first::<DateTime<Utc>>(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))?;
            let path = files::chapter(
                &save_point_of(connection, serie_id)?,
                serie_id,
                i64::from(number),
                settings.archive_format,
            );
            // The previous file survives until the new one is complete.
            files::write_atomically(&path, &archive).map_err(|error| {
                tracing::error!(serie = serie_id, number, %error, "writing the chapter failed");
                ApiError::internal()
            })?;
            let now = Utc::now();
            Ok(diesel::update(chapters::table.find(chapter_id))
                .set((
                    chapters::title.eq(chapter.title),
                    chapters::number_of_pages.eq(pages),
                    chapters::min_page_width.eq(i64::from(width)),
                    chapters::creation.eq(not_later(chapter.creation, now).unwrap_or(creation)),
                    chapters::last_modification.eq(not_later(chapter.last_modification, now).unwrap_or(now)),
                ))
                .returning(Chapter::as_returning())
                .get_result::<Chapter>(connection)?)
        })
        .await?;
    raise_too_small(state, chapter_id, width).await?;
    tracing::info!("chapter {number} of serie {serie_id} replaced ({pages} pages)");
    state
        .hub
        .notify(readers(serie_id), Notification::ChapterUpdated(replaced.into_dto()));
    serie_changed(state, SerieChange::Chapters(serie_id)).await;
    Ok(())
}

async fn check(state: &AppState, archive: Bytes) -> ApiResult<(CheckedChapter, Bytes)> {
    let settings = state.settings.current();
    tokio::task::spawn_blocking(move || {
        images::check_chapter(
            Cursor::new(&archive[..]),
            settings.image_format,
            settings.max_chapter_width,
        )
        .map(|checked| (checked, archive))
    })
    .await?
    .map_err(|error| {
        tracing::warn!(%error, "chapter refused");
        ApiError::bad_request(ErrorCode::InvalidChapterData)
    })
}

/// Raises or clears the issue of a chapter whose narrowest page is `min_page_width` wide.
async fn raise_too_small(state: &AppState, chapter_id: i64, min_page_width: u32) -> ApiResult<()> {
    let min = state.settings.current().min_chapter_width;
    let changed = state
        .db
        .run(move |connection| -> ApiResult<bool> {
            Ok(set_chapter_issue(
                connection,
                chapter_id,
                IssueChapterAutomaticType::ImageTooSmall,
                min_page_width < min,
            )?)
        })
        .await?;
    if changed {
        state.hub.notify(
            Audience::Permission(Permission::ReadAllIssues),
            Notification::AutomaticChapterIssuesChanged(IssueChapterAutomaticType::ImageTooSmall),
        );
    }
    Ok(())
}

fn save_point_of(connection: &mut Connection, serie_id: i64) -> ApiResult<String> {
    visible_series(Visibility::Everything)
        .filter(series::id.eq(serie_id))
        .inner_join(save_points::table)
        .select(save_points::path)
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))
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
