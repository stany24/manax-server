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
use manax_library::dto::serie::{SerieCreateDto, SerieRelationDto, SerieRelationType, SerieUpdateDto};
use manax_library::logging::LogName;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{age_ratings, alternative_titles, libraries, save_points, serie_relations, series, similar_series};
use crate::serie::{
    SerieChange, SeriesToRate, content, is_visible, refresh_series, relation_type_of, serie_changed, similar_pairs,
    store_serie_persons, store_serie_tags,
};
use crate::state::AppState;
use crate::storage;
use crate::visibility::{Visibility, visible_libraries, visible_serie_ids, visible_series};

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
    responses((status = 201, body = i64)),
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
    let id = content::create(&state, &caller, serie.title, save_point).await?;
    Ok((
        StatusCode::CREATED,
        [(axum::http::header::LOCATION, format!("/api/series/{id}"))],
        Json(id),
    )
        .into_response())
}

/// Metadata, tags, alternative titles, a manual age rating, and while the `RelatedSeries` feature is on its relations
/// and similar series. Tags and a library hidden from the editor stay; credits naming an unknown person or role are
/// dropped. Unless rated by hand, it is rerated from its tags and library, hidden from the editor or not.
#[utoipa::path(
    put,
    path = "/api/series/{id}",
    operation_id = "series_update",
    tag = "series",
    description = "Metadata, tags, alternative titles, a manual age rating, and while the `RelatedSeries` feature is on its relations and similar series. Tags and a library hidden from the editor stay; credits naming an unknown person or role are dropped. Unless rated by hand, it is rerated from its tags and library, hidden from the editor or not.",
    params(("id" = i64, Path)),
    request_body = SerieUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
pub async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(update): Json<SerieUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteSeries)?;
    let context = caller.read_context(&state.features);
    let visibility = context.sight.series();
    let update_links = state.features.is_enabled(FeatureType::RelatedSeries);
    let title = update.title.clone();
    state
        .change(
            move |connection| -> ApiResult<(Vec<i64>, Vec<i64>)> {
                connection.immediate_transaction(|connection| {
                    if !is_visible(connection, visibility, id)? {
                        return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                    }
                    if update.title.trim().is_empty() || has_conflicting_relations(&update.relations) {
                        return Err(ApiError::bad_request(ErrorCode::InvalidSerieData));
                    }
                    let changed_persons = if context.credits {
                        store_serie_persons(connection, id, &update.persons)?
                    } else {
                        Vec::new()
                    };
                    let linked = store_update(connection, visibility, id, update, update_links)?;
                    refresh_series(connection, SeriesToRate::Ids(&[id]))?;
                    Ok((linked, changed_persons))
                })
            },
            async move |state, (linked, changed_persons)| {
                tracing::info!(
                    "{} updated serie {id} ({})",
                    caller.log_name(),
                    LogName::serie(id, sanitize(&title))
                );
                let change = SerieChange::Updated {
                    id,
                    linked,
                    persons: changed_persons,
                };
                serie_changed(&state, change).await;
                StatusCode::OK
            },
        )
        .await
}

