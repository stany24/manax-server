use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;
use manax_library::logging::LogName;

use super::basic;
use super::tokens::AccessToken;
use crate::error::{ApiError, ApiResult};
use crate::features::Features;
use crate::logging::sanitize;
use crate::schema::{age_ratings, users};
use crate::state::AppState;
use crate::visibility::{ReadContext, Visibility};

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

    /// What the caller gets of a serie.
    pub fn read_context(&self, features: &Features) -> ReadContext {
        ReadContext::new(self.visibility, features)
    }

    pub fn require(&self, permission: Permission) -> ApiResult<()> {
        if self.token.permissions.contains(&permission) {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }

    /// [`require`](Self::require), then 403 `FeatureDisabled` when every feature the permission is about is off.
    pub fn allow(&self, features: &Features, permission: Permission) -> ApiResult<()> {
        self.require(permission)?;
        if permission.allowed(|feature| features.is_enabled(feature)) {
            Ok(())
        } else {
            Err(ApiError::new(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled))
        }
    }

    /// [`require`](Self::require) for every permission of the action, then 403 `FeatureDisabled` when the features do
    /// not allow it.
    pub fn allow_action(&self, features: &Features, action: Action) -> ApiResult<()> {
        for permission in action.permissions() {
            self.require(*permission)?;
        }
        if action.allowed(|_| true, |feature| features.is_enabled(feature)) {
            Ok(())
        } else {
            Err(ApiError::new(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled))
        }
    }

    /// Refuses all but the owner, whatever their permissions. The role is read as stored.
    pub async fn require_owner(&self, state: &AppState) -> ApiResult<()> {
        let user_id = self.token.user_id;
        let role: Option<i32> = state
            .db
            .run(move |connection| {
                users::table
                    .find(user_id)
                    .select(users::role)
                    .first(connection)
                    .optional()
                    .map_err(ApiError::from)
            })
            .await?;
        if role == Some(UserRole::Owner as i32) {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
}

/// Whether a path is the OPDS catalog's.
pub fn is_catalog(path: &str) -> bool {
    path == "/opds" || path.starts_with("/opds/")
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let bearer = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let token = match bearer {
            Some(token) => state
                .tokens
                .validate(token.trim())
                .ok_or_else(|| ApiError::unauthorized(ErrorCode::InvalidToken))?,
            // The readers of the OPDS catalog only know Basic authentication; the API checks tokens.
            None if is_catalog(parts.uri.path()) => basic::sign_in(state, parts).await?,
            None => return Err(ApiError::unauthorized(ErrorCode::TokenRequired)),
        };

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
