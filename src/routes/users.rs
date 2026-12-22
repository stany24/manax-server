//! The users and their permissions. A caller manages only the users of a role below theirs, never themselves, and
//! hands out only what they have: the permissions they hold and age ratings up to their own (the owner anything).

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::{UserCreateDto, UserDto, UserRole, UserUpdateDto};
use manax_library::logging::LogName;
use manax_library::notification::Notification;
use manax_library::password as rule;

use super::limits;
use crate::auth::grantor::Grantor;
use crate::auth::user::{User, role_of};
use crate::auth::{Caller, is_username_too_long, permissions};
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::logging::sanitize;
use crate::schema::users;
use crate::state::AppState;

const MAX_PASSWORD_LENGTH: usize = 128;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/users", get(user_ids).post(create))
        .route("/api/users/{id}", get(user).put(update).delete(delete))
        .route("/api/users/{id}/password-reset", post(reset_password))
        .route(
            "/api/users/{id}/permissions",
            get(user_permissions).put(set_permissions),
        )
        .route("/api/me/permissions", get(my_permissions))
}

/// Whether the caller may manage a user of the role `current`, giving them the role `future`: only one below theirs,
/// and never themselves. `target` is None for a user being created.
fn can_manage(
    connection: &mut SqliteConnection,
    caller: i64,
    target: Option<i64>,
    current: UserRole,
    future: UserRole,
) -> QueryResult<bool> {
    if target == Some(caller) {
        return Ok(false);
    }
    let role: Option<i32> = users::table
        .find(caller)
        .select(users::role)
        .first(connection)
        .optional()?;
    Ok(role.map(role_of).is_some_and(|role| role > current && role > future))
}

fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<User> {
    users::table
        .find(id)
        .select(User::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::UserDoesNotExist))
}

fn valid_username(username: &str) -> ApiResult<()> {
    if username.trim().is_empty() || is_username_too_long(username) {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    Ok(())
}

fn username_taken(connection: &mut SqliteConnection, username: &str, other_than: Option<i64>) -> ApiResult<()> {
    let taken: i64 = users::table
        .filter(users::username.eq(username))
        .filter(users::id.ne(other_than.unwrap_or(0)))
        .count()
        .get_result(connection)?;
    if taken > 0 {
        return Err(ApiError::new(StatusCode::CONFLICT, ErrorCode::UserAlreadyExists));
    }
    Ok(())
}

fn refused_role() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf)
}

#[utoipa::path(
    get,
    path = "/api/users",
    operation_id = "users_user_ids",
    tag = "users",
    description = "The ids of every user.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
async fn user_ids(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<i64>>> {
    caller.require(Permission::ReadUsers)?;
    let ids = state
        .db
        .run(|connection| {
            users::table
                .order(users::id)
                .select(users::id)
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    Ok(Json(ids))
}

#[utoipa::path(
    get,
    path = "/api/users/{id}",
    operation_id = "users_user",
    tag = "users",
    description = "404 for an unknown user.",
    params(("id" = i64, Path)),
    responses((status = 200, body = UserDto)),
    security(("bearer" = [])),
)]
async fn user(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Json<UserDto>> {
    caller.require(Permission::ReadUsers)?;
    let user = state.db.run(move |connection| find(connection, id)).await?;
    Ok(Json(user.into_dto()))
}

/// Answers the id of the new user, who gets the default permissions of their role that the caller holds. 403 for an
/// age rating above the caller's own; while the feature is off, the highest the caller may give.
#[utoipa::path(
    post,
    path = "/api/users",
    operation_id = "users_create",
    tag = "users",
    description = "Answers the id of the new user, who gets the default permissions of their role that the caller holds (all of them when the caller is the owner). 403 for an age rating above the caller's own; while the feature is off, the user gets the highest the caller may give.",
    request_body = UserCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<UserCreateDto>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::WriteUsers)?;
    valid_username(&request.username)?;
    if request.password.chars().count() > MAX_PASSWORD_LENGTH {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    if !rule::is_valid(&request.password, &limits::current_rules(&state)) {
        return Err(ApiError::bad_request(ErrorCode::InvalidPassword));
    }
    let password = request.password;
    let hash = state.passwords.hash(password).await?;

    let ratings_on = state.features.is_enabled(FeatureType::AgeRating);
    let caller_id = caller.user_id();
    let (role, username, rating) = (request.role, request.username, request.age_rating_id);
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<User> {
                    if !can_manage(connection, caller_id, None, role, role)? {
                        return Err(refused_role());
                    }
                    username_taken(connection, &username, None)?;
                    let grantor = Grantor::of(connection, caller_id)?;
                    let rating = if ratings_on {
                        grantor.may_give(connection, rating)?;
                        rating
                    } else {
                        grantor.highest(connection)?
                    };
                    let user = diesel::insert_into(users::table)
                        .values((
                            users::username.eq(&username),
                            users::password_hash.eq(&hash),
                            users::role.eq(role as i32),
                            users::creation.eq(Utc::now()),
                            users::age_rating_id.eq(rating),
                        ))
                        .returning(User::as_returning())
                        .get_result(connection)?;
                    let granted: Vec<Permission> = permissions::defaults(role)
                        .into_iter()
                        .filter(|permission| grantor.holds(*permission))
                        .collect();
                    permissions::set(connection, user.id, &granted)?;
                    Ok(user)
                })
            },
            async move |state, user| {
                let id = user.id;
                tracing::info!(
                    "{} created user {id} ({}) as {:?}",
                    caller.log_name(),
                    LogName::user(id, sanitize(&user.username)),
                    user.role()
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadUsers),
                    Notification::UserCreated(user.into_dto()),
                );
                (
                    StatusCode::CREATED,
                    [(header::LOCATION, format!("/api/users/{id}"))],
                    Json(id),
                )
            },
        )
        .await
}

