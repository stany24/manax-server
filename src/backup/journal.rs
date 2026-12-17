//! What is left to compare with the backup server, kept in the database (`backup_changes`): a file or a folder that
//! changed. The copy clears an entry once the backup server holds what is there.

use diesel::prelude::*;

use crate::db::DbError;
use crate::error::ApiResult;
use crate::schema::backup_changes;
use crate::state::AppState;

/// The `save_point_id` of what is in the data folder.
pub const DATA: i64 = 0;
pub const SETTINGS: &str = "settings.json";
pub const FEATURES: &str = "features.json";
pub const LIMITS: &str = "limits.json";
pub const PERSONS: &str = "persons";

pub fn person_poster(person_id: i64) -> String {
    format!("{PERSONS}/{person_id}")
}

pub fn add(connection: &mut SqliteConnection, save_point_id: i64, path: &str) -> QueryResult<()> {
    diesel::insert_into(backup_changes::table)
        .values((
            backup_changes::save_point_id.eq(save_point_id),
            backup_changes::path.eq(path),
        ))
        .execute(connection)?;
    Ok(())
}

pub fn serie_changed(connection: &mut SqliteConnection, save_point_id: i64, serie_id: i64) -> QueryResult<()> {
    add(connection, save_point_id, &serie_id.to_string())
}

/// Notes a change in the data folder.
pub async fn note(state: &AppState, path: String) -> ApiResult<()> {
    state
        .db
        .run(move |connection| -> ApiResult<()> { Ok(add(connection, DATA, &path)?) })
        .await
}

/// `(id, save point, path)`, oldest first.
pub fn pending(connection: &mut SqliteConnection) -> Result<Vec<(i64, i64, String)>, DbError> {
    Ok(backup_changes::table
        .order(backup_changes::id)
        .select((backup_changes::id, backup_changes::save_point_id, backup_changes::path))
        .load(connection)?)
}

pub fn count(connection: &mut SqliteConnection) -> QueryResult<u64> {
    let count: i64 = backup_changes::table.count().get_result(connection)?;
    Ok(count as u64)
}

pub fn done(connection: &mut SqliteConnection, id: i64) -> Result<(), DbError> {
    diesel::delete(backup_changes::table.find(id)).execute(connection)?;
    Ok(())
}
