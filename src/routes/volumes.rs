//! Volumes. A volume groups the chapters of a serie numbered in its range; the volumes of
//! a serie never overlap, checked in the transaction storing them. Volumes of a serie hidden from the caller are not
//! found.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::volume::{SerieVolumesEditDto, VolumeCreateDto, VolumeDto, VolumeUpdateDto, volume_range};
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Hub, Rated};
use crate::logging::sanitize;
use crate::schema::volumes;
use crate::serie::is_visible;
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series/{id}/volumes", get(serie_volumes).put(edit_serie_volumes))
        .route("/api/volumes", post(create))
        .route("/api/volumes/{id}", get(read).put(update).delete(delete))
}

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = volumes, check_for_backend(diesel::sqlite::Sqlite))]
struct Volume {
    id: i64,
    serie_id: i64,
    start_index: i64,
    end_index: i64,
    title: String,
}

impl Volume {
    fn range(&self) -> (u32, u32) {
        (self.start_index as u32, self.end_index as u32)
    }

    fn into_dto(self) -> VolumeDto {
        let (start_index, end_index) = self.range();
        VolumeDto {
            id: self.id,
            serie_id: self.serie_id,
            start_index,
            end_index,
            title: self.title,
        }
    }
}

fn volume_not_found() -> ApiError {
    ApiError::not_found(ErrorCode::VolumeDoesNotExist)
}

