//! Sign-in and sign-out. Signing in is the API's ([`sign_in`]), and opens a web session instead of a pair of tokens.

use std::time::Duration;

use axum::Form;
use axum::extract::{Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use manax_library::logging::LogName;
use serde::Deserialize;

use super::WebError;
use super::request::{COOKIE_NAME, Ctx};
use super::session::{Session, WebUser, safe_next};
use super::visit::page_for;
use crate::address::ClientAddress;
use crate::auth::lockout::{self, AttemptKind};
use crate::auth::sign_in::{is_unclaimed, sign_in};
use crate::auth::tokens::WebSignIn;
use crate::error::{ApiError, ApiResult};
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
    session: Session,
    Query(query): Query<NextQuery>,
) -> Result<Response, WebError> {
    let next = query.next.as_deref().and_then(safe_next).unwrap_or_default();
    if session.user(&state).await?.is_some() {
        return Ok(redirect(if next.is_empty() { "/web" } else { next }, None));
    }
    let claimable = state
        .db
        .run(|connection| is_unclaimed(connection).map_err(ApiError::from))
        .await?;
    Ok(form(&ctx, StatusCode::OK, next, None, claimable))
}

fn form(ctx: &Ctx, status: StatusCode, next: &str, problem: Option<Problem>, claimable: bool) -> Response {
    let lang = ctx.lang;
    let mut response = page_for(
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

pub async fn submit(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    ctx: Ctx,
    Form(request): Form<LoginForm>,
) -> Result<Response, WebError> {
    let origin = address.to_string();
    let next = safe_next(&request.next).unwrap_or_default().to_owned();
    let opened = match sign_in::<WebSignIn>(&state, &request.username, &request.password, &origin).await {
        Ok(Some((opened, _))) => opened,
        // No user yet: the web UI does not claim a server.
        Ok(None) => return Ok(form(&ctx, StatusCode::FORBIDDEN, &next, None, true)),
        Err(error) => return refusal(&ctx, &next, error),
    };
    let cookie = session_cookie(&opened, ctx.secure);
    Ok(redirect(if next.is_empty() { "/web" } else { &next }, Some(cookie)))
}

/// The sign-in page again, saying why: 401 for a wrong password, 429 while locked out.
fn refusal(ctx: &Ctx, next: &str, error: ApiError) -> Result<Response, WebError> {
    let message = match error.status {
        StatusCode::UNAUTHORIZED => Problem::WrongPassword,
        StatusCode::TOO_MANY_REQUESTS => Problem::LockedOut,
        _ => return Err(error.into()),
    };
    let response = form(ctx, error.status, next, Some(message), false);
    Ok(with_retry_after(response, error.retry_after))
}

/// Tells how long a lockout still lasts, in whole seconds.
pub fn with_retry_after(mut response: Response, wait: Option<Duration>) -> Response {
    if let Some(wait) = wait {
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    response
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

/// The cookie of a session just opened.
pub fn session_cookie(opened: &WebSignIn, secure: bool) -> String {
    cookie(&opened.token, opened.lifetime.num_seconds(), secure)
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
