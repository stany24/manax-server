//! The folders of the server, for picking a save point (Komga's `api/v1/filesystem`, folders only).

use std::path::Path;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::save_point::{DirectoryDto, DirectoryListingDto, DirectoryRequestDto};

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::storage::disk;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/filesystem", post(list))
}

#[utoipa::path(
    post,
    path = "/api/filesystem",
    operation_id = "filesystem_list",
    tag = "save_points",
    description = "The folders in a folder of the server, hidden ones left out; an empty path for the root. 400 when the path is relative or cannot be read.",
    request_body = DirectoryRequestDto,
    responses((status = 200, body = DirectoryListingDto)),
    security(("bearer" = [])),
)]
async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<DirectoryRequestDto>,
) -> ApiResult<Json<DirectoryListingDto>> {
    caller.require_owner(&state).await?;
    let requested = if wanted.path.is_empty() {
        "/".to_owned()
    } else {
        wanted.path
    };
    let listing = tokio::task::spawn_blocking(move || read(Path::new(&requested))).await??;
    Ok(Json(listing))
}

fn read(requested: &Path) -> ApiResult<DirectoryListingDto> {
    let refused = || ApiError::bad_request(ErrorCode::SavePointPathDoesNotExist);
    if !requested.is_absolute() {
        return Err(refused());
    }
    let path = disk::normalize(requested);
    let mut directories: Vec<DirectoryDto> = std::fs::read_dir(&path)
        .map_err(|_| refused())?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            // A name that is not UTF-8 could not be sent back.
            let name = entry.file_name().into_string().ok()?;
            let path = entry.path();
            (!name.starts_with('.') && path.is_dir()).then(|| DirectoryDto {
                name,
                path: path.to_string_lossy().into_owned(),
            })
        })
        .collect();
    directories.sort_by_cached_key(|directory| directory.name.to_lowercase());
    Ok(DirectoryListingDto {
        parent: path.parent().map(|parent| parent.to_string_lossy().into_owned()),
        path: path.to_string_lossy().into_owned(),
        directories,
    })
}
