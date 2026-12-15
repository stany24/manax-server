//! Source plugins (`api/source-plugins`) and the source entry each serie was matched to with them. The owner's alone:
//! the clients run the plugins, the server only keeps them. A plugin is stored as the library reads it, once checked.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, put};
use axum::{Json, Router};
use diesel::prelude::*;
use diesel::result::{DatabaseErrorKind, Error as DieselError};
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::source::{SerieSourceLinkDto, SourceDefinition, SourcePluginDto};

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::schema::{serie_sources, source_plugins};
use crate::state::AppState;
use crate::visibility::visible_serie_ids;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/source-plugins", get(list).post(create))
        .route("/api/source-plugins/{id}", put(update).delete(remove))
        .route("/api/source-plugins/{id}/links", get(links).put(set_link))
        .route("/api/source-plugins/{id}/links/{serie_id}", delete(remove_link))
}

/// A plugin as stored: its definition, normalized.
fn stored(definition: &SourceDefinition) -> ApiResult<String> {
    definition
        .check()
        .map_err(|_| ApiError::bad_request(ErrorCode::InvalidSourcePluginData))?;
    serde_json::to_string(definition).map_err(|_| ApiError::bad_request(ErrorCode::InvalidSourcePluginData))
}

/// A key taken by another plugin.
fn duplicate(error: DieselError) -> ApiError {
    match error {
        DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, _) => {
            ApiError::conflict(ErrorCode::SourcePluginAlreadyExists)
        }
        error => error.into(),
    }
}

fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<()> {
    let found = diesel::select(diesel::dsl::exists(source_plugins::table.find(id))).get_result::<bool>(connection)?;
    if found {
        Ok(())
    } else {
        Err(ApiError::not_found(ErrorCode::SourcePluginDoesNotExist))
    }
}

/// The plugins by id. One the library no longer reads is left out, logged.
#[utoipa::path(
    get,
    path = "/api/source-plugins",
    operation_id = "source_plugins_list",
    tag = "source_plugins",
    description = "The source plugins by id. Owner only.",
    responses((status = 200, body = Vec<SourcePluginDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<SourcePluginDto>>> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let rows: Vec<(i64, String)> = state
        .db
        .run(|connection| -> ApiResult<_> {
            Ok(source_plugins::table
                .order(source_plugins::id)
                .select((source_plugins::id, source_plugins::definition))
                .load(connection)?)
        })
        .await?;
    let plugins = rows
        .into_iter()
        .filter_map(|(id, text)| match serde_json::from_str(&text) {
            Ok(definition) => Some(SourcePluginDto { id, definition }),
            Err(error) => {
                tracing::warn!(%error, "source plugin {id} cannot be read");
                None
            }
        })
        .collect();
    Ok(Json(plugins))
}

/// Returns the id of the new plugin. 400 for one that does not check, 409 when its key is taken.
#[utoipa::path(
    post,
    path = "/api/source-plugins",
    operation_id = "source_plugins_create",
    tag = "source_plugins",
    description = "Returns the id of the new plugin. 400 for one that does not check, 409 when its key is taken. Owner only.",
    request_body = SourceDefinition,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(definition): Json<SourceDefinition>,
) -> ApiResult<impl IntoResponse> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let text = stored(&definition)?;
    let id = state
        .db
        .run(move |connection| -> ApiResult<i64> {
            diesel::insert_into(source_plugins::table)
                .values((
                    source_plugins::key.eq(&definition.key),
                    source_plugins::definition.eq(text),
                ))
                .returning(source_plugins::id)
                .get_result(connection)
                .map_err(duplicate)
        })
        .await?;
    tracing::info!("{} added source plugin {id}", caller.log_name());
    Ok((StatusCode::CREATED, Json(id)))
}

