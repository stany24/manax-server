//! Copies the data of the C# server into an empty one: its database, keeping the ids so the serie folders of its save
//! points are served as they are, and the settings, features and person posters found next to it. Users keep their
//! passwords (same hashing) but have to sign in again: sessions and login attempts are left behind. Plain SQL: the old
//! database is not described by the schema.

use std::io;
use std::path::{Path, PathBuf};

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::sql_types::Text;
use serde_json::{Map, Value};

use crate::db::{Connection, Database};
use crate::schema::{chapters, series, users};

pub struct Imported {
    pub users: i64,
    pub series: i64,
    pub chapters: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0} is not a file")]
    NotAFile(PathBuf),
    #[error("the database already has users or series: import into an empty one")]
    NotEmpty,
    #[error("database: {0}")]
    Database(#[from] diesel::result::Error),
    #[error("database: {0}")]
    Pool(#[from] diesel::r2d2::PoolError),
    #[error("data files: {0}")]
    Io(#[from] io::Error),
}

// EF Core stores dates as `yyyy-MM-dd HH:mm:ss.FFFFFFF`, in UTC: rewritten as Diesel writes them, so that old and new
// rows sort together. Parents come before what refers to them.
const STATEMENTS: &[&str] = &[
    // Seeded on opening: replaced by the old ones.
    "DELETE FROM age_ratings",
    "DELETE FROM person_roles",
    "DELETE FROM ranks",
    "DELETE FROM reported_chapter_issue_types",
    "DELETE FROM reported_serie_issue_types",
    r#"INSERT INTO age_ratings (id, name, value)
       SELECT "Id", "Name", "Value" FROM old."AgeRatings""#,
    r#"INSERT INTO save_points (id, path, creation)
       SELECT "Id", "Path", strftime('%Y-%m-%d %H:%M:%f+00:00', "Creation") FROM old."SavePoints""#,
    r#"INSERT INTO libraries (id, name, creation, age_rating_id)
       SELECT "Id", "Name", strftime('%Y-%m-%d %H:%M:%f+00:00', "Creation"), "AgeRatingId" FROM old."Libraries""#,
    r#"INSERT INTO users (id, username, password_hash, role, creation, last_login, age_rating_id)
       SELECT "Id", "Username", "PasswordHash", "Role",
              strftime('%Y-%m-%d %H:%M:%f+00:00', "Creation"), strftime('%Y-%m-%d %H:%M:%f+00:00', "LastLogin"), "AgeRatingId" FROM old."Users""#,
    r#"INSERT INTO user_permissions (user_id, permission)
       SELECT DISTINCT "UserId", "Permission" FROM old."UserPermissions""#,
    r#"INSERT INTO series (id, save_point_id, library_id, age_rating_id, is_age_rating_manual, title, description,
                           status, creation, last_modification, poster_width)
       SELECT "Id", "SavePointId", "LibraryId", "AgeRatingId", "IsAgeRatingManual", "Title", "Description",
              "Status", strftime('%Y-%m-%d %H:%M:%f+00:00', "Creation"),
              strftime('%Y-%m-%d %H:%M:%f+00:00', "LastModification"), "PosterWidth" FROM old."Series""#,
    r#"INSERT INTO chapters (id, serie_id, uploader_id, number, title, number_of_pages, min_page_width, creation,
                             last_modification)
       SELECT "Id", "SerieId", "UploaderId", "Number", "Title", "NumberOfPages", "MinPageWidth",
              strftime('%Y-%m-%d %H:%M:%f+00:00', "Creation"), strftime('%Y-%m-%d %H:%M:%f+00:00', "LastModification") FROM old."Chapters""#,
    r#"INSERT INTO alternative_titles (id, serie_id, name, language)
       SELECT "Id", "SerieId", "Name", "Language" FROM old."AlternativeTitles""#,
    // One type per pair here; the C# server refuses conflicting ones but its key allows them.
    r#"INSERT INTO serie_relations (serie_id, related_serie_id, relation_type)
       SELECT "SerieId", "RelatedSerieId", MIN("RelationType") FROM old."SerieRelations"
       GROUP BY "SerieId", "RelatedSerieId""#,
    // Stored once per pair here, either way round.
    r#"INSERT INTO similar_series (serie_id, similar_serie_id)
       SELECT "SerieId", "SimilarSerieId" FROM old."SimilarSeries" AS pair
       WHERE "SerieId" < "SimilarSerieId" OR NOT EXISTS (
           SELECT 1 FROM old."SimilarSeries" AS reverse
           WHERE reverse."SerieId" = pair."SimilarSerieId" AND reverse."SimilarSerieId" = pair."SerieId")"#,
    r#"INSERT INTO serie_links (directory, serie_id)
       SELECT "Directory", "SerieId" FROM old."SerieLinks""#,
    r#"INSERT INTO tags (id, name, color_argb, age_rating_id)
       SELECT "Id", "Name", "ColorArgb", "AgeRatingId" FROM old."Tags""#,
    r#"INSERT INTO serie_tags (serie_id, tag_id)
       SELECT "SeriesId", "TagsId" FROM old."SerieTag""#,
    r#"INSERT INTO persons (id, first_name, last_name, pseudonym, description)
       SELECT "Id", "FirstName", "LastName", "Pseudonym", "Description" FROM old."Persons""#,
    r#"INSERT INTO person_roles (id, name)
       SELECT "Id", "Name" FROM old."PersonRoles""#,
    r#"INSERT INTO serie_persons (serie_id, person_id, person_role_id)
       SELECT "SerieId", "PersonId", "PersonRoleId" FROM old."SeriePersons""#,
    r#"INSERT INTO volumes (id, serie_id, start_index, end_index, title)
       SELECT "Id", "SerieId", "StartIndex", "EndIndex", "Title" FROM old."Volumes""#,
    r#"INSERT INTO reads (chapter_id, user_id, page, date)
       SELECT "ChapterId", "UserId", "Page", strftime('%Y-%m-%d %H:%M:%f+00:00', "Date") FROM old."Reads""#,
    r#"INSERT INTO ranks (id, value, name)
       SELECT "Id", "Value", "Name" FROM old."Ranks""#,
    r#"INSERT INTO user_ranks (user_id, serie_id, rank_id)
       SELECT "UserId", "SerieId", "RankId" FROM old."UserRanks""#,
    r#"INSERT INTO user_categories (id, user_id, name, "order")
       SELECT "Id", "UserId", "Name", "Order" FROM old."UserCategories""#,
    r#"INSERT INTO user_category_series (user_category_id, serie_id, added)
       SELECT "UserCategoryId", "SerieId", strftime('%Y-%m-%d %H:%M:%f+00:00', "Added") FROM old."UserCategorySeries""#,
    r#"INSERT INTO automatic_chapter_issues (chapter_id, problem, created_at)
       SELECT "ChapterId", "Problem", strftime('%Y-%m-%d %H:%M:%f+00:00', "CreatedAt") FROM old."AutomaticIssuesChapter""#,
    r#"INSERT INTO automatic_serie_issues (serie_id, problem, created_at)
       SELECT "SerieId", "Problem", strftime('%Y-%m-%d %H:%M:%f+00:00', "CreatedAt") FROM old."AutomaticIssuesSerie""#,
    r#"INSERT INTO reported_chapter_issue_types (id, name)
       SELECT "Id", "Name" FROM old."ReportedIssueChapterTypes""#,
    r#"INSERT INTO reported_chapter_issues (id, created_at, user_id, chapter_id, problem_id)
       SELECT "Id", strftime('%Y-%m-%d %H:%M:%f+00:00', "CreatedAt"), "UserId", "ChapterId", "ProblemId" FROM old."ReportedIssuesChapter""#,
    r#"INSERT INTO reported_serie_issue_types (id, name)
       SELECT "Id", "Name" FROM old."ReportedIssueSerieTypes""#,
    r#"INSERT INTO reported_serie_issues (id, created_at, user_id, serie_id, problem_id)
       SELECT "Id", strftime('%Y-%m-%d %H:%M:%f+00:00', "CreatedAt"), "UserId", "SerieId", "ProblemId" FROM old."ReportedIssuesSerie""#,
];

