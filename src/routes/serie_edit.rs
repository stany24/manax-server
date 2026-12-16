//! Creating, editing and deleting series. Links to series hidden from the editor are neither shown to them nor
//! changed by their edits.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{SerieCreateDto, SerieRelationDto, SerieUpdateDto, Status};
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use super::age_ratings::{SeriesToRate, refresh_series};
use super::persons::store_serie_persons;
use super::series::{is_visible, similar_pairs};
use super::tags::store_serie_tags;
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::logging::sanitize;
use crate::schema::{age_ratings, alternative_titles, libraries, save_points, serie_relations, series, similar_series};
use crate::state::AppState;
use crate::storage::{self, SERIE_FOLDER_WAIT};
use crate::visibility::{Visibility, visible_libraries, visible_serie_ids, visible_series};
use crate::{files, issues};

/// A serie named twice with two different types: a pair of series stands in one relation only.
fn has_conflicting_relations(relations: &[SerieRelationDto]) -> bool {
    let mut types = HashMap::new();
    relations.iter().any(|relation| {
        *types.entry(relation.related_serie_id).or_insert(relation.relation_type) != relation.relation_type
    })
}

/// Returns the id of the new serie, made on the save point chosen by `storage::choose_save_point`.
#[utoipa::path(
    post,
    path = "/api/series",
    operation_id = "series_create",
    tag = "series",
    description = "Returns the id of the new serie, made on the save point chosen by `storage::choose_save_point`.",
    request_body = SerieCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(serie): Json<SerieCreateDto>,
) -> ApiResult<Response> {
    caller.require(Permission::WriteSeries)?;
    let save_points: Vec<(i64, String)> = state
        .db
        .run(|connection| -> ApiResult<_> {
            Ok(save_points::table
                .select((save_points::id, save_points::path))
                .load(connection)?)
        })
        .await?;
    // Not the one being deleted: its series are leaving it.
    let deleted = state
        .save_point_deletions
        .current()
        .map(|deletion| deletion.save_point_id);
    let save_point = tokio::task::spawn_blocking(move || {
        storage::choose_save_point(
            save_points
                .iter()
                .filter(|(id, _)| Some(*id) != deleted)
                .map(|(id, path)| (*id, path.as_str())),
        )
    })
    .await?
    .ok_or_else(|| ApiError::bad_request(ErrorCode::NoSavePointAvailable))?;
    if serie.title.trim().is_empty() {
        return Err(ApiError::bad_request(ErrorCode::InvalidSerieData));
    }
    let title = serie.title;
    let id = state
        .db
        .run({
            let title = title.clone();
            move |connection| -> ApiResult<i64> {
                let now = Utc::now();
                let inserted = diesel::insert_into(series::table)
                    .values((
                        series::save_point_id.eq(save_point),
                        series::title.eq(&title),
                        series::description.eq(""),
                        series::status.eq(Status::Ongoing as i32),
                        series::creation.eq(now),
                        series::last_modification.eq(now),
                    ))
                    .returning(series::id)
                    .get_result(connection);
                match inserted {
                    Ok(id) => Ok(id),
                    // Its save point was deleted since it was chosen.
                    Err(diesel::result::Error::DatabaseError(
                        diesel::result::DatabaseErrorKind::ForeignKeyViolation,
                        _,
                    )) => Err(ApiError::bad_request(ErrorCode::NoSavePointAvailable)),
                    Err(error) => Err(error.into()),
                }
            }
        })
        .await?;

    // Made where the serie is once its folder is held: it may have been moved off a save point being deleted.
    let Some(_folder) = state.serie_folders.try_acquire(id, SERIE_FOLDER_WAIT).await else {
        // Undone, so that trying again does not create it twice.
        state
            .db
            .run(move |connection| -> ApiResult<usize> {
                Ok(diesel::delete(series::table.find(id)).execute(connection)?)
            })
            .await?;
        return Err(ApiError::busy());
    };
    let current: Option<String> = state
        .db
        .run(move |connection| -> ApiResult<_> {
            // Whatever its rating: the caller just made it.
            Ok(visible_series(Visibility::Everything)
                .inner_join(save_points::table)
                .filter(series::id.eq(id))
                .select(save_points::path)
                .first(connection)
                .optional()?)
        })
        .await?;
    if let Some(save_point) = current {
        let folder = files::serie_folder(&save_point, id);
        if let Err(error) = tokio::fs::create_dir_all(&folder).await {
            tracing::error!(serie = id, %error, "creating the serie folder failed");
        }
    }

    tracing::info!(
        "{} created serie {id} ({}) on save point {save_point}",
        caller.log_name(),
        LogName::serie(id, sanitize(&title))
    );
    issues::serie_changed(&state, id).await;
    state.hub.serie_created(id);
    Ok((
        StatusCode::CREATED,
        [(axum::http::header::LOCATION, format!("/api/series/{id}"))],
        Json(id),
    )
        .into_response())
}