/// The username, role and, while the age rating feature is on, age rating. A new age rating drops the user's access
/// tokens; one above the caller's own is 403.
#[utoipa::path(
    put,
    path = "/api/users/{id}",
    operation_id = "users_update",
    tag = "users",
    description = "The username, role and, while the age rating feature is on, age rating. A new age rating drops the user's access tokens; one above the caller's own is 403, the owner aside.",
    params(("id" = i64, Path)),
    request_body = UserUpdateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(request): Json<UserUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WriteUsers)?;
    valid_username(&request.username)?;
    let ratings_on = state.features.is_enabled(FeatureType::AgeRating);
    let caller_id = caller.user_id();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<(User, bool)> {
                    let mut user = find(connection, id)?;
                    if !can_manage(connection, caller_id, Some(id), user.role(), request.role)? {
                        return Err(refused_role());
                    }
                    username_taken(connection, &request.username, Some(id))?;
                    let mut rating_changed = false;
                    if let Some(rating) = request.age_rating_id.filter(|_| ratings_on) {
                        rating_changed = rating != user.age_rating_id;
                        // A rating kept as it is was given by someone else: not the caller's to check.
                        if rating_changed {
                            Grantor::of(connection, caller_id)?.may_give(connection, rating)?;
                        }
                        user.age_rating_id = rating;
                    }
                    user.username = request.username;
                    user.role = request.role as i32;
                    diesel::update(users::table.find(id))
                        .set((
                            users::username.eq(&user.username),
                            users::role.eq(user.role),
                            users::age_rating_id.eq(user.age_rating_id),
                        ))
                        .execute(connection)?;
                    Ok((user, rating_changed))
                })
            },
            async move |state, (user, rating_changed)| {
                if rating_changed {
                    state.tokens.revoke_access(id);
                }
                tracing::info!(
                    "{} updated user {id} ({}): role {:?}, age rating {}",
                    caller.log_name(),
                    LogName::user(id, sanitize(&user.username)),
                    user.role(),
                    user.age_rating_id
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadUsers),
                    Notification::UserUpdated(user.into_dto()),
                );
                StatusCode::OK
            },
        )
        .await
}

/// Answers the new password, generated, as plain text. Every session of the user ends.
#[utoipa::path(
    post,
    path = "/api/users/{id}/password-reset",
    operation_id = "users_reset_password",
    tag = "users",
    description = "Answers the new password, generated, as plain text. Every session of the user ends.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn reset_password(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    caller.require(Permission::ResetPasswords)?;
    let caller_id = caller.user_id();
    let user = state
        .db
        .run(move |connection| -> ApiResult<User> {
            let user = find(connection, id)?;
            if !can_manage(connection, caller_id, Some(id), user.role(), user.role())? {
                return Err(refused_role());
            }
            Ok(user)
        })
        .await?;

    let generated = rule::generate(&limits::current_rules(&state));
    let new_password = generated.clone();
    let hash = state.passwords.hash(new_password).await?;
    let tokens = state.tokens.clone();
    state
        .change(
            move |connection| -> ApiResult<()> {
                diesel::update(users::table.find(id))
                    .set(users::password_hash.eq(&hash))
                    .execute(connection)?;
                tokens.sign_out_user(connection, id)?;
                Ok(())
            },
            async move |state, ()| {
                state.hub.disconnect_user(id);
                tracing::info!(
                    "{} reset the password of user {id} ({})",
                    caller.log_name(),
                    LogName::user(id, sanitize(&user.username))
                );
                ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], generated)
            },
        )
        .await
}

