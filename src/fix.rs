//! The background tasks that bring the stored posters and banners to the settings (the C# `FixPosterBackGroundTask`,
//! `FixBannerBackGroundTask` and `FixPersonPosterBackGroundTask`). Banners and the posters of persons are only
//! converted, when the format changed, or encoded again, when the quality was lowered; posters of series are also
//! shrunk to the maximum width. The settings are read when a task runs.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use diesel::prelude::*;
use manax_library::dto::issue::IssueSerieAutomaticType;
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use tokio::runtime::Handle;

use crate::db::DbError;
use crate::issues::set_serie_issue;
use crate::routes::persons::poster_path;
use crate::schema::{persons, save_points, series};
use crate::state::AppState;
use crate::tasks::{BackgroundTask, TaskKey, TaskPriority};
use crate::visibility::{Visibility, visible_series};
use crate::{files, images};

struct FixPoster {
    state: AppState,
    serie_id: i64,
    quality_lowered: bool,
}

struct FixBanner {
    state: AppState,
    serie_id: i64,
    quality_lowered: bool,
}

struct FixPersonPoster {
    state: AppState,
    person_id: i64,
    quality_lowered: bool,
}

// One encoding again has its own key: it is not dropped for one queued before that only converts.
impl BackgroundTask for FixPoster {
    fn name(&self) -> &'static str {
        "Poster fix"
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::PosterFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::PosterFix {
            serie_id: self.serie_id,
            quality_lowered: self.quality_lowered,
        }
    }

    fn run(self: Box<Self>) {
        let settings = self.state.settings.current();
        let Some(path) = serie_file(&self.state, self.serie_id, files::poster) else {
            return;
        };
        if !path.is_file() {
            self.record(PosterState::Missing);
            return;
        }
        let Some((bytes, version)) = read(&path) else {
            return;
        };
        let checked = images::decode(&bytes).and_then(|image| {
            let too_wide = image.width() > settings.max_poster_width;
            let image = images::shrink(image, settings.max_poster_width)?;
            let width = image.width();
            if !too_wide && !self.quality_lowered && images::format_of(&bytes) == Some(settings.poster_format) {
                return Ok((width, None));
            }
            images::encode(&image, settings.poster_format, settings.poster_quality).map(|bytes| (width, Some(bytes)))
        });
        match checked {
            Ok((width, rewritten)) => {
                // Saved before the file is rewritten, so that a check of every poster meanwhile cannot undo it with
                // the old width.
                self.record(PosterState::Opened(width));
                if let Some(rewritten) = rewritten {
                    replace_in_serie(&self.state, self.serie_id, files::poster, version, &rewritten);
                }
            }
            Err(error) => {
                tracing::warn!(serie = self.serie_id, %error, "the poster could not be opened");
                self.record(PosterState::Unreadable);
            }
        }
    }
}

/// What a check found of a serie's poster.
enum PosterState {
    Missing,
    Unreadable,
    /// Its width, once shrunk to the maximum.
    Opened(u32),
}

impl FixPoster {
    /// Stores the width of the poster and raises or clears its issues.
    fn record(&self, found: PosterState) {
        let serie_id = self.serie_id;
        let min = i64::from(self.state.settings.current().min_poster_width);
        let width = match found {
            PosterState::Opened(width) => Some(i64::from(width)),
            PosterState::Missing | PosterState::Unreadable => None,
        };
        let saved = Handle::current().block_on(self.state.db.run(move |connection| {
            connection.immediate_transaction(|connection| -> Result<(), DbError> {
                let updated = diesel::update(series::table.find(serie_id))
                    .set(series::poster_width.eq(width))
                    .execute(connection)?;
                if updated == 0 {
                    return Ok(());
                }
                let missing = matches!(found, PosterState::Missing);
                let unreadable = matches!(found, PosterState::Unreadable);
                set_serie_issue(connection, serie_id, IssueSerieAutomaticType::PosterMissing, missing)?;
                set_serie_issue(
                    connection,
                    serie_id,
                    IssueSerieAutomaticType::PosterCouldNotOpen,
                    unreadable,
                )?;
                let too_small = width.is_some_and(|width| width < min);
                set_serie_issue(connection, serie_id, IssueSerieAutomaticType::PosterTooSmall, too_small)?;
                Ok(())
            })
        }));
        if let Err(error) = saved {
            tracing::error!(serie = serie_id, %error, "the poster issues could not be saved");
        }
    }
}

