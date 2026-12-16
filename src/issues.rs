//! The problems the server finds by itself. One row per chapter or
//! serie and problem, raised and cleared by the checks. A check of one serie runs after an
//! upload or an edit; a change of the settings checks every chapter or serie from what the database holds, without
//! opening any file.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, TimestamptzSqlite};
use manax_library::dto::issue::{IssueChapterAutomaticType, IssueSerieAutomaticType};
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::SettingsDataDto;
use manax_library::notification::Notification;

use crate::db::DbError;
use crate::files;
use crate::hub::Audience;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series};

/// Raises the issue of a chapter, or clears it. Nothing changes for one already as wanted: whether something did.
pub fn set_chapter_issue(
    connection: &mut SqliteConnection,
    chapter_id: i64,
    problem: IssueChapterAutomaticType,
    raised: bool,
) -> QueryResult<bool> {
    set_issue(
        connection,
        "automatic_chapter_issues",
        "chapter_id",
        chapter_id,
        problem as i32,
        raised,
    )
}

/// Raises the issue of a serie, or clears it. Nothing changes for one already as wanted: whether something did.
pub fn set_serie_issue(
    connection: &mut SqliteConnection,
    serie_id: i64,
    problem: IssueSerieAutomaticType,
    raised: bool,
) -> QueryResult<bool> {
    set_issue(
        connection,
        "automatic_serie_issues",
        "serie_id",
        serie_id,
        problem as i32,
        raised,
    )
}

fn set_issue(
    connection: &mut SqliteConnection,
    table: &str,
    key: &str,
    id: i64,
    problem: i32,
    raised: bool,
) -> QueryResult<bool> {
    let rows = if raised {
        diesel::sql_query(format!(
            "INSERT OR IGNORE INTO {table} ({key}, problem, created_at) VALUES (?, ?, ?)"
        ))
        .bind::<BigInt, _>(id)
        .bind::<Integer, _>(problem)
        .bind::<TimestamptzSqlite, _>(Utc::now())
        .execute(connection)?
    } else {
        diesel::sql_query(format!("DELETE FROM {table} WHERE {key} = ? AND problem = ?"))
            .bind::<BigInt, _>(id)
            .bind::<Integer, _>(problem)
            .execute(connection)?
    };
    Ok(rows > 0)
}

/// Makes the issues of one problem those of the rows `condition` selects, in one transaction so that nothing comes or
/// goes in between. `condition` is a SQL test on `table` with one `?` for `limit`.
fn set_all(
    connection: &mut SqliteConnection,
    issues: &str,
    key: &str,
    table: &str,
    condition: &str,
    problem: i32,
    limit: i64,
) -> QueryResult<()> {
    let now: DateTime<Utc> = Utc::now();
    connection.immediate_transaction(|connection| {
        diesel::sql_query(format!(
            "DELETE FROM {issues} WHERE problem = ? AND {key} NOT IN (SELECT id FROM {table} WHERE {condition})"
        ))
        .bind::<Integer, _>(problem)
        .bind::<BigInt, _>(limit)
        .execute(connection)?;
        diesel::sql_query(format!(
            "INSERT OR IGNORE INTO {issues} ({key}, problem, created_at) \
             SELECT id, ?, ? FROM {table} WHERE {condition}"
        ))
        .bind::<Integer, _>(problem)
        .bind::<TimestamptzSqlite, _>(now)
        .bind::<BigInt, _>(limit)
        .execute(connection)?;
        Ok(())
    })
}

/// Chapters with a page narrower than `min`.
pub fn check_chapter_widths(connection: &mut SqliteConnection, min: u32) -> QueryResult<()> {
    set_all(
        connection,
        "automatic_chapter_issues",
        "chapter_id",
        "chapters",
        "min_page_width < ?",
        IssueChapterAutomaticType::ImageTooSmall as i32,
        i64::from(min),
    )
}

/// Stores the width of the poster of a serie, read from the header of its file, and raises or clears its issues.
/// Blocking.
fn check_poster(connection: &mut SqliteConnection, serie_id: i64, path: &Path, min: u32) -> QueryResult<()> {
    let (missing, width) = match std::fs::read(path) {
        Ok(bytes) => (false, imagesize::blob_size(&bytes).ok().map(|size| size.width as i64)),
        Err(error) => (error.kind() == ErrorKind::NotFound, None),
    };
    connection.immediate_transaction(|connection| {
        let updated = diesel::update(series::table.find(serie_id))
            .set(series::poster_width.eq(width))
            .execute(connection)?;
        if updated == 0 {
            return Ok(());
        }
        set_serie_issue(connection, serie_id, IssueSerieAutomaticType::PosterMissing, missing)?;
        set_serie_issue(
            connection,
            serie_id,
            IssueSerieAutomaticType::PosterCouldNotOpen,
            !missing && width.is_none(),
        )?;
        let too_small = width.is_some_and(|width| width < i64::from(min));
        set_serie_issue(connection, serie_id, IssueSerieAutomaticType::PosterTooSmall, too_small)?;
        Ok(())
    })
}