/// Replaces the plugin; its matches stay. 404, 400 for one that does not check, 409 when its key is taken.
#[utoipa::path(
    put,
    path = "/api/source-plugins/{id}",
    operation_id = "source_plugins_update",
    tag = "source_plugins",
    description = "Replaces the plugin; its matches stay. 404, 400 for one that does not check, 409 when its key is taken. Owner only.",
    params(("id" = i64, Path)),
    request_body = SourceDefinition,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(definition): Json<SourceDefinition>,
) -> ApiResult<StatusCode> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let text = stored(&definition)?;
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, id)?;
                diesel::update(source_plugins::table.find(id))
                    .set((
                        source_plugins::key.eq(&definition.key),
                        source_plugins::definition.eq(text),
                    ))
                    .execute(connection)
                    .map_err(duplicate)?;
                Ok(())
            })
        })
        .await?;
    tracing::info!("{} replaced source plugin {id}", caller.log_name());
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the plugin with its matches. 404.
#[utoipa::path(
    delete,
    path = "/api/source-plugins/{id}",
    operation_id = "source_plugins_delete",
    tag = "source_plugins",
    description = "Deletes the plugin with its matches. Owner only.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let deleted = state
        .db
        .run(move |connection| -> ApiResult<usize> {
            Ok(diesel::delete(source_plugins::table.find(id)).execute(connection)?)
        })
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found(ErrorCode::SourcePluginDoesNotExist));
    }
    tracing::info!("{} deleted source plugin {id}", caller.log_name());
    Ok(StatusCode::NO_CONTENT)
}

/// The matches of the plugin, by serie, hidden series left out. 404.
#[utoipa::path(
    get,
    path = "/api/source-plugins/{id}/links",
    operation_id = "source_plugins_links",
    tag = "source_plugins",
    description = "The source entry of each serie matched with the plugin, hidden series left out. Owner only.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<SerieSourceLinkDto>)),
    security(("bearer" = [])),
)]
async fn links(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<SerieSourceLinkDto>>> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let visibility = caller.visibility;
    let links = state
        .db
        .run(move |connection| -> ApiResult<Vec<SerieSourceLinkDto>> {
            find(connection, id)?;
            let rows: Vec<(i64, String)> = serie_sources::table
                .filter(serie_sources::source_plugin_id.eq(id))
                .filter(serie_sources::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(serie_sources::serie_id)
                .select((serie_sources::serie_id, serie_sources::external_id))
                .load(connection)?;
            Ok(rows
                .into_iter()
                .map(|(serie_id, external_id)| SerieSourceLinkDto { serie_id, external_id })
                .collect())
        })
        .await?;
    Ok(Json(links))
}

/// Matches the serie to the entry, replacing its match. 404 for the plugin or a hidden serie, 400 for a blank or too
/// long id.
#[utoipa::path(
    put,
    path = "/api/source-plugins/{id}/links",
    operation_id = "source_plugins_set_link",
    tag = "source_plugins",
    description = "Matches the serie to the entry, replacing its match. 404 for the plugin or a hidden serie, 400 for a blank or too long id. Owner only.",
    params(("id" = i64, Path)),
    request_body = SerieSourceLinkDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn set_link(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(link): Json<SerieSourceLinkDto>,
) -> ApiResult<StatusCode> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    let visibility = caller.visibility;
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, id)?;
                let visible = diesel::select(diesel::dsl::exists(
                    visible_serie_ids(visibility).filter(crate::schema::series::id.eq(link.serie_id)),
                ))
                .get_result::<bool>(connection)?;
                if !visible {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                if !link.is_valid() {
                    return Err(ApiError::bad_request(ErrorCode::InvalidSerieSourceLinkData));
                }
                diesel::replace_into(serie_sources::table)
                    .values((
                        serie_sources::source_plugin_id.eq(id),
                        serie_sources::serie_id.eq(link.serie_id),
                        serie_sources::external_id.eq(link.external_id.trim()),
                    ))
                    .execute(connection)?;
                Ok(())
            })
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Forgets the match of the serie; nothing happens without one. 404 for the plugin.
#[utoipa::path(
    delete,
    path = "/api/source-plugins/{id}/links/{serie_id}",
    operation_id = "source_plugins_remove_link",
    tag = "source_plugins",
    description = "Forgets the match of the serie; nothing happens without one. Owner only.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn remove_link(
    State(state): State<AppState>,
    caller: Caller,
    Path((id, serie_id)): Path<(i64, i64)>,
) -> ApiResult<StatusCode> {
    caller.require_owner(&state).await?;
    state.features.require(FeatureType::SourcePlugins)?;
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            find(connection, id)?;
            diesel::delete(
                serie_sources::table
                    .filter(serie_sources::source_plugin_id.eq(id))
                    .filter(serie_sources::serie_id.eq(serie_id)),
            )
            .execute(connection)?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
