//! A stored user, as signing in and the user routes read it.

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::user::{UserDto, UserRole};
use manax_library::logging::LogName;

use super::guess::Target;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::users;

#[derive(Queryable, Selectable)]
#[diesel(table_name = users, check_for_backend(diesel::sqlite::Sqlite))]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: i32,
    pub age_rating_id: i64,
    pub creation: DateTime<Utc>,
    pub last_login: Option<DateTime<Utc>>,
}

impl User {
    pub fn role(&self) -> UserRole {
        role_of(self.role)
    }

    pub fn target(&self) -> Target {
        Target {
            id: self.id,
            password_hash: self.password_hash.clone(),
        }
    }

    pub fn into_dto(self) -> UserDto {
        UserDto {
            id: self.id,
            username: self.username,
            role: role_of(self.role),
            age_rating_id: self.age_rating_id,
            creation: self.creation,
            last_login: self.last_login,
        }
    }

    /// Refuses a password replaced while it was being checked: what was given is no longer right, and the sessions it
    /// opened have ended. In the immediate transaction using the answer, so that it holds until then.
    pub fn still_current(&self, connection: &mut SqliteConnection) -> ApiResult<()> {
        let current: Option<String> = users::table
            .find(self.id)
            .select(users::password_hash)
            .first(connection)
            .optional()?;
        if current.as_ref() == Some(&self.password_hash) {
            return Ok(());
        }
        tracing::warn!(
            "Password of {} refused: replaced while it was being checked",
            LogName::user(self.id, sanitize(&self.username))
        );
        Err(ApiError::unauthorized(ErrorCode::BadCredentials))
    }
}

/// A stored role; an unknown number reads as the lowest.
pub fn role_of(code: i32) -> UserRole {
    match code {
        3 => UserRole::Owner,
        2 => UserRole::Admin,
        _ => UserRole::User,
    }
}
