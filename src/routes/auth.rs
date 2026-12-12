use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::user::{
    TokenRefreshRequestDto, UserDto, UserLoginDto, UserLoginResultDto, UserPasswordChangeDto, UserRole,
};
use manax_library::logging::LogName;

use crate::address::ClientAddress;
use crate::auth::lockout::AttemptKind;
use crate::auth::permissions;
use crate::auth::tokens::TokenPair;
use crate::auth::{Caller, lockout, password};
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{age_ratings, users};
use crate::state::AppState;

const MAX_USERNAME_LENGTH: usize = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/refresh", post(refresh))
        .route("/api/auth/resume", post(resume))
        .route("/api/auth/claim", get(claimable).post(claim_server))
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/logout-everywhere", post(logout_everywhere))
        .route("/api/me/password", put(change_password))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = users, check_for_backend(diesel::sqlite::Sqlite))]
pub(super) struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: i32,
    pub age_rating_id: i64,
    pub creation: DateTime<Utc>,
    pub last_login: Option<DateTime<Utc>>,
}

impl User {
    pub fn role(&self) -> UserRole {
        role_of(self.role)
    }

    pub fn into_dto(self) -> UserDto {
        UserDto {
            id: self.id,
            username: self.username,
            role: role_of(self.role),
            age_rating_id: self.age_rating_id,
            creation: self.creation,
            last_login: self.last_login,
        }
    }
}

/// A stored role; an unknown number reads as the lowest.
pub(super) fn role_of(code: i32) -> UserRole {
    match code {
        3 => UserRole::Owner,
        2 => UserRole::Admin,
        _ => UserRole::User,
    }
}

/// Signs in. On a server with no user yet, the first sign-in claims it: that user becomes its owner.
async fn login(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    Json(request): Json<UserLoginDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    let origin = address.to_string();
    let username = request.username.clone();
    let found = state
        .db
        .run(move |connection| -> ApiResult<Option<Option<User>>> {
            let users: i64 = users::table.count().get_result(connection)?;
            if users == 0 {
                return Ok(None);
            }
            if let Some(wait) = lockout::check(connection, &username, &origin)? {
                tracing::warn!(
                    "{} from {} refused: locked out for {}s",
                    LogName::typed_user(sanitize(&username)),
                    LogName::address(&origin),
                    wait.as_secs()
                );
                return Err(
                    ApiError::new(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts).retry_after(wait),
                );
            }
            let user = users::table
                .filter(users::username.eq(&username))
                .select(User::as_select())
                .first(connection)
                .optional()?;
            Ok(Some(user))
        })
        .await?;
    let Some(user) = found else {
        return claim(&state, request, address.to_string()).await;
    };

    let stored = user
        .as_ref()
        .map_or(password::DUMMY_HASH, |user| &user.password_hash)
        .to_owned();
    let password = request.password;
    let valid = tokio::task::spawn_blocking(move || password::verify(&password, &stored)).await?;

    let origin = address.to_string();
    let username = request.username;
    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            let mut user = match user {
                Some(user) if valid => user,
                user => {
                    lockout::record(connection, AttemptKind::Login, &username, &origin, false)?;
                    let name = match user {
                        Some(user) => LogName::user(user.id, sanitize(&user.username)),
                        None => LogName::typed_user(sanitize(&username)),
                    };
                    tracing::warn!("Failed login attempt for {} from {}", name, LogName::address(&origin));
                    return Err(ApiError::unauthorized(ErrorCode::BadCredentials));
                }
            };
            lockout::record(connection, AttemptKind::Login, &username, &origin, true)?;
            let now = Utc::now();
            diesel::update(users::table.find(user.id))
                .set(users::last_login.eq(now))
                .execute(connection)?;
            user.last_login = Some(now);
            tracing::info!(
                "User {} logged in successfully from {}",
                LogName::user(user.id, sanitize(&user.username)),
                LogName::address(&origin)
            );
            Ok((tokens.sign_in(connection, user.id)?, user))
        })
        .await?;
    Ok(Json(result(tokens, user.into_dto())))
}