impl BackgroundTask for FixBanner {
    fn name(&self) -> &'static str {
        "Banner fix"
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::BannerFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::BannerFix {
            serie_id: self.serie_id,
            quality_lowered: self.quality_lowered,
        }
    }

    fn run(self: Box<Self>) {
        let settings = self.state.settings.current();
        let Some(path) = serie_file(&self.state, self.serie_id, files::banner) else {
            return;
        };
        let Some((bytes, version)) = read(&path) else {
            return;
        };
        let format = settings.banner_format;
        if let Some(rewritten) = converted(&path, &bytes, format, settings.banner_quality, self.quality_lowered) {
            replace_in_serie(&self.state, self.serie_id, files::banner, version, &rewritten);
        }
    }
}

impl BackgroundTask for FixPersonPoster {
    fn name(&self) -> &'static str {
        "Person poster fix"
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::PersonPosterFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::PersonPosterFix {
            person_id: self.person_id,
            quality_lowered: self.quality_lowered,
        }
    }

    fn run(self: Box<Self>) {
        let settings = self.state.settings.current();
        let path = poster_path(&self.state.config.data_dir, self.person_id);
        let Some((bytes, version)) = read(&path) else {
            return;
        };
        let format = settings.poster_format;
        if let Some(rewritten) = converted(&path, &bytes, format, settings.poster_quality, self.quality_lowered) {
            // Converted before the poster is held; one sent or deleted meanwhile is left as it is.
            let _held = Handle::current().block_on(self.state.person_posters.acquire(self.person_id));
            replace(&path, version, &rewritten);
        }
    }
}

/// None when the image is in that format already and its quality was not lowered, or cannot be converted.
fn converted(path: &Path, bytes: &[u8], format: ImageFormat, quality: u32, quality_lowered: bool) -> Option<Vec<u8>> {
    if !quality_lowered && images::format_of(bytes) == Some(format) {
        return None;
    }
    images::convert(bytes, format, quality)
        .inspect_err(|error| {
            tracing::warn!(path = %path.display(), %error, "could not be converted to the format of the settings");
        })
        .ok()
}

/// The file of a serie on the save point it is on now; None when the serie is gone.
fn serie_file(state: &AppState, serie_id: i64, file: fn(&str, i64) -> PathBuf) -> Option<PathBuf> {
    let found = Handle::current().block_on(state.db.run(move |connection| {
        visible_series(Visibility::Everything)
            .filter(series::id.eq(serie_id))
            .inner_join(save_points::table)
            .select(save_points::path)
            .first::<String>(connection)
            .optional()
            .map_err(DbError::from)
    }));
    match found {
        Ok(save_point) => save_point.map(|save_point| file(&save_point, serie_id)),
        Err(error) => {
            tracing::error!(serie = serie_id, %error, "cannot find the folder of the serie");
            None
        }
    }
}

/// What tells whether a file is still the one that was read.
type Version = (SystemTime, u64);

fn version_of(path: &Path) -> io::Result<Version> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.modified()?, metadata.len()))
}

/// None when there is no such file, or it cannot be read (logged).
fn read(path: &Path) -> Option<(Vec<u8>, Version)> {
    // The version first: a file replaced between the two is then seen as changed, not overwritten.
    match version_of(path).and_then(|version| Ok((std::fs::read(path)?, version))) {
        Ok(read) => Some(read),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "unreadable image");
            None
        }
    }
}

