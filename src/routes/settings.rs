use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::SettingsDataDto;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::issues;
use crate::settings::SettingsError;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/settings", get(read).put(write))
}

async fn read(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<SettingsDataDto>> {
    // Uploaders convert their images to the settings before sending them.
    caller
        .require(Permission::ReadServerSettings)
        .or_else(|_| caller.require(Permission::WritePersons))
        .or_else(|_| caller.require(Permission::UploadChapter))?;
    Ok(Json(state.settings.current()))
}

async fn write(State(state): State<AppState>, caller: Caller, Json(wanted): Json<SettingsDataDto>) -> ApiResult<()> {
    caller.require(Permission::WriteServerSettings)?;
    let settings = state.settings.clone();
    let previous = match tokio::task::spawn_blocking(move || settings.overwrite(wanted)).await? {
        Ok(previous) => previous,
        Err(SettingsError::Invalid(_)) => return Err(ApiError::bad_request(ErrorCode::InvalidSettings)),
        Err(SettingsError::Io(error)) => {
            tracing::error!(%error, "cannot write the settings");
            return Err(ApiError::internal());
        }
    };
    let json = serde_json::to_string(&wanted).unwrap_or_default();
    tracing::info!("{} changed the server settings to {json}", caller.log_name());
    issues::settings_changed(&state, previous, wanted).await;
    Ok(())
}