/// Whether the server has no user yet, so can be claimed. Not in the C# server.
async fn claimable(State(state): State<AppState>) -> ApiResult<Json<bool>> {
    let users = state
        .db
        .run(|connection| -> ApiResult<i64> { Ok(users::table.count().get_result(connection)?) })
        .await?;
    Ok(Json(users == 0))
}

/// Makes the first user, the owner, of a server with no user yet.
async fn claim_server(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    Json(request): Json<UserLoginDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    claim(&state, request, address.to_string()).await
}

async fn claim(state: &AppState, request: UserLoginDto, origin: String) -> ApiResult<Json<UserLoginResultDto>> {
    if !password::is_valid(&request.password) {
        return Err(ApiError::bad_request(ErrorCode::InvalidPassword));
    }
    let username = request.username.trim().to_owned();
    if username.is_empty() || username.chars().count() > MAX_USERNAME_LENGTH {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    let password = request.password;
    let hash = tokio::task::spawn_blocking(move || password::hash(&password)).await?;

    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            // None when the server is already claimed.
            let user = connection.immediate_transaction(|connection| -> ApiResult<Option<User>> {
                let users: i64 = users::table.count().get_result(connection)?;
                if users != 0 {
                    return Ok(None);
                }
                let rating: i64 = age_ratings::table
                    .order(age_ratings::value.desc())
                    .select(age_ratings::id)
                    .first(connection)?;
                let now = Utc::now();
                let user = diesel::insert_into(users::table)
                    .values((
                        users::username.eq(&username),
                        users::password_hash.eq(&hash),
                        users::role.eq(UserRole::Owner as i32),
                        users::creation.eq(now),
                        users::last_login.eq(now),
                        users::age_rating_id.eq(rating),
                    ))
                    .returning(User::as_returning())
                    .get_result(connection)?;
                permissions::set(connection, user.id, &permissions::defaults(UserRole::Owner))?;
                lockout::record(connection, AttemptKind::Claim, &username, &origin, true)?;
                Ok(Some(user))
            })?;
            let Some(user) = user else {
                lockout::record(connection, AttemptKind::Claim, &username, &origin, false)?;
                tracing::warn!(
                    "{} from {} tried to claim the server, already claimed",
                    LogName::typed_user(sanitize(&username)),
                    LogName::address(&origin)
                );
                return Err(ApiError::new(StatusCode::FORBIDDEN, ErrorCode::ServerAlreadyClaimed));
            };
            tracing::info!(
                "Server claimed by {} from {}",
                LogName::user(user.id, sanitize(&user.username)),
                LogName::address(&origin)
            );
            Ok((tokens.sign_in(connection, user.id)?, user))
        })
        .await?;
    Ok(Json(result(tokens, user.into_dto())))
}

async fn refresh(
    State(state): State<AppState>,
    Json(request): Json<TokenRefreshRequestDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            let refused = || ApiError::unauthorized(ErrorCode::InvalidToken);
            let tokens = tokens
                .refresh(connection, &request.refresh_token)?
                .ok_or_else(refused)?;
            let user = users::table
                .find(tokens.user_id)
                .select(User::as_select())
                .first(connection)
                .optional()?
                .ok_or_else(refused)?;
            Ok((tokens, user))
        })
        .await?;
    Ok(Json(result(tokens, user.into_dto())))
}

/// A refresh by a client restoring a remembered session on start-up: unlike the refreshes keeping a session going, it
/// counts as signing in.
async fn resume(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    Json(request): Json<TokenRefreshRequestDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    let origin = address.to_string();
    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            let refused = || ApiError::unauthorized(ErrorCode::InvalidToken);
            let tokens = tokens
                .refresh(connection, &request.refresh_token)?
                .ok_or_else(refused)?;
            let mut user = users::table
                .find(tokens.user_id)
                .select(User::as_select())
                .first(connection)
                .optional()?
                .ok_or_else(refused)?;
            let now = Utc::now();
            diesel::update(users::table.find(user.id))
                .set(users::last_login.eq(now))
                .execute(connection)?;
            user.last_login = Some(now);
            lockout::record(connection, AttemptKind::Resume, &user.username, &origin, true)?;
            tracing::info!(
                "User {} resumed a remembered session from {}",
                LogName::user(user.id, sanitize(&user.username)),
                LogName::address(&origin)
            );
            Ok((tokens, user))
        })
        .await?;
    Ok(Json(result(tokens, user.into_dto())))
}