/// Converted before the folder is held, which writing alone needs. The serie may have moved since, its file with it,
/// unchanged; one uploaded meanwhile is not overwritten.
fn replace_in_serie(state: &AppState, serie_id: i64, file: fn(&str, i64) -> PathBuf, version: Version, bytes: &[u8]) {
    let _held = Handle::current().block_on(state.serie_folders.acquire(serie_id));
    if let Some(path) = serie_file(state, serie_id, file) {
        replace(&path, version, bytes);
    }
}

/// Nothing is written when the file is no longer the one that was converted. The caller holds the file.
fn replace(path: &Path, version: Version, bytes: &[u8]) {
    if version_of(path).ok() != Some(version) {
        return;
    }
    if let Err(error) = files::write_atomically(path, bytes) {
        tracing::error!(path = %path.display(), %error, "cannot write the converted image");
    }
}

/// Queues the shrinking of a poster just uploaded to the maximum width.
pub fn poster_uploaded(state: &AppState, serie_id: i64) {
    state.tasks.add(Box::new(FixPoster {
        state: state.clone(),
        serie_id,
        quality_lowered: false,
    }));
}

/// Queues what the change of the settings asks for the stored images, for those that exist.
pub async fn settings_changed(state: &AppState, old: SettingsDataDto, new: SettingsDataDto) {
    // Raising the quality cannot bring back what encoding lost, so images are only encoded again when it is lowered.
    // PNG is lossless: lowering its quality would not make the files smaller.
    let lowered = |new_quality, old_quality, format| new_quality < old_quality && format != ImageFormat::Png;
    let banner_lowered = lowered(new.banner_quality, old.banner_quality, new.banner_format);
    let poster_lowered = lowered(new.poster_quality, old.poster_quality, new.poster_format);
    let poster_format_changed = new.poster_format != old.poster_format;

    let banners = new.banner_format != old.banner_format || banner_lowered;
    let person_posters = poster_format_changed || poster_lowered;
    let posters = person_posters || new.max_poster_width != old.max_poster_width;
    if !banners && !posters {
        return;
    }

    let data_dir = state.config.data_dir.clone();
    let found = state
        .db
        .run(move |connection| -> Result<_, DbError> {
            let all_series: Vec<(i64, String)> = visible_series(Visibility::Everything)
                .inner_join(save_points::table)
                .select((series::id, save_points::path))
                .load(connection)?;
            let all_persons: Vec<i64> = persons::table.select(persons::id).load(connection)?;
            let having = |wanted: bool, file: fn(&str, i64) -> PathBuf| -> Vec<i64> {
                let series = all_series
                    .iter()
                    .filter(|(id, save_point)| wanted && file(save_point, *id).is_file());
                series.map(|(id, _)| *id).collect()
            };
            let with_poster: Vec<i64> = all_persons
                .into_iter()
                .filter(|id| person_posters && poster_path(&data_dir, *id).is_file())
                .collect();
            Ok((
                having(banners, files::banner),
                // Every serie, the ones without a poster too: their issue is the missing poster.
                if posters {
                    all_series.iter().map(|(id, _)| *id).collect()
                } else {
                    Vec::new()
                },
                with_poster,
            ))
        })
        .await;
    let (with_banner, with_poster, persons_with_poster) = match found {
        Ok(found) => found,
        Err(error) => {
            tracing::error!(%error, "applying the new settings to the existing files failed");
            return;
        }
    };

    let mut tasks: Vec<Box<dyn BackgroundTask>> = Vec::new();
    for serie_id in with_banner {
        tasks.push(Box::new(FixBanner {
            state: state.clone(),
            serie_id,
            quality_lowered: banner_lowered,
        }));
    }
    for serie_id in with_poster {
        tasks.push(Box::new(FixPoster {
            state: state.clone(),
            serie_id,
            quality_lowered: poster_lowered,
        }));
    }
    for person_id in persons_with_poster {
        tasks.push(Box::new(FixPersonPoster {
            state: state.clone(),
            person_id,
            quality_lowered: poster_lowered,
        }));
    }
    state.tasks.add_all(tasks);
}