/// Metadata, tags, alternative titles, a manual age rating, and while the `RelatedSeries` feature is on its relations
/// and similar series. Tags hidden from the editor stay; credits naming an unknown person or role are dropped. Unless
/// rated by hand, it is rerated from its tags and library, hidden from the editor or not.
#[utoipa::path(
    put,
    path = "/api/series/{id}",
    operation_id = "series_update",
    tag = "series",
    description = "Metadata, tags, alternative titles, a manual age rating, and while the `RelatedSeries` feature is on its relations and similar series. Tags hidden from the editor stay; credits naming an unknown person or role are dropped. Unless rated by hand, it is rerated from its tags and library, hidden from the editor or not.",
    params(("id" = i64, Path)),
    request_body = SerieUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
pub async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(update): Json<SerieUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteSeries)?;
    let visibility = caller.visibility;
    let update_links = state.features.is_enabled(FeatureType::RelatedSeries);
    let update_credits = state.features.is_enabled(FeatureType::Persons);
    let title = update.title.clone();
    let (changed_similar, changed_persons) = state
        .db
        .run(move |connection| -> ApiResult<(Vec<i64>, Vec<i64>)> {
            connection.immediate_transaction(|connection| {
                if !is_visible(connection, visibility, id)? {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                if update.title.trim().is_empty() || has_conflicting_relations(&update.relations) {
                    return Err(ApiError::bad_request(ErrorCode::InvalidSerieData));
                }
                let changed_persons = if update_credits {
                    store_serie_persons(connection, id, &update.persons)?
                } else {
                    Vec::new()
                };
                let changed_similar = store_update(connection, visibility, id, update, update_links)?;
                refresh_series(connection, SeriesToRate::Ids(&[id]))?;
                Ok((changed_similar, changed_persons))
            })
        })
        .await?;
    tracing::info!(
        "{} updated serie {id} ({})",
        caller.log_name(),
        LogName::serie(id, sanitize(&title))
    );
    issues::serie_changed(&state, id).await;
    // Similarity is symmetric, so the series on the other side of an added or removed link changed too.
    state
        .hub
        .series_updated([id].into_iter().chain(changed_similar).collect());
    // Their credits list the serie.
    for person in changed_persons {
        state.hub.person_updated(person);
    }
    Ok(StatusCode::OK)
}

