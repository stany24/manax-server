//! What a caller may hand out to others, so that nobody gets around a limit through a user they made: the owner
//! anything, anyone else the permissions they hold and the age ratings up to their own.

use std::collections::HashSet;

use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;

use super::permissions;
use super::user::role_of;
use crate::error::{ApiError, ApiResult};
use crate::schema::{age_ratings, users};

/// What a caller may hand out, read as stored in the transaction using it: the owner anything, anyone else the
/// permissions they hold and the age ratings up to their own. Without it, a caller could give a user they made, whose
/// password they know, what they lack themselves, and sign in as them.
pub struct Grantor {
    owner: bool,
    permissions: HashSet<Permission>,
    /// The value of the caller's own age rating.
    limit: i64,
}

impl Grantor {
    pub fn of(connection: &mut SqliteConnection, caller: i64) -> ApiResult<Self> {
        let (role, limit): (i32, i64) = users::table
            .inner_join(age_ratings::table)
            .filter(users::id.eq(caller))
            .select((users::role, age_ratings::value))
            .first(connection)
            .optional()?
            .ok_or_else(ApiError::forbidden)?;
        Ok(Self {
            owner: role_of(role) == UserRole::Owner,
            permissions: permissions::of(connection, caller)?.into_iter().collect(),
            limit,
        })
    }

    pub fn holds(&self, permission: Permission) -> bool {
        self.owner || self.permissions.contains(&permission)
    }

    /// 404 for a rating that does not exist, 403 for one above the caller's own.
    pub fn may_give(&self, connection: &mut SqliteConnection, rating: i64) -> ApiResult<()> {
        let value: i64 = age_ratings::table
            .find(rating)
            .select(age_ratings::value)
            .first(connection)
            .optional()?
            .ok_or_else(|| ApiError::not_found(ErrorCode::AgeRatingDoesNotExist))?;
        if self.reaches(value) {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }

    /// Whether an age rating of this value is within the caller's reach: up to their own, any for the owner.
    pub fn reaches(&self, value: i64) -> bool {
        self.owner || value <= self.limit
    }

    /// The rating a user gets while ratings are off: the highest the caller may give.
    pub fn highest(&self, connection: &mut SqliteConnection) -> ApiResult<i64> {
        let mut query = age_ratings::table.into_boxed();
        if !self.owner {
            query = query.filter(age_ratings::value.le(self.limit));
        }
        query
            .order(age_ratings::value.desc())
            .select(age_ratings::id)
            .first(connection)
            .optional()?
            .ok_or_else(|| ApiError::not_found(ErrorCode::AgeRatingDoesNotExist))
    }
}
