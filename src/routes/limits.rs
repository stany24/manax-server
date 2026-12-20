//! The owner's limits of the server, and the rules of a password everyone is told.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::limits::{PasswordRulesDto, ServerLimitsDto};

use crate::auth::Caller;
use crate::data_folder::{self, DataFile};
use crate::error::{ApiError, ApiResult};
use crate::settings::SettingsError;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/limits", get(read).put(write))
        .route("/api/auth/password-rules", get(password_rules))
}

/// The owner alone.
#[utoipa::path(
    get,
    path = "/api/limits",
    operation_id = "limits_read",
    tag = "limits",
    description = "The owner alone.",
    responses((status = 200, body = ServerLimitsDto)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<ServerLimitsDto>> {
    caller.require_owner(&state).await?;
    Ok(Json(state.limits.current()))
}

/// The owner alone.
#[utoipa::path(
    put,
    path = "/api/limits",
    operation_id = "limits_write",
    tag = "limits",
    description = "The owner alone.",
    request_body = ServerLimitsDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn write(State(state): State<AppState>, caller: Caller, Json(wanted): Json<ServerLimitsDto>) -> ApiResult<()> {
    caller.require_owner(&state).await?;
    let work = state.clone();
    state
        .to_the_end(async move {
            let state = work;
            let _open = data_folder::open(&state, DataFile::Limits).await?;
            let limits = state.limits.clone();
            match tokio::task::spawn_blocking(move || limits.overwrite(wanted)).await? {
                Ok(_) => {}
                Err(SettingsError::Invalid(error)) => {
                    tracing::warn!(%error, "limits refused");
                    return Err(ApiError::bad_request(ErrorCode::InvalidSettings));
                }
                Err(SettingsError::Io(error)) => {
                    tracing::error!(%error, "cannot write the limits");
                    return Err(ApiError::internal());
                }
            }
            state.pages.set_per_minute(wanted.pages_per_minute);
            let json = serde_json::to_string(&wanted).unwrap_or_default();
            tracing::info!("{} changed the server limits to {json}", caller.log_name());
            Ok(())
        })
        .await
}

/// What a new password must satisfy.
#[utoipa::path(
    get,
    path = "/api/auth/password-rules",
    operation_id = "auth_password_rules",
    tag = "auth",
    description = "What a new password must satisfy.",
    responses((status = 200, body = PasswordRulesDto)),
)]
async fn password_rules(State(state): State<AppState>) -> Json<PasswordRulesDto> {
    Json(current_rules(&state))
}

/// The rule a new password must follow now.
pub fn current_rules(state: &AppState) -> PasswordRulesDto {
    PasswordRulesDto {
        min_length: state.limits.current().min_password_length,
    }
}