/// Returns the series whose similarity to this one was added or removed.
fn store_update(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    update: SerieUpdateDto,
    update_links: bool,
) -> ApiResult<Vec<i64>> {
    let now = Utc::now();
    let library_id = match update.library_id {
        Some(library) => visible_libraries(visibility)
            .filter(libraries::id.eq(library))
            .select(libraries::id)
            .first::<i64>(connection)
            .optional()?,
        None => None,
    };
    diesel::update(series::table.find(id))
        .set((
            series::title.eq(&update.title),
            series::description.eq(&update.description),
            series::library_id.eq(library_id),
            series::status.eq(update.status as i32),
            series::last_modification.eq(update.last_modification.filter(|date| *date < now).unwrap_or(now)),
            series::is_age_rating_manual.eq(update.is_age_rating_manual),
        ))
        .execute(connection)?;
    if let Some(creation) = update.creation.filter(|date| *date < now) {
        diesel::update(series::table.find(id))
            .set(series::creation.eq(creation))
            .execute(connection)?;
    }
    if update.is_age_rating_manual {
        let rating = match update.age_rating_id {
            Some(rating) => age_ratings::table
                .find(rating)
                .select(age_ratings::id)
                .first::<i64>(connection)
                .optional()?,
            None => None,
        };
        diesel::update(series::table.find(id))
            .set(series::age_rating_id.eq(rating))
            .execute(connection)?;
    }

    store_serie_tags(connection, visibility, id, &update.tag_ids)?;

    diesel::delete(alternative_titles::table.filter(alternative_titles::serie_id.eq(id))).execute(connection)?;
    let titles: Vec<_> = update
        .alternative_titles
        .iter()
        .filter(|title| !title.name.trim().is_empty())
        .map(|title| {
            (
                alternative_titles::serie_id.eq(id),
                alternative_titles::name.eq(title.name.trim()),
                alternative_titles::language.eq(title.language.trim()),
            )
        })
        .collect();
    diesel::insert_into(alternative_titles::table)
        .values(&titles)
        .execute(connection)?;

    if !update_links {
        return Ok(Vec::new());
    }
    let linkable = linkable_series(
        connection,
        visibility,
        id,
        update
            .relations
            .iter()
            .map(|relation| relation.related_serie_id)
            .chain(update.similar_serie_ids.iter().copied()),
    )?;
    store_relations(connection, visibility, id, &update.relations, &linkable)?;
    store_similar(connection, visibility, id, &update.similar_serie_ids, &linkable)
}

/// Those of these ids naming another serie the editor may see.
fn linkable_series(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    candidates: impl Iterator<Item = i64>,
) -> QueryResult<HashSet<i64>> {
    let candidates: HashSet<i64> = candidates.filter(|candidate| *candidate != id).collect();
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(visible_series(visibility)
        .filter(series::id.eq_any(candidates))
        .select(series::id)
        .load::<i64>(connection)?
        .into_iter()
        .collect())
}

/// Replaces the relations of the serie to the series the editor may see; those to hidden series stay.
fn store_relations(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    relations: &[SerieRelationDto],
    linkable: &HashSet<i64>,
) -> QueryResult<()> {
    diesel::delete(
        serie_relations::table
            .filter(serie_relations::serie_id.eq(id))
            .filter(serie_relations::related_serie_id.eq_any(visible_serie_ids(visibility))),
    )
    .execute(connection)?;
    let mut seen = HashSet::new();
    let rows: Vec<_> = relations
        .iter()
        .filter(|relation| linkable.contains(&relation.related_serie_id) && seen.insert(relation.related_serie_id))
        .map(|relation| {
            (
                serie_relations::serie_id.eq(id),
                serie_relations::related_serie_id.eq(relation.related_serie_id),
                serie_relations::relation_type.eq(relation.relation_type as i32),
            )
        })
        .collect();
    diesel::insert_into(serie_relations::table)
        .values(&rows)
        .execute(connection)?;
    Ok(())
}

/// Replaces the similar series the editor may see, each pair stored once whichever side it was stored from; those
/// hidden stay. Returns the series added or removed.
fn store_similar(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    wanted: &[i64],
    linkable: &HashSet<i64>,
) -> ApiResult<Vec<i64>> {
    let previous: HashSet<i64> = similar_pairs(connection, visibility, &[id])?
        .into_iter()
        .map(|(_, similar)| similar)
        .collect();
    let wanted: HashSet<i64> = wanted
        .iter()
        .copied()
        .filter(|similar| linkable.contains(similar))
        .collect();
    let removed: Vec<i64> = previous.difference(&wanted).copied().collect();
    let added: Vec<i64> = wanted.difference(&previous).copied().collect();
    diesel::delete(
        similar_series::table.filter(
            similar_series::serie_id
                .eq(id)
                .and(similar_series::similar_serie_id.eq_any(&removed))
                .or(similar_series::similar_serie_id
                    .eq(id)
                    .and(similar_series::serie_id.eq_any(&removed))),
        ),
    )
    .execute(connection)?;
    let rows: Vec<_> = added
        .iter()
        .map(|similar| {
            (
                similar_series::serie_id.eq(id),
                similar_series::similar_serie_id.eq(*similar),
            )
        })
        .collect();
    diesel::insert_into(similar_series::table)
        .values(&rows)
        .execute(connection)?;
    let mut changed: Vec<i64> = removed.into_iter().chain(added).collect();
    changed.sort_unstable();
    Ok(changed)
}

