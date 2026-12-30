//! Where the files of a serie are and, while its folder is held, writing and removing them. A save point deletion may
//! move a serie: what writes is only had from the held folder, so a path is never looked up before the lock.

use std::io;
use std::ops::Deref;
use std::path::PathBuf;

use axum::body::Bytes;
use diesel::SqliteConnection;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::setting::ArchiveFormat;

use super::SerieFolder;
use crate::backup::journal;
use crate::error::{ApiError, ApiResult};
use crate::files::{self, ChapterFile};
use crate::schema::{save_points, series};
use crate::visibility::{Visibility, visible_series};

/// The paths of a serie's files. Only for reading them: it may move meanwhile.
#[derive(Clone)]
pub struct SerieLocation {
    save_point: String,
    serie_id: i64,
}

impl SerieLocation {
    /// For a query that joins the save point itself.
    pub fn new(save_point: String, serie_id: i64) -> Self {
        Self { save_point, serie_id }
    }

    pub fn serie_id(&self) -> i64 {
        self.serie_id
    }

    pub fn folder(&self) -> PathBuf {
        files::serie_folder(&self.save_point, self.serie_id)
    }

    pub fn poster(&self) -> PathBuf {
        files::poster(&self.save_point, self.serie_id)
    }

    pub fn banner(&self) -> PathBuf {
        files::banner(&self.save_point, self.serie_id)
    }

    pub fn chapter(&self, file: ChapterFile, format: ArchiveFormat) -> PathBuf {
        files::chapter(&self.save_point, self.serie_id, file, format)
    }
}

/// Where the serie is, or 404 `SerieDoesNotExist` when there is none the caller may see.
pub fn locate(connection: &mut SqliteConnection, visibility: Visibility, serie_id: i64) -> ApiResult<SerieLocation> {
    visible_series(visibility)
        .inner_join(save_points::table)
        .filter(series::id.eq(serie_id))
        .select(save_points::path)
        .first(connection)
        .optional()?
        .map(|save_point| SerieLocation::new(save_point, serie_id))
        .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))
}

/// A serie whose folder is held: its location stands, and its files may be written and removed.
pub struct HeldSerie {
    location: SerieLocation,
    _folder: SerieFolder,
}

impl SerieFolder {
    /// [`locate`], now that the serie cannot move.
    pub fn locate(self, connection: &mut SqliteConnection, visibility: Visibility) -> ApiResult<HeldSerie> {
        let location = locate(connection, visibility, self.serie_id())?;
        // Noted before anything is written, so that not even a crash hides a change from the backup.
        let save_point: i64 = series::table
            .find(self.serie_id())
            .select(series::save_point_id)
            .first(connection)?;
        journal::serie_changed(connection, save_point, self.serie_id())?;
        Ok(HeldSerie {
            location,
            _folder: self,
        })
    }
}

impl Deref for HeldSerie {
    type Target = SerieLocation;

    fn deref(&self) -> &SerieLocation {
        &self.location
    }
}

impl HeldSerie {
    pub async fn create_folder(&self) -> io::Result<()> {
        tokio::fs::create_dir_all(self.folder()).await
    }

    /// Blocking, like the other writes. See [`files::write_atomically`].
    pub fn write_poster(&self, bytes: &[u8]) -> io::Result<()> {
        files::write_atomically(&self.poster(), bytes)
    }

    pub fn write_banner(&self, bytes: &[u8]) -> io::Result<()> {
        files::write_atomically(&self.banner(), bytes)
    }

    /// The next file of the chapter, whole on the disk but not in place: its commit is quick, unlike this.
    pub async fn stage_chapter(
        &self,
        file: ChapterFile,
        format: ArchiveFormat,
        bytes: Bytes,
    ) -> io::Result<files::Staged> {
        let path = self.chapter(file, format);
        tokio::task::spawn_blocking(move || files::Staged::write(&path, &bytes, false)).await?
    }

    /// The file of a special chapter to come, which its id will name: see [`files::Staged::commit_as`].
    pub async fn stage_new_special(&self, bytes: Bytes) -> io::Result<files::Staged> {
        let path = self.folder().join("special-new");
        tokio::task::spawn_blocking(move || files::Staged::write(&path, &bytes, false)).await?
    }

    /// Fine when there is none.
    pub async fn remove_chapter(&self, file: ChapterFile, format: ArchiveFormat) -> io::Result<()> {
        ignore_missing(tokio::fs::remove_file(self.chapter(file, format)).await)
    }

    /// With everything in it. Fine when there is none.
    pub async fn remove_folder(&self) -> io::Result<()> {
        ignore_missing(tokio::fs::remove_dir_all(self.folder()).await)
    }
}

fn ignore_missing(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}