fn find_visible(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> ApiResult<Volume> {
    volumes::table
        .find(id)
        .filter(volumes::serie_id.eq_any(visible_serie_ids(visibility)))
        .select(Volume::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(volume_not_found)
}

fn of_serie(connection: &mut SqliteConnection, serie_id: i64) -> QueryResult<Vec<Volume>> {
    volumes::table
        .filter(volumes::serie_id.eq(serie_id))
        .order(volumes::start_index)
        .select(Volume::as_select())
        .load(connection)
}

/// Checks the ranges of every volume of the serie as they are about to be stored (400).
fn check<'a>(volumes: impl IntoIterator<Item = &'a Volume>) -> ApiResult<()> {
    volume_range::check(volumes.into_iter().map(Volume::range)).map_err(ApiError::bad_request)
}

fn notify_changed(hub: &Hub, volume: VolumeDto, created: bool) {
    let content = Rated::Serie(volume.serie_id);
    let notification = if created {
        Notification::VolumeCreated(volume)
    } else {
        Notification::VolumeUpdated(volume)
    };
    hub.notify(
        Audience::Rated {
            permission: Permission::ReadVolumes,
            content,
            hidden: None,
        },
        notification,
    );
}

fn notify_deleted(hub: &Hub, id: i64) {
    hub.notify(
        Audience::Permission(Permission::ReadVolumes),
        Notification::VolumeDeleted(id),
    );
}

fn log_deleted(caller: &Caller, volume: &Volume) {
    tracing::info!(
        "{} deleted volume {} ({}) of serie {}",
        caller.log_name(),
        volume.id,
        LogName::volume(volume.id, sanitize(&volume.title)),
        volume.serie_id
    );
}

/// In the order of their first chapter.
#[utoipa::path(
    get,
    path = "/api/series/{id}/volumes",
    operation_id = "volumes_serie_volumes",
    tag = "volumes",
    description = "In the order of their first chapter.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<VolumeDto>)),
    security(("bearer" = [])),
)]
async fn serie_volumes(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<VolumeDto>>> {
    caller.allow(&state.features, Permission::ReadVolumes)?;
    let visibility = caller.visibility;
    let volumes = state
        .db
        .run(move |connection| -> ApiResult<_> {
            if !is_visible(connection, visibility, id)? {
                return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
            }
            Ok(of_serie(connection, id)?)
        })
        .await?;
    Ok(Json(volumes.into_iter().map(Volume::into_dto).collect()))
}

/// What the edit of a serie's volumes stored.
#[derive(Default)]
struct Edited {
    deleted: Vec<Volume>,
    updated: Vec<Volume>,
    created: Vec<Volume>,
}

/// Deletions (unknown ones skipped), partial updates and creations, all or nothing; the ranges are checked as the
/// volumes end up, so volumes can trade ranges. Deleting needs `DeleteVolumes` too (403). 404 for a hidden serie or a
/// volume to update that is not one of its own, 400 for a range refused.
#[utoipa::path(
    put,
    path = "/api/series/{id}/volumes",
    operation_id = "volumes_edit_serie_volumes",
    tag = "volumes",
    description = "Deletions (unknown ones skipped), partial updates and creations, all or nothing; the ranges are checked as the volumes end up, so volumes can trade ranges. Deleting needs `DeleteVolumes` too (403). 404 for a hidden serie or a volume to update that is not one of its own, 400 for a range refused.",
    params(("id" = i64, Path)),
    request_body = SerieVolumesEditDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn edit_serie_volumes(
    State(state): State<AppState>,
    caller: Caller,
    Path(serie_id): Path<i64>,
    Json(edit): Json<SerieVolumesEditDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteVolumes)?;
    if !edit.deleted.is_empty() {
        caller.require(Permission::DeleteVolumes)?;
    }
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Edited> {
                    if !is_visible(connection, visibility, serie_id)? {
                        return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                    }
                    let mut volumes: BTreeMap<i64, Volume> = of_serie(connection, serie_id)?
                        .into_iter()
                        .map(|volume| (volume.id, volume))
                        .collect();
                    let mut edited = Edited::default();
                    let deleted: BTreeSet<i64> = edit.deleted.iter().copied().collect();
                    edited.deleted = deleted.iter().filter_map(|id| volumes.remove(id)).collect();

                    let mut changed = BTreeSet::new();
                    for change in edit.updated {
                        let volume = volumes.get_mut(&change.id).ok_or_else(volume_not_found)?;
                        let title = change.title.unwrap_or_else(|| volume.title.clone());
                        let start_index = change.start_index.map_or(volume.start_index, i64::from);
                        let end_index = change.end_index.map_or(volume.end_index, i64::from);
                        if title != volume.title || start_index != volume.start_index || end_index != volume.end_index {
                            volume.title = title;
                            volume.start_index = start_index;
                            volume.end_index = end_index;
                            changed.insert(volume.id);
                        }
                    }

                    let created: Vec<Volume> = edit
                        .created
                        .into_iter()
                        .map(|volume| Volume {
                            id: 0,
                            serie_id,
                            start_index: i64::from(volume.start_index),
                            end_index: i64::from(volume.end_index),
                            title: volume.title,
                        })
                        .collect();
                    check(volumes.values().chain(&created))?;

                    let deleted_ids: Vec<i64> = edited.deleted.iter().map(|volume| volume.id).collect();
                    diesel::delete(volumes::table.filter(volumes::id.eq_any(deleted_ids))).execute(connection)?;
                    for id in changed {
                        let volume = volumes.remove(&id).expect("changed volumes are of the serie");
                        diesel::update(volumes::table.find(id))
                            .set((
                                volumes::title.eq(&volume.title),
                                volumes::start_index.eq(volume.start_index),
                                volumes::end_index.eq(volume.end_index),
                            ))
                            .execute(connection)?;
                        edited.updated.push(volume);
                    }
                    for volume in created {
                        edited.created.push(
                            diesel::insert_into(volumes::table)
                                .values((
                                    volumes::serie_id.eq(serie_id),
                                    volumes::start_index.eq(volume.start_index),
                                    volumes::end_index.eq(volume.end_index),
                                    volumes::title.eq(&volume.title),
                                ))
                                .returning(Volume::as_returning())
                                .get_result(connection)?,
                        );
                    }
                    Ok(edited)
                })
            },
            async move |state, edited| {
                for volume in edited.deleted {
                    log_deleted(&caller, &volume);
                    notify_deleted(&state.hub, volume.id);
                }
                for volume in edited.updated {
                    notify_changed(&state.hub, volume.into_dto(), false);
                }
                for volume in edited.created {
                    notify_changed(&state.hub, volume.into_dto(), true);
                }
                StatusCode::OK
            },
        )
        .await
}

