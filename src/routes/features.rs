use axum::extract::{Path, State};
use axum::routing::{get, put};
use axum::{Json, Router};
use manax_library::ErrorCode;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use serde_json::Value;

use crate::auth::Caller;
use crate::data_folder::{self, DataFile};
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/features", get(list).put(set_many))
        .route("/api/features/{key}", put(set_one))
}

#[utoipa::path(
    get,
    path = "/api/features",
    operation_id = "features_list",
    tag = "features",
    description = "Every feature, on or off.",
    responses((status = 200, body = Vec<Feature>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<Feature>>> {
    caller.require(Permission::ReadFeatures)?;
    Ok(Json(state.features.all()))
}

/// The key is the feature's number or its name. The owner's alone.
#[utoipa::path(
    put,
    path = "/api/features/{key}",
    operation_id = "features_set_one",
    tag = "features",
    description = "The key is the feature's number or its name. The owner's alone, whatever the caller's permissions.",
    params(("key" = i32, Path)),
    request_body = bool,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set_one(
    State(state): State<AppState>,
    caller: Caller,
    Path(key): Path<String>,
    Json(value): Json<bool>,
) -> ApiResult<()> {
    caller.require_owner(&state).await?;
    let key = match key.parse::<i32>() {
        Ok(code) => FeatureType::from_code(code),
        Err(_) => FeatureType::ALL
            .iter()
            .copied()
            .find(|feature| format!("{feature:?}").eq_ignore_ascii_case(&key)),
    }
    .ok_or_else(|| ApiError::bad_request(ErrorCode::InvalidFeatureData))?;
    set(state, caller, vec![Feature { key, value }]).await
}

/// None is changed when a key is no feature. The owner's alone. Read by hand: a number that is no feature is
/// `InvalidFeatureData`, not the framework's unreadable body.
#[utoipa::path(
    put,
    path = "/api/features",
    operation_id = "features_set_many",
    tag = "features",
    description = "None is changed when a key is no feature. The owner's alone, whatever the caller's permissions. Read by hand: a number that is no feature is `InvalidFeatureData`, not the framework's unreadable body.",
    request_body = Vec<serde_json::Value>,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set_many(State(state): State<AppState>, caller: Caller, Json(wanted): Json<Vec<Value>>) -> ApiResult<()> {
    caller.require_owner(&state).await?;
    let mut features = Vec::with_capacity(wanted.len());
    for entry in &wanted {
        let (Some(key), Some(value)) = (
            entry.get("key").and_then(Value::as_i64),
            entry.get("value").and_then(Value::as_bool),
        ) else {
            return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
        };
        let key = i32::try_from(key)
            .ok()
            .and_then(FeatureType::from_code)
            .ok_or_else(|| ApiError::bad_request(ErrorCode::InvalidFeatureData))?;
        features.push(Feature { key, value });
    }
    set(state, caller, features).await
}

async fn set(state: AppState, caller: Caller, wanted: Vec<Feature>) -> ApiResult<()> {
    let work = state.clone();
    state
        .to_the_end(async move {
            let state = work;
            let _open = data_folder::open(&state, DataFile::Features).await?;
            let features = state.features.clone();
            let requested = wanted.clone();
            let changed = match tokio::task::spawn_blocking(move || features.set(&wanted)).await? {
                Ok(changed) => changed,
                Err(error) => {
                    tracing::error!(%error, "cannot write the features");
                    return Err(ApiError::internal());
                }
            };
            for feature in requested {
                tracing::info!(
                    "{} set feature {:?} enabled: {}",
                    caller.log_name(),
                    feature.key,
                    feature.value
                );
            }
            for feature in changed {
                // The pages are told too: what they show depends on the features, whoever the user.
                state.hub.notify(
                    Audience::PermissionAndWeb(Permission::ReadFeatures),
                    Notification::FeatureModified(feature),
                );
                // Off, the pages are gone: their next request is 404, and no socket is kept for them.
                if feature.key == FeatureType::WebUi && !feature.value {
                    state.hub.disconnect_web();
                }
            }
            Ok(())
        })
        .await
}
