//! Sign-in and sign-out. The password goes through [`Guess`] as every typed password does (lockout, the `Login`
//! attempt, Argon2 within `state.passwords`), and opens a web session instead of a pair of tokens.

use axum::Form;
use axum::extract::{Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::logging::LogName;
use serde::Deserialize;

use super::WebError;
use super::request::{COOKIE_NAME, Ctx, session_cookie};
use super::session::{self, WebUser, safe_next};
use crate::address::ClientAddress;
use crate::auth::guess::{Guess, Target, Way};
use crate::auth::lockout::{self, AttemptKind};
use crate::auth::tokens::WebSignIn;
use crate::auth::{MAX_USERNAME_LENGTH, is_username_too_long};
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::routes::auth::{User, still_current};
use crate::schema::users;
use crate::state::AppState;
use askama::Template;

use super::lang::Lang;

#[derive(Template)]
#[template(path = "login.html")]
struct Login<'a> {
    lang: Lang,
    next: &'a str,
    error: Option<&'static str>,
    claimable: bool,
}

/// Why a sign-in is refused.
#[derive(Clone, Copy)]
enum Problem {
    WrongPassword,
    LockedOut,
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    next: String,
}

/// The sign-in page, or the notice that stands in for its form while the server has no user: the first sign-in of
/// such a server claims it, which the web UI must never do.
pub async fn page(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> Result<Response, WebError> {
    let next = query.next.as_deref().and_then(safe_next).unwrap_or_default();
    if let Some(token) = session_cookie(&headers)
        && session::find(&state, &token).await?.is_some()
    {
        return Ok(redirect(if next.is_empty() { "/web" } else { next }, None));
    }
    let claimable = claimable(&state).await?;
    Ok(form(&ctx, StatusCode::OK, next, None, claimable))
}

fn form(ctx: &Ctx, status: StatusCode, next: &str, problem: Option<Problem>, claimable: bool) -> Response {
    let lang = ctx.lang;
    let mut response = super::html(
        ctx,
        None,
        lang.t("Sign in"),
        &Login {
            lang,
            next,
            error: problem.map(|problem| match problem {
                Problem::WrongPassword => lang.t("Wrong username or password."),
                Problem::LockedOut => lang.t("Too many attempts. Try again later."),
            }),
            claimable,
        },
    );
    if response.status() == StatusCode::OK {
        *response.status_mut() = status;
    }
    response
}

async fn claimable(state: &AppState) -> ApiResult<bool> {
    state
        .db
        .run(|connection| -> ApiResult<bool> { Ok(users::table.count().get_result::<i64>(connection)? == 0) })
        .await
}

/// What the first step of a sign-in found.
enum Begun {
    /// No user yet: the web UI does not claim a server.
    Claimable,
    /// A name no user can have, refused without a trace.
    TooLong,
    Guess(Box<Guess>, Option<User>),
}

pub async fn sign_in(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    ctx: Ctx,
    Form(request): Form<LoginForm>,
) -> Result<Response, WebError> {
    let origin = address.to_string();
    let next = safe_next(&request.next).unwrap_or_default().to_owned();
    let refused = |error: ApiError| refusal(&ctx, &next, error);

    let username = request.username.clone();
    let begun = state
        .db
        .run({
            let origin = origin.clone();
            move |connection| -> ApiResult<Begun> {
                if users::table.count().get_result::<i64>(connection)? == 0 {
                    return Ok(Begun::Claimable);
                }
                if is_username_too_long(&username) {
                    tracing::warn!(
                        "Failed login attempt for a username over {MAX_USERNAME_LENGTH} characters from {} to the web UI",
                        LogName::address(&origin)
                    );
                    return Ok(Begun::TooLong);
                }
                let user = users::table
                    .filter(users::username.eq(&username))
                    .select(User::as_select())
                    .first(connection)
                    .optional()?;
                let target = user.as_ref().map(|user| Target {
                    id: user.id,
                    password_hash: user.password_hash.clone(),
                });
                let guess = Guess::begin(connection, Way::Login, &username, &origin, target)?;
                Ok(Begun::Guess(Box::new(guess), user))
            }
        })
        .await?;
    let (guess, user) = match begun {
        Begun::Claimable => return Ok(form(&ctx, StatusCode::FORBIDDEN, &next, None, true)),
        Begun::TooLong => return refused(ApiError::unauthorized(manax_library::ErrorCode::BadCredentials)),
        Begun::Guess(guess, user) => (guess, user),
    };
    let right = match guess.verify(&state.passwords, request.password).await {
        Ok(right) => right,
        Err(error) => return refused(error),
    };
    // Only the password of a user is right.
    let Some(user) = user else {
        return refused(ApiError::unauthorized(manax_library::ErrorCode::BadCredentials));
    };

    let tokens = state.tokens.clone();
    let signed_in = state
        .db
        .run(move |connection| -> ApiResult<(WebSignIn, User)> {
            let opened = connection.immediate_transaction(|connection| -> ApiResult<WebSignIn> {
                still_current(connection, &user)?;
                right.settle(connection)?;
                diesel::update(users::table.find(user.id))
                    .set(users::last_login.eq(Utc::now()))
                    .execute(connection)?;
                Ok(tokens.sign_in_web(connection, user.id)?)
            })?;
            Ok((opened, user))
        })
        .await;
    let (opened, user) = match signed_in {
        Ok(signed_in) => signed_in,
        Err(error) => return refused(error),
    };
    tracing::info!(
        "User {} logged in successfully from {} to the web UI",
        LogName::user(user.id, sanitize(&user.username)),
        LogName::address(&origin)
    );
    let cookie = cookie(&opened.token, opened.lifetime.num_seconds(), ctx.secure);
    Ok(redirect(if next.is_empty() { "/web" } else { &next }, Some(cookie)))
}

/// The sign-in page again, saying why: 401 for a wrong password, 429 while locked out.
fn refusal(ctx: &Ctx, next: &str, error: ApiError) -> Result<Response, WebError> {
    let message = match error.status {
        StatusCode::UNAUTHORIZED => Problem::WrongPassword,
        StatusCode::TOO_MANY_REQUESTS => Problem::LockedOut,
        _ => return Err(error.into()),
    };
    let mut response = form(ctx, error.status, next, Some(message), false);
    if let Some(wait) = error.retry_after {
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    Ok(response)
}

/// Ends this session only, as the API's sign-out does, and leaves the sign-in page.
pub async fn sign_out(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    ctx: Ctx,
    user: WebUser,
) -> Result<Response, WebError> {
    let origin = address.to_string();
    let tokens = state.tokens.clone();
    let (session_id, username) = (user.session_id, user.username().to_owned());
    state
        .change(
            move |connection| -> ApiResult<()> {
                tokens.sign_out(connection, session_id)?;
                lockout::record(connection, AttemptKind::Logout, &username, &origin, true)?;
                Ok(())
            },
            async move |state, ()| {
                state.hub.disconnect_session(session_id);
                tracing::info!(
                    "User {} logged out from {} of the web UI",
                    user.caller.log_name(),
                    LogName::address(address.to_string())
                );
            },
        )
        .await?;
    Ok(redirect("/web/login", Some(cookie("", 0, ctx.secure))))
}

/// The cookie of a session: only `/web` sees it, no script does, and another site's link opening a page of this one
/// still carries it (`Lax`).
fn cookie(token: &str, seconds: i64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/web; Max-Age={seconds}{secure}")
}

pub fn redirect(to: &str, cookie: Option<String>) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(to) = HeaderValue::from_str(to) {
        response.headers_mut().insert(LOCATION, to);
    }
    if let Some(cookie) = cookie.and_then(|cookie| HeaderValue::from_str(&cookie).ok()) {
        response.headers_mut().insert(SET_COOKIE, cookie);
    }
    response
}
