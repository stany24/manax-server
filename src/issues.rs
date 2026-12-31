//! The problems the server finds by itself. One row per chapter or
//! serie and problem, raised and cleared by the checks. A check of one serie runs after an
//! upload or an edit; a change of the settings checks every chapter or serie from what the database holds, without
//! opening any file. A check that changes an issue tells the readers of issues, through [`check`] alone.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, TimestamptzSqlite};
use manax_library::dto::issue::{ChapterRangeDto, IssueChapterAutomaticType, IssueSerieAutomaticType};
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::SettingsDataDto;
use manax_library::notification::Notification;

use crate::db::DbError;
use crate::files;
use crate::hub::Audience;
use crate::schema::{chapters, save_points, series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series};

/// The problems whose issues a check raised or cleared, each once, in the order they were found.
#[derive(Debug, Default, PartialEq)]
struct Changes(Vec<Problem>);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Problem {
    Chapter(IssueChapterAutomaticType),
    Serie(IssueSerieAutomaticType),
}

impl Problem {
    /// The table of its issues, the key of what they are about, and its number there.
    fn stored(self) -> (&'static str, &'static str, i32) {
        match self {
            Self::Chapter(problem) => ("automatic_chapter_issues", "chapter_id", problem as i32),
            Self::Serie(problem) => ("automatic_serie_issues", "serie_id", problem as i32),
        }
    }

    fn notification(self) -> Notification {
        match self {
            Self::Chapter(problem) => Notification::AutomaticChapterIssuesChanged(problem),
            Self::Serie(problem) => Notification::AutomaticSerieIssuesChanged(problem),
        }
    }
}

impl Changes {
    /// Raises the issue of this chapter or serie, or clears it. Nothing changes for one already as wanted.
    fn set(&mut self, connection: &mut SqliteConnection, problem: Problem, id: i64, raised: bool) -> QueryResult<()> {
        let (table, key, number) = problem.stored();
        if set_issue(connection, table, key, id, number, raised)? {
            self.note(problem);
        }
        Ok(())
    }

    fn note(&mut self, problem: Problem) {
        if !self.0.contains(&problem) {
            self.0.push(problem);
        }
    }
}

/// Runs a check and tells the readers of issues which problems it changed. What it follows is already stored, so a
/// failure is only logged, with `of` naming what was checked.
async fn check(
    state: &AppState,
    of: String,
    check: impl FnOnce(&mut SqliteConnection, &mut Changes) -> Result<(), DbError> + Send + 'static,
) {
    let checked = state
        .db
        .run(move |connection| -> Result<Changes, DbError> {
            let mut changes = Changes::default();
            check(connection, &mut changes)?;
            Ok(changes)
        })
        .await;
    match checked {
        Ok(Changes(problems)) => {
            for problem in problems {
                state
                    .hub
                    .notify(Audience::Permission(Permission::ReadAllIssues), problem.notification());
            }
        }
        Err(error) => tracing::error!(%error, "{of} could not be checked for issues"),
    }
}

/// Whether a row was added or removed.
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
    changes: &mut Changes,
    problem: Problem,
    table: &str,
    condition: &str,
    limit: u32,
) -> QueryResult<()> {
    let (issues, key, number) = problem.stored();
    let limit = i64::from(limit);
    let now: DateTime<Utc> = Utc::now();
    let rows = connection.immediate_transaction(|connection| -> QueryResult<usize> {
        let cleared = diesel::sql_query(format!(
            "DELETE FROM {issues} WHERE problem = ? AND {key} NOT IN (SELECT id FROM {table} WHERE {condition})"
        ))
        .bind::<Integer, _>(number)
        .bind::<BigInt, _>(limit)
        .execute(connection)?;
        let raised = diesel::sql_query(format!(
            "INSERT OR IGNORE INTO {issues} ({key}, problem, created_at) \
             SELECT id, ?, ? FROM {table} WHERE {condition}"
        ))
        .bind::<Integer, _>(number)
        .bind::<TimestamptzSqlite, _>(now)
        .bind::<BigInt, _>(limit)
        .execute(connection)?;
        Ok(cleared + raised)
    })?;
    if rows > 0 {
        changes.note(problem);
    }
    Ok(())
}

/// Checks the pages of a chapter just written, the narrowest `min_page_width` wide.
pub async fn chapter_stored(state: &AppState, chapter_id: i64, min_page_width: u32) {
    let min = state.settings.current().min_chapter_width;
    check(state, format!("chapter {chapter_id}"), move |connection, changes| {
        let problem = Problem::Chapter(IssueChapterAutomaticType::ImageTooSmall);
        Ok(changes.set(connection, problem, chapter_id, min_page_width < min)?)
    })
    .await;
}

