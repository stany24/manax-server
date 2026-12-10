use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;

use super::tokens::AccessToken;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{age_ratings, users};
use crate::state::AppState;
use crate::visibility::Visibility;

/// The signed-in caller of a request. Extracting it refuses requests without a valid access token.
#[derive(Debug, Clone)]
pub struct Caller {
    pub token: AccessToken,
    pub visibility: Visibility,
}

impl Caller {
    pub fn user_id(&self) -> i64 {
        self.token.user_id
    }

    /// The caller in an audit line: `name (id)`, `user12` in the anonymized file.
    pub fn log_name(&self) -> LogName {
        let id = self.token.user_id;
        LogName::user(id, format!("{} ({id})", sanitize(&self.token.username)))
    }

    pub fn require(&self, permission: Permission) -> ApiResult<()> {
        if self.token.permissions.contains(&permission) {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or_else(|| ApiError::unauthorized(ErrorCode::TokenRequired))?;
        let token = state
            .tokens
            .validate(header.trim())
            .ok_or_else(|| ApiError::unauthorized(ErrorCode::InvalidToken))?;

        let visibility = if state.features.is_enabled(FeatureType::AgeRating) {
            let user_id = token.user_id;
            let limit: Option<i64> = state
                .db
                .run(move |connection| {
                    users::table
                        .inner_join(age_ratings::table)
                        .filter(users::id.eq(user_id))
                        .select(age_ratings::value)
                        .first(connection)
                        .optional()
                        .map_err(ApiError::from)
                })
                .await?;
            // A user that no longer exists sees unrated content only.
            Visibility::UpTo(limit.unwrap_or(i64::MIN))
        } else {
            Visibility::Everything
        };
        Ok(Self { token, visibility })
    }
}
