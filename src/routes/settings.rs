use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::SettingsDataDto;

use crate::auth::Caller;
use crate::data_folder::{self, DataFile};
use crate::error::{ApiError, ApiResult};
use crate::issues;
use crate::settings::SettingsError;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/settings", get(read).put(write))
}

#[utoipa::path(
    get,
    path = "/api/settings",
    operation_id = "settings_read",
    tag = "settings",
    description = "What uploads must match, for uploaders too.",
    responses((status = 200, body = SettingsDataDto)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<SettingsDataDto>> {
    // Uploaders convert their images to the settings before sending them.
    caller
        .require(Permission::ReadServerSettings)
        .or_else(|_| caller.require(Permission::WritePersons))
        .or_else(|_| caller.require(Permission::UploadChapter))?;
    Ok(Json(state.settings.current()))
}

#[utoipa::path(
    put,
    path = "/api/settings",
    operation_id = "settings_write",
    tag = "settings",
    description = "Replaces them all, then checks what is stored against them again. 400 `InvalidSettings` for a value out of its bounds.",
    request_body = SettingsDataDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn write(State(state): State<AppState>, caller: Caller, Json(wanted): Json<SettingsDataDto>) -> ApiResult<()> {
    caller.require(Permission::WriteServerSettings)?;
    let work = state.clone();
    state
        .to_the_end(async move {
            let state = work;
            let _open = data_folder::open(&state, DataFile::Settings).await?;
            let settings = state.settings.clone();
            let previous = match tokio::task::spawn_blocking(move || settings.overwrite(wanted)).await? {
                Ok(previous) => previous,
                Err(SettingsError::Invalid(error)) => {
                    tracing::warn!(%error, "settings refused");
                    return Err(ApiError::bad_request(ErrorCode::InvalidSettings));
                }
                Err(SettingsError::Io(error)) => {
                    tracing::error!(%error, "cannot write the settings");
                    return Err(ApiError::internal());
                }
            };
            let json = serde_json::to_string(&wanted).unwrap_or_default();
            tracing::info!("{} changed the server settings to {json}", caller.log_name());
            issues::settings_changed(&state, previous, wanted).await;
            Ok(())
        })
        .await
}