#[utoipa::path(
    delete,
    path = "/api/users/{id}",
    operation_id = "users_delete",
    tag = "users",
    description = "Their sessions end. 403 for the caller's own account, or a user of a role they do not manage.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeleteUsers)?;
    let caller_id = caller.user_id();
    let tokens = state.tokens.clone();
    state
        .change(
            move |connection| -> ApiResult<User> {
                let user = find(connection, id)?;
                if id == caller_id {
                    return Err(ApiError::new(StatusCode::FORBIDDEN, ErrorCode::CannotDeleteSelf));
                }
                if !can_manage(connection, caller_id, Some(id), user.role(), user.role())? {
                    return Err(refused_role());
                }
                tokens.sign_out_user(connection, id)?;
                diesel::delete(users::table.find(id)).execute(connection)?;
                Ok(user)
            },
            async move |state, user| {
                state.hub.disconnect_user(id);
                tracing::info!(
                    "{} deleted user {id} ({})",
                    caller.log_name(),
                    LogName::user(id, sanitize(&user.username))
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadUsers),
                    Notification::UserDeleted(id),
                );
                StatusCode::NO_CONTENT
            },
        )
        .await
}

#[utoipa::path(
    get,
    path = "/api/users/{id}/permissions",
    operation_id = "users_user_permissions",
    tag = "users",
    description = "404 for an unknown user.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<Permission>)),
    security(("bearer" = [])),
)]
async fn user_permissions(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Permission>>> {
    caller.require(Permission::ReadPermissions)?;
    let permissions = state
        .db
        .run(move |connection| -> ApiResult<_> {
            find(connection, id)?;
            Ok(permissions::of(connection, id)?)
        })
        .await?;
    Ok(Json(permissions))
}

#[utoipa::path(
    get,
    path = "/api/me/permissions",
    operation_id = "users_my_permissions",
    tag = "users",
    description = "The caller's own permissions.",
    responses((status = 200, body = Vec<Permission>)),
    security(("bearer" = [])),
)]
async fn my_permissions(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<Permission>>> {
    let id = caller.user_id();
    let permissions = state
        .db
        .run(move |connection| permissions::of(connection, id).map_err(ApiError::from))
        .await?;
    Ok(Json(permissions))
}

/// Replaces the permissions of a user of a role below the caller's, never the caller's own. `WritePermissions` is
/// never given this way, and a permission the caller does not hold is added by the owner alone (403). The user's
/// access tokens are dropped, so their next request refreshes them with the new permissions.
#[utoipa::path(
    put,
    path = "/api/users/{id}/permissions",
    operation_id = "users_set_permissions",
    tag = "users",
    description = "Replaces the permissions of a user. `WritePermissions` is never given this way, and a permission the caller does not hold is added by the owner alone (403); one the user has already may be kept or removed. The user's access tokens are dropped, so their next request refreshes them with the new permissions.",
    params(("id" = i64, Path)),
    request_body = Vec<i32>,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set_permissions(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(codes): Json<Vec<i32>>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WritePermissions)?;
    let caller_id = caller.user_id();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Vec<Permission>> {
                    let user = find(connection, id)?;
                    if !can_manage(connection, caller_id, Some(id), user.role(), user.role())? {
                        return Err(refused_role());
                    }
                    // Checked after the user: a number that is no permission would never match.
                    // The retired save point codes are dropped, not refused.
                    let permissions = codes
                        .into_iter()
                        .filter(|code| !Permission::RETIRED.contains(code))
                        .map(Permission::from_code)
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| ApiError::bad_request(ErrorCode::InvalidPermissionData))?;
                    let permissions: Vec<_> = permissions
                        .into_iter()
                        .filter(|permission| *permission != Permission::WritePermissions)
                        .collect();
                    // Only what the caller holds is added; what the user has already stays theirs to keep or lose.
                    let grantor = Grantor::of(connection, caller_id)?;
                    let current = permissions::of(connection, id)?;
                    if permissions
                        .iter()
                        .any(|permission| !current.contains(permission) && !grantor.holds(*permission))
                    {
                        return Err(ApiError::forbidden());
                    }
                    permissions::set(connection, id, &permissions)?;
                    Ok(permissions)
                })
            },
            async move |state, mut permissions| {
                state.tokens.revoke_access(id);
                permissions.sort();
                permissions.dedup();
                tracing::info!(
                    "{} set the permissions of user {id}: {}",
                    caller.log_name(),
                    permissions
                        .iter()
                        .map(|permission| format!("{permission:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                state
                    .hub
                    .notify(Audience::User(id), Notification::PermissionModified(permissions));
                StatusCode::OK
            },
        )
        .await
}
