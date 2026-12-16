//! The owner's settings of the backup server and the state of the copy ([`crate::backup`]).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::backup::{BackupSettingsDto, BackupSettingsUpdateDto, BackupStatusDto};

use crate::auth::Caller;
use crate::backup::journal;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backup/settings", get(read).put(write).delete(remove))
        .route("/api/backup/status", get(status))
}

fn unwritten(error: std::io::Error) -> ApiError {
    tracing::error!(%error, "cannot write the backup settings");
    ApiError::internal()
}

#[utoipa::path(
    get,
    path = "/api/backup/settings",
    operation_id = "backup_settings_read",
    tag = "backup",
    description = "Null when not set. The key is never read back.",
    responses((status = 200, body = Option<BackupSettingsDto>)),
    security(("bearer" = [])),
)]
pub async fn read(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Option<BackupSettingsDto>>> {
    caller.require_owner(&state).await?;
    Ok(Json(state.backup.settings()))
}

#[utoipa::path(
    put,
    path = "/api/backup/settings",
    operation_id = "backup_settings_write",
    tag = "backup",
    description = "Without a key, the stored one is kept.",
    request_body = BackupSettingsUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub async fn write(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<BackupSettingsUpdateDto>,
) -> ApiResult<()> {
    caller.require_owner(&state).await?;
    let backup = state.backup.clone();
    let shown = format!("{wanted:?}");
    let valid = tokio::task::spawn_blocking(move || backup.set(wanted))
        .await?
        .map_err(unwritten)?;
    if !valid {
        return Err(ApiError::bad_request(ErrorCode::InvalidSettings));
    }
    tracing::info!(
        "{} set the backup server: {}",
        caller.log_name(),
        crate::logging::sanitize(&shown)
    );
    Ok(())
}

#[utoipa::path(
    delete,
    path = "/api/backup/settings",
    operation_id = "backup_settings_delete",
    tag = "backup",
    description = "Stops the backup. What the backup server holds stays.",
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub async fn remove(State(state): State<AppState>, caller: Caller) -> ApiResult<StatusCode> {
    caller.require_owner(&state).await?;
    let backup = state.backup.clone();
    tokio::task::spawn_blocking(move || backup.remove())
        .await?
        .map_err(unwritten)?;
    tracing::info!("{} removed the backup server", caller.log_name());
    Ok(StatusCode::OK)
}

#[utoipa::path(
    get,
    path = "/api/backup/status",
    operation_id = "backup_status",
    tag = "backup",
    description = "`pendingChanges` counts changed files and folders.",
    responses((status = 200, body = BackupStatusDto)),
    security(("bearer" = [])),
)]
pub async fn status(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<BackupStatusDto>> {
    caller.require_owner(&state).await?;
    let pending = state
        .db
        .run(|connection| -> ApiResult<u64> { Ok(journal::count(connection)?) })
        .await?;
    Ok(Json(state.backup.status(pending)))
}