#[utoipa::path(
    get,
    path = "/api/volumes/{id}",
    operation_id = "volumes_read",
    tag = "volumes",
    description = "404 for a volume of a hidden serie.",
    params(("id" = i64, Path)),
    responses((status = 200, body = VolumeDto)),
    security(("bearer" = [])),
)]
async fn read(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<VolumeDto>> {
    caller.allow(&state.features, Permission::ReadVolumes)?;
    let visibility = caller.visibility;
    let volume = state
        .db
        .run(move |connection| find_visible(connection, visibility, id))
        .await?;
    Ok(Json(volume.into_dto()))
}

/// Returns the id of the new volume. 404 for a hidden serie, 400 for a range refused.
#[utoipa::path(
    post,
    path = "/api/volumes",
    operation_id = "volumes_create",
    tag = "volumes",
    description = "Returns the id of the new volume. 404 for a hidden serie, 400 for a range refused.",
    request_body = VolumeCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<VolumeCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.allow(&state.features, Permission::WriteVolumes)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                // Two volumes saved at once would otherwise both pass the overlap check before either is stored.
                connection.immediate_transaction(|connection| -> ApiResult<Volume> {
                    if !is_visible(connection, visibility, wanted.serie_id)? {
                        return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                    }
                    let mut volumes = of_serie(connection, wanted.serie_id)?;
                    volumes.push(Volume {
                        id: 0,
                        serie_id: wanted.serie_id,
                        start_index: i64::from(wanted.start_index),
                        end_index: i64::from(wanted.end_index),
                        title: wanted.title,
                    });
                    check(&volumes)?;
                    let volume = volumes.pop().expect("pushed above");
                    Ok(diesel::insert_into(volumes::table)
                        .values((
                            volumes::serie_id.eq(volume.serie_id),
                            volumes::start_index.eq(volume.start_index),
                            volumes::end_index.eq(volume.end_index),
                            volumes::title.eq(&volume.title),
                        ))
                        .returning(Volume::as_returning())
                        .get_result(connection)?)
                })
            },
            async move |state, volume| {
                let id = volume.id;
                notify_changed(&state.hub, volume.into_dto(), true);
                (
                    StatusCode::CREATED,
                    [(header::LOCATION, format!("/api/volumes/{id}"))],
                    Json(id),
                )
            },
        )
        .await
}

/// 404 for a volume of a hidden serie, 400 for a range refused.
#[utoipa::path(
    put,
    path = "/api/volumes/{id}",
    operation_id = "volumes_update",
    tag = "volumes",
    description = "404 for a volume of a hidden serie, 400 for a range refused.",
    params(("id" = i64, Path)),
    request_body = VolumeUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<VolumeUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WriteVolumes)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                // Like create, the overlap check has to see the volumes saved at the same time.
                connection.immediate_transaction(|connection| -> ApiResult<Volume> {
                    let mut volume = find_visible(connection, visibility, id)?;
                    volume.start_index = i64::from(wanted.start_index);
                    volume.end_index = i64::from(wanted.end_index);
                    volume.title = wanted.title;
                    let mut volumes = of_serie(connection, volume.serie_id)?;
                    volumes.retain(|other| other.id != id);
                    check(volumes.iter().chain([&volume]))?;
                    diesel::update(volumes::table.find(id))
                        .set((
                            volumes::title.eq(&volume.title),
                            volumes::start_index.eq(volume.start_index),
                            volumes::end_index.eq(volume.end_index),
                        ))
                        .execute(connection)?;
                    Ok(volume)
                })
            },
            async move |state, volume| {
                notify_changed(&state.hub, volume.into_dto(), false);
                StatusCode::OK
            },
        )
        .await
}

/// Its chapters are kept. 404 for a volume of a hidden serie.
#[utoipa::path(
    delete,
    path = "/api/volumes/{id}",
    operation_id = "volumes_delete",
    tag = "volumes",
    description = "Its chapters are kept. 404 for a volume of a hidden serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::DeleteVolumes)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Volume> {
                    let volume = find_visible(connection, visibility, id)?;
                    diesel::delete(volumes::table.find(id)).execute(connection)?;
                    Ok(volume)
                })
            },
            async move |state, volume| {
                log_deleted(&caller, &volume);
                notify_deleted(&state.hub, id);
                StatusCode::NO_CONTENT
            },
        )
        .await
}