/// `old` is the C# database; its data directory is the one holding it.
pub async fn import(db: &Database, old: &Path, data_dir: &Path) -> Result<Imported, ImportError> {
    if !old.is_file() {
        return Err(ImportError::NotAFile(old.to_owned()));
    }
    let old_dir = match old.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
        _ => PathBuf::from("."),
    };
    let data_dir = data_dir.to_owned();
    let old = old.to_string_lossy().into_owned();
    db.run(move |connection| {
        let existing: i64 = users::table.count().get_result::<i64>(connection)?
            + series::table.count().get_result::<i64>(connection)?;
        if existing != 0 {
            return Err(ImportError::NotEmpty);
        }
        // Before the database: a failure here leaves it empty, so the import can be run again.
        copy_files(&old_dir, &data_dir)?;
        diesel::sql_query("ATTACH DATABASE ? AS old")
            .bind::<Text, _>(&old)
            .execute(connection)?;
        let imported = copy(connection);
        let detached = connection.batch_execute("DETACH DATABASE old");
        let imported = imported?;
        detached?;
        Ok(imported)
    })
    .await
}

/// All or nothing.
fn copy(connection: &mut Connection) -> Result<Imported, ImportError> {
    connection.immediate_transaction(|connection| {
        connection.batch_execute(&STATEMENTS.join(";\n"))?;
        Ok(Imported {
            users: users::table.count().get_result(connection)?,
            series: series::table.count().get_result(connection)?,
            chapters: chapters::table.count().get_result(connection)?,
        })
    })
}

/// Copies what the C# server keeps next to its database. A missing file is not an error.
fn copy_files(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    // Copying a file onto itself would empty it.
    if from.canonicalize()? == to.canonicalize()? {
        return Ok(());
    }
    copy_settings(&from.join("settings.json"), &to.join("settings.json"))?;
    copy_if_present(&from.join("features.json"), &to.join("features.json"))?;
    let posters = match std::fs::read_dir(from.join("persons")) {
        Ok(posters) => posters,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let target = to.join("persons");
    std::fs::create_dir_all(&target)?;
    for poster in posters {
        let poster = poster?;
        if poster.file_type()?.is_file() {
            std::fs::copy(poster.path(), target.join(poster.file_name()))?;
        }
    }
    Ok(())
}

fn copy_if_present(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::copy(from, to) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The C# file names its fields in PascalCase, ours in camelCase. A file that is not a JSON object is copied as it is,
/// for [`crate::settings::Settings::load`] to set aside.
fn copy_settings(from: &Path, to: &Path) -> io::Result<()> {
    let bytes = match std::fs::read(from) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let Ok(fields) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
        return std::fs::write(to, bytes);
    };
    let renamed: Map<String, Value> = fields
        .into_iter()
        .map(|(mut name, value)| {
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_lowercase();
            }
            (name, value)
        })
        .collect();
    std::fs::write(to, serde_json::to_vec_pretty(&renamed)?)
}