/// Ends this session only: the other devices of the user keep theirs.
async fn logout(state: State<AppState>, address: ClientAddress, caller: Caller) -> ApiResult<StatusCode> {
    sign_out(state, address, caller, false).await
}

/// For a device in the wrong hands: none of the sessions of the user survives.
async fn logout_everywhere(state: State<AppState>, address: ClientAddress, caller: Caller) -> ApiResult<StatusCode> {
    sign_out(state, address, caller, true).await
}

async fn sign_out(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    caller: Caller,
    everywhere: bool,
) -> ApiResult<StatusCode> {
    let origin = address.to_string();
    let tokens = state.tokens.clone();
    let token = caller.token.clone();
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            let kind = if everywhere {
                tokens.sign_out_user(connection, token.user_id)?;
                AttemptKind::LogoutEverywhere
            } else {
                tokens.sign_out(connection, token.session_id)?;
                AttemptKind::Logout
            };
            lockout::record(connection, kind, &token.username, &origin, true)?;
            Ok(())
        })
        .await?;
    if everywhere {
        state.hub.disconnect_user(caller.user_id());
    } else {
        state.hub.disconnect_session(caller.token.session_id);
    }
    tracing::info!(
        "User {} logged out from {} (everywhere: {everywhere})",
        caller.log_name(),
        LogName::address(address.to_string())
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Needs the current password, and counts as a sign-in attempt for the lockout, so a stolen access token cannot be
/// used to guess it. Every session of the user ends; the caller goes on with the new pair answered.
async fn change_password(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    caller: Caller,
    Json(request): Json<UserPasswordChangeDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    let origin = address.to_string();
    let user_id = caller.user_id();
    let user = state
        .db
        .run(move |connection| -> ApiResult<User> {
            let user = users::table
                .find(user_id)
                .select(User::as_select())
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::unauthorized(ErrorCode::TokenRequired))?;
            if let Some(wait) = lockout::check(connection, &user.username, &origin)? {
                tracing::warn!(
                    "{} from {} refused: locked out for {}s",
                    LogName::user(user.id, sanitize(&user.username)),
                    LogName::address(&origin),
                    wait.as_secs()
                );
                return Err(
                    ApiError::new(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts).retry_after(wait),
                );
            }
            Ok(user)
        })
        .await?;

    let stored = user.password_hash.clone();
    let current = request.current_password;
    let valid = tokio::task::spawn_blocking(move || password::verify(&current, &stored)).await?;
    if !valid {
        let origin = address.to_string();
        let username = user.username.clone();
        state
            .db
            .run(move |connection| {
                lockout::record(connection, AttemptKind::PasswordChange, &username, &origin, false)
                    .map_err(ApiError::from)
            })
            .await?;
        tracing::warn!(
            "Wrong current password given by {} from {}",
            LogName::user(user.id, sanitize(&user.username)),
            LogName::address(address.to_string())
        );
        return Err(ApiError::unauthorized(ErrorCode::BadCredentials));
    }
    if !password::is_valid(&request.new_password) {
        return Err(ApiError::bad_request(ErrorCode::InvalidPassword));
    }
    let new_password = request.new_password;
    let hash = tokio::task::spawn_blocking(move || password::hash(&new_password)).await?;

    let origin = address.to_string();
    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            diesel::update(users::table.find(user.id))
                .set(users::password_hash.eq(&hash))
                .execute(connection)?;
            lockout::record(connection, AttemptKind::PasswordChange, &user.username, &origin, true)?;
            tokens.sign_out_user(connection, user.id)?;
            Ok((tokens.sign_in(connection, user.id)?, user))
        })
        .await?;
    state.hub.disconnect_user(user.id);
    tracing::info!(
        "User {} changed their password from {}",
        LogName::user(user.id, sanitize(&user.username)),
        LogName::address(address.to_string())
    );
    Ok(Json(result(tokens, user.into_dto())))
}

fn result(tokens: TokenPair, user: UserDto) -> UserLoginResultDto {
    UserLoginResultDto {
        access_token: tokens.access,
        refresh_token: tokens.refresh,
        user,
    }
}
