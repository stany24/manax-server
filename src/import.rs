//! Copies the database of the C# server into an empty one, keeping the ids, so the serie folders of its save points
//! are served as they are. Users keep their passwords (same hashing) but have to sign in again. Plain SQL: the old
//! database is not described by the schema.

use std::path::{Path, PathBuf};

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::sql_types::Text;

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
}

// EF Core stores dates as `yyyy-MM-dd HH:mm:ss.FFFFFFF`, in UTC.
const STATEMENTS: &[&str] = &[
    "DELETE FROM age_ratings",
    r#"INSERT INTO age_ratings (id, name, value) SELECT "Id", "Name", "Value" FROM old."AgeRatings""#,
    r#"INSERT INTO save_points (id, path, creation)
       SELECT "Id", "Path", strftime('%Y-%m-%dT%H:%M:%fZ', "Creation") FROM old."SavePoints""#,
    r#"INSERT INTO libraries (id, name, creation, age_rating_id)
       SELECT "Id", "Name", strftime('%Y-%m-%dT%H:%M:%fZ', "Creation"), "AgeRatingId" FROM old."Libraries""#,
    r#"INSERT INTO users (id, username, password_hash, role, creation, last_login, age_rating_id)
       SELECT "Id", "Username", "PasswordHash", "Role", strftime('%Y-%m-%dT%H:%M:%fZ', "Creation"),
              strftime('%Y-%m-%dT%H:%M:%fZ', "LastLogin"), "AgeRatingId" FROM old."Users""#,
    r#"INSERT INTO user_permissions (user_id, permission)
       SELECT DISTINCT "UserId", "Permission" FROM old."UserPermissions""#,
    r#"INSERT INTO series (id, save_point_id, library_id, age_rating_id, is_age_rating_manual, title, description,
                           status, creation, last_modification)
       SELECT "Id", "SavePointId", "LibraryId", "AgeRatingId", "IsAgeRatingManual", "Title", "Description",
              "Status", strftime('%Y-%m-%dT%H:%M:%fZ', "Creation"),
              strftime('%Y-%m-%dT%H:%M:%fZ', "LastModification") FROM old."Series""#,
    r#"INSERT INTO chapters (id, serie_id, uploader_id, number, title, number_of_pages, min_page_width, creation,
                             last_modification)
       SELECT "Id", "SerieId", "UploaderId", "Number", "Title", "NumberOfPages", "MinPageWidth",
              strftime('%Y-%m-%dT%H:%M:%fZ', "Creation"), strftime('%Y-%m-%dT%H:%M:%fZ', "LastModification")
       FROM old."Chapters""#,
];

pub async fn import(db: &Database, old: &Path) -> Result<Imported, ImportError> {
    if !old.is_file() {
        return Err(ImportError::NotAFile(old.to_owned()));
    }
    let old = old.to_string_lossy().into_owned();
    db.run(move |connection| {
        let existing: i64 = users::table.count().get_result::<i64>(connection)?
            + series::table.count().get_result::<i64>(connection)?;
        if existing != 0 {
            return Err(ImportError::NotEmpty);
        }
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