/// Stores the width of the poster of a serie, read from the header of its file, and raises or clears its issues.
/// Blocking.
fn check_poster(
    connection: &mut SqliteConnection,
    changes: &mut Changes,
    serie_id: i64,
    path: &Path,
    min: u32,
) -> QueryResult<()> {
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
        for (problem, raised) in [
            (IssueSerieAutomaticType::PosterMissing, missing),
            (IssueSerieAutomaticType::PosterCouldNotOpen, !missing && width.is_none()),
            (
                IssueSerieAutomaticType::PosterTooSmall,
                width.is_some_and(|width| width < i64::from(min)),
            ),
        ] {
            changes.set(connection, Problem::Serie(problem), serie_id, raised)?;
        }
        Ok(())
    })
}

/// Checks the poster just written for a serie.
pub async fn poster_changed(state: &AppState, serie_id: i64, path: PathBuf) {
    let min = state.settings.current().min_poster_width;
    check(
        state,
        format!("the poster of serie {serie_id}"),
        move |connection, changes| Ok(check_poster(connection, changes, serie_id, &path, min)?),
    )
    .await;
}

/// Checks again what a change of the settings affects.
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
    check(
        state,
        "what the settings changed".to_owned(),
        move |connection, changes| {
            if chapters {
                let problem = Problem::Chapter(IssueChapterAutomaticType::ImageTooSmall);
                let min = new.min_chapter_width;
                set_all(connection, changes, problem, "chapters", "min_page_width < ?", min)?;
            }
            if posters {
                // Every serie, the ones without a poster too: their issue is the missing poster.
                let all: Vec<(i64, String)> = visible_series(Visibility::Everything)
                    .inner_join(save_points::table)
                    .select((series::id, save_points::path))
                    .load(connection)?;
                for (id, save_point) in all {
                    let poster = files::poster(&save_point, id);
                    check_poster(connection, changes, id, &poster, new.min_poster_width)?;
                }
            }
            if descriptions {
                for (problem, condition, limit) in [
                    (
                        IssueSerieAutomaticType::DescriptionTooLong,
                        "length(description) > ?",
                        new.max_description_length,
                    ),
                    (
                        IssueSerieAutomaticType::DescriptionTooShort,
                        "length(description) < ?",
                        new.min_description_length,
                    ),
                ] {
                    set_all(connection, changes, Problem::Serie(problem), "series", condition, limit)?;
                }
            }
            Ok(())
        },
    )
    .await;
}

/// The chapters missing among those of these numbers. Chapters are numbered from one, so those up to the highest number
/// are missing when they are not there; one without chapters misses none. A chapter 0 is a prologue: it is not counted,
/// nor missed when absent.
pub fn missing_chapters(mut numbers: Vec<i64>) -> Vec<ChapterRangeDto> {
    numbers.sort_unstable();
    let mut missing = Vec::new();
    let mut expected = 1;
    for number in numbers.into_iter().filter(|number| *number >= 1) {
        if number > expected {
            missing.push(ChapterRangeDto {
                first: expected as u32,
                last: (number - 1) as u32,
            });
        }
        expected = number + 1;
    }
    missing
}

/// Checks what a serie holds: its missing chapters and its description. `number` is the one of the chapter just added
/// or removed, if any: the readers of issues are told when it changed which chapters are missing, the issue staying.
pub async fn serie_changed(state: &AppState, serie_id: i64, number: Option<i64>) {
    let settings = state.settings.current();
    check(state, format!("serie {serie_id}"), move |connection, changes| {
        connection.immediate_transaction(|connection| {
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
            let missing = missing_chapters(numbers.clone());
            if let Some(number) = number {
                let mut before = numbers;
                match before.iter().position(|held| *held == number) {
                    Some(added) => drop(before.swap_remove(added)),
                    None => before.push(number),
                }
                if missing_chapters(before) != missing {
                    changes.note(Problem::Serie(IssueSerieAutomaticType::MissingChapter));
                }
            }
            let length = description.chars().count() as u64;
            let (min, max) = (
                u64::from(settings.min_description_length),
                u64::from(settings.max_description_length),
            );
            for (problem, raised) in [
                (IssueSerieAutomaticType::MissingChapter, !missing.is_empty()),
                (IssueSerieAutomaticType::DescriptionTooLong, length > max),
                (IssueSerieAutomaticType::DescriptionTooShort, length < min),
            ] {
                changes.set(connection, Problem::Serie(problem), serie_id, raised)?;
            }
            Ok(())
        })
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::missing_chapters;

    fn missing(numbers: &[i64]) -> Vec<(u32, u32)> {
        let ranges = missing_chapters(numbers.to_vec());
        ranges.into_iter().map(|range| (range.first, range.last)).collect()
    }

    #[test]
    fn the_chapters_missing_are_those_between_the_first_and_the_highest() {
        assert_eq!(missing(&[]), []);
        assert_eq!(missing(&[0]), []);
        assert_eq!(missing(&[2, 1, 0, 3]), []);
        assert_eq!(missing(&[2]), [(1, 1)]);
        assert_eq!(missing(&[10, 1, 2, 3, 5, 6]), [(4, 4), (7, 9)]);
        // A chapter numbered by its date.
        assert_eq!(missing(&[1, 20_230_101]), [(2, 20_230_100)]);
    }
}