/// Returns the other series whose links to this one changed.
fn store_update(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    update: SerieUpdateDto,
    update_links: bool,
) -> ApiResult<Vec<i64>> {
    let now = Utc::now();
    let previous: Option<i64> = visible_series(visibility)
        .filter(series::id.eq(id))
        .select(series::library_id)
        .first(connection)?;
    let visible: Vec<i64> = visible_libraries(visibility)
        .filter(libraries::id.eq_any(update.library_id.into_iter().chain(previous)))
        .select(libraries::id)
        .load(connection)?;
    // The editor was shown no library in place of a hidden one, so giving none back does not remove it.
    let library_id = update
        .library_id
        .filter(|library| visible.contains(library))
        .or(previous.filter(|library| !visible.contains(library)));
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
    let mut linked = store_relations(connection, visibility, id, &update.relations, &linkable)?;
    linked.extend(store_similar(
        connection,
        visibility,
        id,
        &update.similar_serie_ids,
        &linkable,
    )?);
    linked.sort_unstable();
    linked.dedup();
    Ok(linked)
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

/// Replaces the relations of the serie to the series the editor may see; those to hidden series stay. What changed is
/// given back to the other series: returns those whose own relation to this one changed.
fn store_relations(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
    relations: &[SerieRelationDto],
    linkable: &HashSet<i64>,
) -> QueryResult<Vec<i64>> {
    let visible = serie_relations::table
        .filter(serie_relations::serie_id.eq(id))
        .filter(serie_relations::related_serie_id.eq_any(visible_serie_ids(visibility)));
    let before: HashMap<i64, SerieRelationType> = visible
        .select((serie_relations::related_serie_id, serie_relations::relation_type))
        .load::<(i64, i32)>(connection)?
        .into_iter()
        .map(|(related, stored)| (related, relation_type_of(stored)))
        .collect();
    let after: HashMap<i64, SerieRelationType> = relations
        .iter()
        .filter(|relation| linkable.contains(&relation.related_serie_id))
        .map(|relation| (relation.related_serie_id, relation.relation_type))
        .collect();
    let mut changed: Vec<i64> = before.keys().chain(after.keys()).copied().collect();
    changed.sort_unstable();
    changed.dedup();
    changed.retain(|related| before.get(related) != after.get(related));
    let mut given_back = Vec::new();
    for related in changed {
        let (old, new) = (before.get(&related).copied(), after.get(&related).copied());
        set_relation(connection, id, related, new)?;
        let theirs = serie_relations::table
            .find((related, id))
            .select(serie_relations::relation_type)
            .first::<i32>(connection)
            .optional()?
            .map(relation_type_of);
        let wanted = inverse_wanted(old, new, theirs);
        if wanted != theirs {
            set_relation(connection, related, id, wanted)?;
            given_back.push(related);
        }
    }
    Ok(given_back)
}

/// What the related serie is to say of the edited one, whose relation to it went from `old` to `new`, when it says
/// `theirs`. An answer that fits stays; when two would, none is chosen for the editor.
fn inverse_wanted(
    old: Option<SerieRelationType>,
    new: Option<SerieRelationType>,
    theirs: Option<SerieRelationType>,
) -> Option<SerieRelationType> {
    let fits = |relation: Option<SerieRelationType>| {
        theirs.filter(|theirs| relation.is_some_and(|relation| relation.inverses().contains(theirs)))
    };
    match new.map(SerieRelationType::inverses) {
        Some([inverse]) => Some(*inverse),
        Some(_) => fits(new),
        // Only the inverse of what was removed goes: another relation was put there on its own.
        None if fits(old).is_some() => None,
        None => theirs,
    }
}

fn set_relation(
    connection: &mut SqliteConnection,
    id: i64,
    related: i64,
    relation: Option<SerieRelationType>,
) -> QueryResult<()> {
    match relation {
        Some(relation) => diesel::replace_into(serie_relations::table)
            .values((
                serie_relations::serie_id.eq(id),
                serie_relations::related_serie_id.eq(related),
                serie_relations::relation_type.eq(relation as i32),
            ))
            .execute(connection)?,
        None => diesel::delete(serie_relations::table.find((id, related))).execute(connection)?,
    };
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

/// Replaces the relations of a serie, with their inverses on the related series, and nothing else: answering which
/// inverse a main story has cannot overwrite a concurrent edit of the metadata.
#[utoipa::path(
    put,
    path = "/api/series/{id}/relations",
    operation_id = "series_set_relations",
    tag = "series",
    description = "Replaces the relations of a serie, with their inverses on the related series, and nothing else: answering which inverse a main story has cannot overwrite a concurrent edit of the metadata.",
    params(("id" = i64, Path)),
    request_body = Vec<SerieRelationDto>,
    responses((status = 200)),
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
        .change(
            move |connection| -> ApiResult<Vec<i64>> {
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
                    let linked = store_relations(connection, visibility, id, &relations, &linkable)?;
                    diesel::update(series::table.find(id))
                        .set(series::last_modification.eq(Utc::now()))
                        .execute(connection)?;
                    Ok(linked)
                })
            },
            async move |state, linked| {
                tracing::info!("{} set {count} relations on serie {id}", caller.log_name());
                let change = SerieChange::Updated {
                    id,
                    linked,
                    persons: Vec::new(),
                };
                serie_changed(&state, change).await;
                StatusCode::OK
            },
        )
        .await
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
    content::delete(&state, &caller, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation(related_serie_id: i64, relation_type: SerieRelationType) -> SerieRelationDto {
        SerieRelationDto {
            related_serie_id,
            relation_type,
        }
    }

    #[test]
    fn the_other_serie_gets_the_inverse_and_keeps_an_answer_that_fits() {
        use SerieRelationType::{MainStory, Prequel, Sequel, SideStory, SpinOff};
        assert_eq!(inverse_wanted(None, Some(Sequel), None), Some(Prequel));
        assert_eq!(inverse_wanted(Some(Sequel), Some(Prequel), Some(Prequel)), Some(Sequel));
        // A main story has two inverses: the one there stays, none is chosen, one that contradicts it goes.
        assert_eq!(inverse_wanted(None, Some(MainStory), Some(SpinOff)), Some(SpinOff));
        assert_eq!(inverse_wanted(None, Some(MainStory), None), None);
        assert_eq!(inverse_wanted(Some(Sequel), Some(MainStory), Some(Prequel)), None);
        // Removed with what it answers, and only then.
        assert_eq!(inverse_wanted(Some(SideStory), None, Some(MainStory)), None);
        assert_eq!(inverse_wanted(Some(SideStory), None, Some(Sequel)), Some(Sequel));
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
