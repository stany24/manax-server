//! Changing and deleting many series at once.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{
    AgeRatingChange, BatchFailureDto, BatchResultDto, MAX_BATCH_DELETE, MAX_BATCH_SERIES, SeriesDeleteDto,
    SeriesEditDto,
};
use manax_library::dto::permission::Permission;

use crate::auth::Caller;
use crate::batch;
use crate::error::{ApiError, ApiResult};
use crate::schema::{age_ratings, libraries, serie_tags, series, tags};
use crate::serie::{SerieChange, SeriesToRate, content, refresh_series, serie_changed};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_tags};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series/batch/edit", post(edit))
        .route("/api/series/batch/delete", post(delete))
}

/// Changes the same fields of many series.
#[utoipa::path(
    post,
    path = "/api/series/batch/edit",
    operation_id = "series_batch_edit",
    tag = "series",
    description = "A field left out stays as it is in each serie. At most 100 series. 400 `InvalidRequest` when nothing changes or a tag is both added and removed; 404 `LibraryDoesNotExist`, `TagDoesNotExist` or `AgeRatingDoesNotExist` for a target unknown or hidden. The series unknown or hidden are answered, the others are changed.",
    request_body = SeriesEditDto,
    responses((status = 200, body = BatchResultDto)),
    security(("bearer" = [])),
)]
pub async fn edit(
    State(state): State<AppState>,
    caller: Caller,
    Json(mut edit): Json<SeriesEditDto>,
) -> ApiResult<Json<BatchResultDto>> {
    caller.require(Permission::WriteSeries)?;
    if !edit.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    let ids = batch::serie_ids(std::mem::take(&mut edit.serie_ids), MAX_BATCH_SERIES)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    check_targets(connection, visibility, &edit)?;
                    let (found, failed) = batch::visible(connection, visibility, &ids)?;
                    store(connection, visibility, &found, &edit)?;
                    refresh_series(connection, SeriesToRate::Ids(&found))?;
                    Ok((found, failed))
                })
            },
            async move |state, (found, failed): (Vec<i64>, Vec<BatchFailureDto>)| {
                tracing::info!("{} updated {} series", caller.log_name(), found.len());
                for id in found {
                    let change = SerieChange::Updated {
                        id,
                        linked: Vec::new(),
                        persons: Vec::new(),
                    };
                    serie_changed(&state, change).await;
                }
                Json(BatchResultDto { failed })
            },
        )
        .await
}

/// Every library, tag and rating the edit names is one the caller may see.
fn check_targets(connection: &mut SqliteConnection, visibility: Visibility, edit: &SeriesEditDto) -> ApiResult<()> {
    if let Some(library) = edit.library.and_then(|change| change.library_id)
        && visible_libraries(visibility)
            .filter(libraries::id.eq(library))
            .select(libraries::id)
            .first::<i64>(connection)
            .optional()?
            .is_none()
    {
        return Err(ApiError::not_found(ErrorCode::LibraryDoesNotExist));
    }
    for &tag in edit.add_tag_ids.iter().chain(&edit.remove_tag_ids) {
        let found: Option<i64> = visible_tags(visibility)
            .filter(tags::id.eq(tag))
            .select(tags::id)
            .first(connection)
            .optional()?;
        if found.is_none() {
            return Err(ApiError::not_found(ErrorCode::TagDoesNotExist));
        }
    }
    if let Some(AgeRatingChange::Rating(rating)) = edit.age_rating {
        let found: Option<i64> = age_ratings::table
            .find(rating)
            .select(age_ratings::id)
            .first(connection)
            .optional()?;
        if found.is_none() {
            return Err(ApiError::not_found(ErrorCode::AgeRatingDoesNotExist));
        }
    }
    Ok(())
}

fn store(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
    edit: &SeriesEditDto,
) -> ApiResult<()> {
    let changed = || series::table.filter(series::id.eq_any(ids));
    diesel::update(changed())
        .set(series::last_modification.eq(Utc::now()))
        .execute(connection)?;
    if let Some(status) = edit.status {
        diesel::update(changed())
            .set(series::status.eq(status as i32))
            .execute(connection)?;
    }
    if let Some(change) = edit.library {
        match change.library_id {
            Some(library) => {
                diesel::update(changed())
                    .set(series::library_id.eq(library))
                    .execute(connection)?;
            }
            // As the edit of one serie: taking it out of its library does not remove a hidden one.
            None => {
                let visible: Vec<i64> = visible_libraries(visibility).select(libraries::id).load(connection)?;
                diesel::update(changed().filter(series::library_id.eq_any(visible)))
                    .set(series::library_id.eq(None::<i64>))
                    .execute(connection)?;
            }
        }
    }
    if let Some(change) = edit.age_rating {
        let (manual, rating) = match change {
            AgeRatingChange::Automatic => (false, None),
            AgeRatingChange::Unrated => (true, None),
            AgeRatingChange::Rating(rating) => (true, Some(rating)),
        };
        // An automatic rating is worked out by `refresh_series` next.
        diesel::update(changed())
            .set(series::is_age_rating_manual.eq(manual))
            .execute(connection)?;
        if manual {
            diesel::update(changed())
                .set(series::age_rating_id.eq(rating))
                .execute(connection)?;
        }
    }
    let added: Vec<_> = ids
        .iter()
        .flat_map(|&serie| {
            edit.add_tag_ids
                .iter()
                .map(move |&tag| (serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(tag)))
        })
        .collect();
    for row in added {
        diesel::insert_or_ignore_into(serie_tags::table)
            .values(row)
            .execute(connection)?;
    }
    diesel::delete(
        serie_tags::table
            .filter(serie_tags::serie_id.eq_any(ids))
            .filter(serie_tags::tag_id.eq_any(&edit.remove_tag_ids)),
    )
    .execute(connection)?;
    Ok(())
}

/// Deletes many series with their folders.
#[utoipa::path(
    post,
    path = "/api/series/batch/delete",
    operation_id = "series_batch_delete",
    tag = "series",
    description = "Each serie with its folder: chapters, poster and banner. At most 10 series. One unknown, hidden or whose folder is held (`ServerBusy`) is answered, the others are deleted.",
    request_body = SeriesDeleteDto,
    responses((status = 200, body = BatchResultDto)),
    security(("bearer" = [])),
)]
pub async fn delete(
    State(state): State<AppState>,
    caller: Caller,
    Json(delete): Json<SeriesDeleteDto>,
) -> ApiResult<Json<BatchResultDto>> {
    caller.require(Permission::DeleteSeries)?;
    let ids = batch::serie_ids(delete.serie_ids, MAX_BATCH_DELETE)?;
    // To its end: a client that gives up does not leave the list half deleted.
    let server = state.clone();
    state
        .to_the_end(async move {
            let mut failed = Vec::new();
            for serie_id in ids {
                if let Err(error) = content::delete(&server, &caller, serie_id).await {
                    failed.push(BatchFailureDto {
                        serie_id,
                        code: error.code,
                    });
                }
            }
            Ok(Json(BatchResultDto { failed }))
        })
        .await
}
