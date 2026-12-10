use std::path::Path as FsPath;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel::result::DatabaseErrorKind;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::save_point::{SavePointCreateDto, SavePointDto};
use manax_library::logging::LogName;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::schema::save_points;
use crate::state::AppState;
use crate::storage::disk;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/save-points", get(list).post(create))
        .route("/api/save-points/{id}", get(read))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = save_points)]
struct SavePoint {
    id: i64,
    path: String,
    creation: DateTime<Utc>,
}

impl SavePoint {
    fn into_dto(self) -> SavePointDto {
        SavePointDto {
            id: self.id,
            path: self.path,
            creation: self.creation,
        }
    }
}

async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadSavePoints)?;
    let ids = state
        .db
        .run(|connection| -> ApiResult<_> {
            Ok(save_points::table
                .select(save_points::id)
                .order(save_points::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(ids))
}

async fn read(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<SavePointDto>> {
    caller.require(Permission::ReadSavePoints)?;
    let save_point = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(save_points::table
                .find(id)
                .select(SavePoint::as_select())
                .first(connection)
                .optional()?)
        })
        .await?
        .ok_or_else(|| ApiError::not_found(ErrorCode::SavePointDoesNotExist))?;
    Ok(Json(save_point.into_dto()))
}

/// 400 when the folder does not exist or the path is relative (it would depend on the server's working folder), 409
/// when it is a save point already or lies inside or around one.
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<SavePointCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::WriteSavePoints)?;
    let requested = FsPath::new(&wanted.path);
    if !requested.is_absolute() {
        return Err(ApiError::bad_request(ErrorCode::SavePointPathDoesNotExist));
    }
    // One spelling per folder, so the unique index sees "/a" and "/a/" as the same save point.
    let path = disk::normalize(requested);
    let id = state
        .db
        .run(move |connection| {
            if !path.is_dir() {
                return Err(ApiError::bad_request(ErrorCode::SavePointPathDoesNotExist));
            }
            // The folder of a serie on the outer one could be the inner one, or hold its series, and deleting it
            // would delete them. Links are followed, as they can hide that one is inside the other. Checked and
            // stored in one write transaction, so two nested ones cannot both pass.
            let resolved = disk::resolve_links(&path);
            let stored = path.to_string_lossy().into_owned();
            connection.immediate_transaction(|connection| {
                let existing: Vec<String> = save_points::table.select(save_points::path).load(connection)?;
                for other in existing {
                    let other = disk::resolve_links(FsPath::new(&other));
                    let inside = disk::is_same_or_inside(&resolved, &other);
                    let around = disk::is_same_or_inside(&other, &resolved);
                    if inside && around {
                        return Err(ApiError::conflict(ErrorCode::SavePointAlreadyExists));
                    }
                    if inside || around {
                        return Err(ApiError::conflict(ErrorCode::SavePointCannotBeNested));
                    }
                }
                diesel::insert_into(save_points::table)
                    .values((save_points::path.eq(&stored), save_points::creation.eq(Utc::now())))
                    .returning(save_points::id)
                    .get_result::<i64>(connection)
                    .map_err(|error| match error {
                        diesel::result::Error::DatabaseError(DatabaseErrorKind::UniqueViolation, _) => {
                            ApiError::conflict(ErrorCode::SavePointAlreadyExists)
                        }
                        error => error.into(),
                    })
                    .map(|id| (id, stored))
            })
        })
        .await;
    let (id, stored) = id?;
    tracing::info!(
        "{} created save point {id} at {}",
        caller.log_name(),
        LogName::path(stored)
    );
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, format!("/api/save-points/{id}"))],
        Json(id),
    ))
}
