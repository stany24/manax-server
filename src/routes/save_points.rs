use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
use manax_library::dto::save_point::{
    SavePointCreateDto, SavePointDeletionDto, SavePointDeletionPreviewDto, SavePointDto,
};
use manax_library::logging::LogName;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::schema::{save_points, series};
use crate::state::AppState;
use crate::storage::{deletion, disk};
use crate::visibility::{Visibility, visible_series};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/save-points", get(list).post(create))
        .route("/api/save-points/deletions", get(deletions))
        .route("/api/save-points/{id}", get(read).delete(delete))
        .route("/api/save-points/{id}/deletion-preview", get(deletion_preview))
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

/// The deletions running, so that a client which missed their notifications can catch up.
async fn deletions(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<SavePointDeletionDto>>> {
    caller.require(Permission::ReadSavePoints)?;
    Ok(Json(state.save_point_deletions.current().into_iter().collect()))
}

/// What deleting the save point would move, and why it would be refused if it would. Starts nothing.
async fn deletion_preview(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<SavePointDeletionPreviewDto>> {
    caller.require(Permission::WriteSavePoints)?;
    let check = check_deletion(&state, id, true).await?;
    let size = check.sizes.values().sum::<u64>();
    Ok(Json(SavePointDeletionPreviewDto {
        series_count: check.sizes.len() as i32,
        size: i64::try_from(size).unwrap_or(i64::MAX),
        refusal: check.refusal,
    }))
}

/// Starts moving the series of the save point to the others, after which it is deleted. A 202 means started: the
/// progress and the outcome are notified. 400 with the reason when refused, 409 while another deletion runs.
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteSavePoints)?;
    // A client giving up drops this future while the series are measured: nothing is started then.
    let check = check_deletion(&state, id, false).await?;
    let in_progress = || ApiError::conflict(ErrorCode::SavePointDeletionInProgress);
    match check.refusal {
        Some(ErrorCode::SavePointDeletionInProgress) => return Err(in_progress()),
        Some(refusal) => return Err(ApiError::bad_request(refusal)),
        None => {}
    }
    let count = check.sizes.len();
    // Another one may have started since it was checked.
    if !deletion::start(&state, id, check.path, check.sizes) {
        return Err(in_progress());
    }
    tracing::info!(
        "{} is deleting save point {id}, moving its {count} series",
        caller.log_name()
    );
    Ok(StatusCode::ACCEPTED)
}

struct DeletionCheck {
    path: String,
    /// The size of each serie on the save point, by id.
    sizes: HashMap<i64, u64>,
    refusal: Option<ErrorCode>,
}

/// Set once dropped, so that the walk of a request whose client gave up stops.
struct Abandoned(Arc<AtomicBool>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Measuring walks all the files of the series, so it is only done once the quick checks passed, unless
/// `measure_refused`.
async fn check_deletion(state: &AppState, id: i64, measure_refused: bool) -> ApiResult<DeletionCheck> {
    let (path, serie_ids, others) = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let path: String = save_points::table
                .find(id)
                .select(save_points::path)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::SavePointDoesNotExist))?;
            // All of them have to go, those hidden from the caller too.
            let serie_ids: Vec<i64> = visible_series(Visibility::Everything)
                .filter(series::save_point_id.eq(id))
                .select(series::id)
                .load(connection)?;
            let others: Vec<(i64, String)> = save_points::table
                .filter(save_points::id.ne(id))
                .select((save_points::id, save_points::path))
                .load(connection)?;
            Ok((path, serie_ids, others))
        })
        .await?;
    let running = state.save_point_deletions.current().is_some();
    let abandoned = Abandoned(Arc::new(AtomicBool::new(false)));
    let stop = abandoned.0.clone();
    let check = tokio::task::spawn_blocking(move || {
        let source = PathBuf::from(&path);
        let targets = deletion::targets_of(&source, others);
        let mut refusal = if running {
            Some(ErrorCode::SavePointDeletionInProgress)
        } else if serie_ids.is_empty() {
            None
        } else if !source.is_dir() {
            // Its disk may only be unplugged: moving its series would leave their files behind.
            Some(ErrorCode::SavePointPathDoesNotExist)
        } else {
            targets.is_empty().then_some(ErrorCode::NoSavePointAvailable)
        };
        let mut sizes = HashMap::new();
        if refusal.is_none() || measure_refused {
            for serie_id in serie_ids {
                let folder = files::serie_folder(&path, serie_id);
                sizes.insert(serie_id, deletion::size_of(&folder, &stop));
            }
        }
        if refusal.is_none() && !deletion::can_hold(&source, &targets, sizes.values().copied()) {
            refusal = Some(ErrorCode::NotEnoughSpaceInSavePoints);
        }
        DeletionCheck { path, sizes, refusal }
    })
    .await?;
    Ok(check)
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
