//! The problems the server finds by itself (the C# `IssueService` and `FixService` checks). One row per chapter or
//! serie and problem, raised and cleared by the checks. A check of one serie runs as a background task after an
//! upload or an edit; a change of the settings checks every chapter or serie from what the database holds, without
//! opening any file.

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, TimestamptzSqlite};
use manax_library::dto::issue::{IssueChapterAutomaticType, IssueSerieAutomaticType};
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::SettingsDataDto;
use manax_library::notification::Notification;
use tokio::runtime::Handle;

use crate::db::DbError;
use crate::hub::Audience;
use crate::schema::{chapters, series};
use crate::state::AppState;
use crate::tasks::{BackgroundTask, TaskKey, TaskPriority};

/// Raises the issue of a chapter, or clears it. Nothing changes for one already as wanted.
pub fn set_chapter_issue(
    connection: &mut SqliteConnection,
    chapter_id: i64,
    problem: IssueChapterAutomaticType,
    raised: bool,
) -> QueryResult<()> {
    set_issue(
        connection,
        "automatic_chapter_issues",
        "chapter_id",
        chapter_id,
        problem as i32,
        raised,
    )
}

/// Raises the issue of a serie, or clears it. Nothing changes for one already as wanted.
pub fn set_serie_issue(
    connection: &mut SqliteConnection,
    serie_id: i64,
    problem: IssueSerieAutomaticType,
    raised: bool,
) -> QueryResult<()> {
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
) -> QueryResult<()> {
    if raised {
        diesel::sql_query(format!(
            "INSERT OR IGNORE INTO {table} ({key}, problem, created_at) VALUES (?, ?, ?)"
        ))
        .bind::<BigInt, _>(id)
        .bind::<Integer, _>(problem)
        .bind::<TimestamptzSqlite, _>(Utc::now())
        .execute(connection)?;
    } else {
        diesel::sql_query(format!("DELETE FROM {table} WHERE {key} = ? AND problem = ?"))
            .bind::<BigInt, _>(id)
            .bind::<Integer, _>(problem)
            .execute(connection)?;
    }
    Ok(())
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

/// Series whose poster, as stored, is narrower than `min`. A serie without a width is left out.
pub fn check_poster_widths(connection: &mut SqliteConnection, min: u32) -> QueryResult<()> {
    set_all(
        connection,
        "automatic_serie_issues",
        "serie_id",
        "series",
        "poster_width < ?",
        IssueSerieAutomaticType::PosterTooSmall as i32,
        i64::from(min),
    )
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
    let posters = new.min_poster_width != old.min_poster_width;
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
                check_poster_widths(connection, new.min_poster_width)?;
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

/// Queues the check of what a serie holds: its missing chapters and its description.
pub fn serie_changed(state: &AppState, serie_id: i64) {
    state.tasks.add(Box::new(CheckSerie {
        state: state.clone(),
        serie_id,
    }));
}

struct CheckSerie {
    state: AppState,
    serie_id: i64,
}

impl BackgroundTask for CheckSerie {
    fn name(&self) -> &'static str {
        "Serie fix"
    }

    fn priority(&self) -> TaskPriority {
        TaskPriority::SerieFix
    }

    fn key(&self) -> TaskKey {
        TaskKey::SerieFix {
            serie_id: self.serie_id,
        }
    }

    fn run(self: Box<Self>) {
        let (serie_id, settings) = (self.serie_id, self.state.settings.current());
        let checked = Handle::current().block_on(self.state.db.run(move |connection| {
            connection.immediate_transaction(|connection| -> Result<(), DbError> {
                let Some(description) = series::table
                    .find(serie_id)
                    .select(series::description)
                    .first::<String>(connection)
                    .optional()?
                else {
                    return Ok(());
                };
                let numbers: Vec<i64> = chapters::table
                    .filter(chapters::serie_id.eq(serie_id))
                    .select(chapters::number)
                    .load(connection)?;
                // Chapters are numbered from one, so a serie missing none has as many chapters as its highest number.
                let missing = numbers
                    .iter()
                    .max()
                    .is_none_or(|highest| *highest != numbers.len() as i64);
                set_serie_issue(connection, serie_id, IssueSerieAutomaticType::MissingChapter, missing)?;
                let length = description.chars().count() as u64;
                let (min, max) = (
                    u64::from(settings.min_description_length),
                    u64::from(settings.max_description_length),
                );
                set_serie_issue(
                    connection,
                    serie_id,
                    IssueSerieAutomaticType::DescriptionTooLong,
                    length > max,
                )?;
                set_serie_issue(
                    connection,
                    serie_id,
                    IssueSerieAutomaticType::DescriptionTooShort,
                    length < min,
                )?;
                Ok(())
            })
        }));
        if let Err(error) = checked {
            tracing::error!(serie = serie_id, %error, "the serie could not be checked for issues");
        }
    }
}