/// Replaces the relations of a serie and nothing else, so mirroring a relation onto the other side cannot overwrite a
/// concurrent edit of its metadata.
#[utoipa::path(
    put,
    path = "/api/series/{id}/relations",
    operation_id = "series_set_relations",
    tag = "series",
    description = "Replaces the relations of a serie and nothing else, so mirroring a relation onto the other side cannot overwrite a concurrent edit of its metadata.",
    params(("id" = i64, Path)),
    request_body = Vec<SerieRelationDto>,
    responses((status = 204)),
    security(("bearer" = [])),
)]
pub async fn set_relations(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(relations): Json<Vec<SerieRelationDto>>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteSeries)?;
    state.features.require(FeatureType::RelatedSeries)?;
    if has_conflicting_relations(&relations) {
        return Err(ApiError::bad_request(ErrorCode::InvalidSerieData));
    }
    let visibility = caller.visibility;
    let count = relations.len();
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            connection.immediate_transaction(|connection| {
                if !is_visible(connection, visibility, id)? {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                let linkable = linkable_series(
                    connection,
                    visibility,
                    id,
                    relations.iter().map(|relation| relation.related_serie_id),
                )?;
                store_relations(connection, visibility, id, &relations, &linkable)?;
                diesel::update(series::table.find(id))
                    .set(series::last_modification.eq(Utc::now()))
                    .execute(connection)?;
                Ok(())
            })
        })
        .await?;
    tracing::info!("{} set {count} relations on serie {id}", caller.log_name());
    state.hub.series_updated(vec![id]);
    Ok(StatusCode::OK)
}

/// With its folder: chapters, poster and banner. 503 `ServerBusy` while the folder is held.
#[utoipa::path(
    delete,
    path = "/api/series/{id}",
    operation_id = "series_delete",
    tag = "series",
    description = "With its folder: chapters, poster and banner. 503 `ServerBusy` while the folder is held.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
pub async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteSeries)?;
    let _folder = state.serie_folders.hold(id).await?;
    let visibility = caller.visibility;
    let (title, save_point) = state
        .db
        .run(move |connection| -> ApiResult<(String, String)> {
            connection.immediate_transaction(|connection| {
                let found: (String, String) = visible_series(visibility)
                    .inner_join(save_points::table)
                    .filter(series::id.eq(id))
                    .select((series::title, save_points::path))
                    .first(connection)
                    .optional()?
                    .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))?;
                diesel::delete(series::table.find(id)).execute(connection)?;
                Ok(found)
            })
        })
        .await?;
    let folder = files::serie_folder(&save_point, id);
    match tokio::fs::remove_dir_all(&folder).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::error!(
            serie = id,
            %error,
            "deleting {} failed",
            LogName::path(folder.to_string_lossy())
        ),
    }
    tracing::info!(
        "{} deleted serie {id} ({}) and {}",
        caller.log_name(),
        LogName::serie(id, sanitize(&title)),
        LogName::path(folder.to_string_lossy())
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadSeries),
        Notification::SerieDeleted(id),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use manax_library::dto::serie::SerieRelationType;

    use super::*;

    fn relation(related_serie_id: i64, relation_type: SerieRelationType) -> SerieRelationDto {
        SerieRelationDto {
            related_serie_id,
            relation_type,
        }
    }

    #[test]
    fn one_type_per_related_serie() {
        assert!(!has_conflicting_relations(&[
            relation(2, SerieRelationType::Sequel),
            relation(2, SerieRelationType::Sequel),
            relation(3, SerieRelationType::Prequel),
        ]));
        assert!(has_conflicting_relations(&[
            relation(2, SerieRelationType::Sequel),
            relation(2, SerieRelationType::Prequel),
        ]));
    }
}
