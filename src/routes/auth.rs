use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::{TokenRefreshRequestDto, UserDto, UserLoginDto, UserLoginResultDto, UserRole};
use manax_library::logging::LogName;

use crate::auth::tokens::TokenPair;
use crate::auth::{Caller, lockout, password};
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{age_ratings, user_permissions, users};
use crate::state::AppState;

const MAX_USERNAME_LENGTH: usize = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/login", post(login))
        .route("/api/auth/refresh", post(refresh))
        .route("/api/auth/logout", post(logout))
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = users, check_for_backend(diesel::sqlite::Sqlite))]
struct User {
    id: i64,
    username: String,
    password_hash: String,
    role: i32,
    age_rating_id: i64,
    creation: DateTime<Utc>,
    last_login: Option<DateTime<Utc>>,
}

impl User {
    fn into_dto(self) -> UserDto {
        UserDto {
            id: self.id,
            username: self.username,
            role: match self.role {
                3 => UserRole::Owner,
                2 => UserRole::Admin,
                _ => UserRole::User,
            },
            age_rating_id: self.age_rating_id,
            creation: self.creation,
            last_login: self.last_login,
        }
    }
}

/// Signs in. On a server with no user yet, the first sign-in claims it: that user becomes its owner.
async fn login(
    State(state): State<AppState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Json(request): Json<UserLoginDto>,
) -> ApiResult<Json<UserLoginResultDto>> {
    let origin = address.ip().to_string();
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
        return claim(&state, request, address.ip().to_string()).await;
    };

    let stored = user
        .as_ref()
        .map_or(password::DUMMY_HASH, |user| &user.password_hash)
        .to_owned();
    let password = request.password;
    let valid = tokio::task::spawn_blocking(move || password::verify(&password, &stored)).await?;

    let origin = address.ip().to_string();
    let username = request.username;
    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            let mut user = match user {
                Some(user) if valid => user,
                user => {
                    lockout::record(connection, &username, &origin, false)?;
                    let name = match user {
                        Some(user) => LogName::user(user.id, sanitize(&user.username)),
                        None => LogName::typed_user(sanitize(&username)),
                    };
                    tracing::warn!("Failed login attempt for {} from {}", name, LogName::address(&origin));
                    return Err(ApiError::unauthorized(ErrorCode::BadCredentials));
                }
            };
            lockout::record(connection, &username, &origin, true)?;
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

async fn claim(state: &AppState, request: UserLoginDto, origin: String) -> ApiResult<Json<UserLoginResultDto>> {
    let username = request.username.trim().to_owned();
    if username.is_empty() || username.chars().count() > MAX_USERNAME_LENGTH || request.password.is_empty() {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    let password = request.password;
    let hash = tokio::task::spawn_blocking(move || password::hash(&password)).await?;

    let tokens = state.tokens.clone();
    let (tokens, user) = state
        .db
        .run(move |connection| -> ApiResult<(TokenPair, User)> {
            let user = connection.immediate_transaction(|connection| -> ApiResult<User> {
                let users: i64 = users::table.count().get_result(connection)?;
                if users != 0 {
                    tracing::warn!(
                        "{} from {} tried to claim the server, already claimed",
                        LogName::typed_user(sanitize(&username)),
                        LogName::address(&origin)
                    );
                    return Err(ApiError::new(StatusCode::CONFLICT, ErrorCode::ServerAlreadyClaimed));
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
                let permissions: Vec<_> = Permission::ALL
                    .iter()
                    .map(|permission| {
                        (
                            user_permissions::user_id.eq(user.id),
                            user_permissions::permission.eq(*permission as i32),
                        )
                    })
                    .collect();
                diesel::insert_into(user_permissions::table)
                    .values(&permissions)
                    .execute(connection)?;
                Ok(user)
            })?;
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

async fn logout(
    State(state): State<AppState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    caller: Caller,
) -> ApiResult<StatusCode> {
    let tokens = state.tokens.clone();
    let session = caller.token.session_id;
    state
        .db
        .run(move |connection| tokens.sign_out(connection, session).map_err(ApiError::from))
        .await?;
    tracing::info!(
        "User {} logged out from {} (everywhere: false)",
        caller.log_name(),
        LogName::address(address.ip().to_string())
    );
    Ok(StatusCode::NO_CONTENT)
}

fn result(tokens: TokenPair, user: UserDto) -> UserLoginResultDto {
    UserLoginResultDto {
        access_token: tokens.access,
        refresh_token: tokens.refresh,
        user,
    }
}