/// Checks the poster just written for a serie. A failure is only logged: the poster is stored.
pub async fn poster_changed(state: &AppState, serie_id: i64, path: PathBuf) {
    let min = state.settings.current().min_poster_width;
    let checked = state
        .db
        .run(move |connection| check_poster(connection, serie_id, &path, min).map_err(DbError::from))
        .await;
    if let Err(error) = checked {
        tracing::error!(serie = serie_id, %error, "the poster issues could not be saved");
    }
}

/// Series whose description has more than `max` characters, and fewer than `min`.
pub fn check_descriptions(connection: &mut SqliteConnection, min: u32, max: u32) -> QueryResult<()> {
    set_all(
        connection,
        "automatic_serie_issues",
        "serie_id",
        "series",
        "length(description) > ?",
        IssueSerieAutomaticType::DescriptionTooLong as i32,
        i64::from(max),
    )?;
    set_all(
        connection,
        "automatic_serie_issues",
        "serie_id",
        "series",
        "length(description) < ?",
        IssueSerieAutomaticType::DescriptionTooShort as i32,
        i64::from(min),
    )
}

/// Checks again what a change of the settings affects, and tells the readers of issues which problems changed.
pub async fn settings_changed(state: &AppState, old: SettingsDataDto, new: SettingsDataDto) {
    let chapters = new.min_chapter_width != old.min_chapter_width;
    let posters = new.min_poster_width != old.min_poster_width
        || new.max_poster_width != old.max_poster_width
        || new.poster_format != old.poster_format;
    let descriptions = new.min_description_length != old.min_description_length
        || new.max_description_length != old.max_description_length;
    if !chapters && !posters && !descriptions {
        return;
    }
    let checked = state
        .db
        .run(move |connection| -> Result<(), DbError> {
            if chapters {
                check_chapter_widths(connection, new.min_chapter_width)?;
            }
            if posters {
                // Every serie, the ones without a poster too: their issue is the missing poster.
                let all: Vec<(i64, String)> = visible_series(Visibility::Everything)
                    .inner_join(save_points::table)
                    .select((series::id, save_points::path))
                    .load(connection)?;
                for (id, save_point) in all {
                    check_poster(connection, id, &files::poster(&save_point, id), new.min_poster_width)?;
                }
            }
            if descriptions {
                check_descriptions(connection, new.min_description_length, new.max_description_length)?;
            }
            Ok(())
        })
        .await;
    if let Err(error) = checked {
        tracing::error!(%error, "the issues could not be checked again after the settings changed");
        return;
    }
    let tell = |notification| {
        state
            .hub
            .notify(Audience::Permission(Permission::ReadAllIssues), notification)
    };
    if chapters {
        tell(Notification::AutomaticChapterIssuesChanged(
            IssueChapterAutomaticType::ImageTooSmall,
        ));
    }
    if posters {
        tell(Notification::AutomaticSerieIssuesChanged(
            IssueSerieAutomaticType::PosterTooSmall,
        ));
    }
    if descriptions {
        tell(Notification::AutomaticSerieIssuesChanged(
            IssueSerieAutomaticType::DescriptionTooLong,
        ));
        tell(Notification::AutomaticSerieIssuesChanged(
            IssueSerieAutomaticType::DescriptionTooShort,
        ));
    }
}

/// Checks what a serie holds: its missing chapters and its description, and tells the readers of issues which problems
/// changed. A failure is only logged.
pub async fn serie_changed(state: &AppState, serie_id: i64) {
    let settings = state.settings.current();
    let checked = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> Result<Vec<IssueSerieAutomaticType>, DbError> {
                let Some(description) = series::table
                    .find(serie_id)
                    .select(series::description)
                    .first::<String>(connection)
                    .optional()?
                else {
                    return Ok(Vec::new());
                };
                let numbers: Vec<i64> = chapters::table
                    .filter(chapters::serie_id.eq(serie_id))
                    .select(chapters::number)
                    .load(connection)?;
                // Chapters are numbered from one, so a serie missing none has as many chapters as its highest number.
                // One without chapters misses none.
                let missing = numbers
                    .iter()
                    .max()
                    .is_some_and(|highest| *highest != numbers.len() as i64);
                let length = description.chars().count() as u64;
                let (min, max) = (
                    u64::from(settings.min_description_length),
                    u64::from(settings.max_description_length),
                );
                let mut changed = Vec::new();
                for (problem, raised) in [
                    (IssueSerieAutomaticType::MissingChapter, missing),
                    (IssueSerieAutomaticType::DescriptionTooLong, length > max),
                    (IssueSerieAutomaticType::DescriptionTooShort, length < min),
                ] {
                    if set_serie_issue(connection, serie_id, problem, raised)? {
                        changed.push(problem);
                    }
                }
                Ok(changed)
            })
        })
        .await;
    match checked {
        Ok(changed) => {
            for problem in changed {
                state.hub.notify(
                    Audience::Permission(Permission::ReadAllIssues),
                    Notification::AutomaticSerieIssuesChanged(problem),
                );
            }
        }
        Err(error) => tracing::error!(serie = serie_id, %error, "the serie could not be checked for issues"),
    }
}
