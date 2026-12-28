//! Who a web request is from: the user of the session its cookie names. Read per request, as the OPDS catalog's
//! Basic sign-in is (permissions and age rating as stored, no snapshot), so a change applies at once.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::header::LOCATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;
use tokio::sync::OnceCell;

use super::request::session_cookie;
use crate::access::Access;
use crate::auth::Caller;
use crate::auth::tokens::AccessToken;
use crate::auth::user::role_of;
use crate::error::{ApiError, ApiResult};
use crate::query::encode;
use crate::schema::{user_permissions, users};
use crate::state::AppState;
use crate::visibility::visibility_of;

const LOGIN: &str = "/web/login";

/// The session a request names, read from the database when first asked for, once for the whole request.
#[derive(Clone)]
pub struct Session(Arc<Lookup>);

struct Lookup {
    token: Option<String>,
    user: OnceCell<Option<WebUser>>,
}

impl Session {
    pub fn of(headers: &HeaderMap) -> Self {
        Self(Arc::new(Lookup {
            token: session_cookie(headers),
            user: OnceCell::new(),
        }))
    }

    /// Its user, `None` when nobody is signed in.
    pub async fn user(&self, state: &AppState) -> ApiResult<Option<&WebUser>> {
        let Lookup { token, user } = &*self.0;
        let Some(token) = token else {
            return Ok(None);
        };
        Ok(user.get_or_try_init(|| find(state, token)).await?.as_ref())
    }
}

/// As the guard made it.
impl FromRequestParts<AppState> for Session {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        parts.extensions.get().cloned().ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// The signed-in user of a web request.
#[derive(Clone)]
pub struct WebUser {
    pub caller: Caller,
    pub session_id: i64,
    pub role: UserRole,
}

impl WebUser {
    pub fn username(&self) -> &str {
        &self.caller.token.username
    }

    /// What they get of the data.
    pub fn access(&self, state: &AppState) -> Access {
        Access::of(self.caller.clone(), state).without_specials()
    }
}

/// The user of the session a cookie token belongs to, `None` when it is unknown, expired or its user is gone.
async fn find(state: &AppState, token: &str) -> ApiResult<Option<WebUser>> {
    let tokens = state.tokens.clone();
    let token = token.to_owned();
    let found = state
        .db
        .run(move |connection| -> ApiResult<Option<_>> {
            let Some(session) = tokens.web_session(connection, &token)? else {
                return Ok(None);
            };
            let user: Option<(String, i32)> = users::table
                .find(session.user_id)
                .select((users::username, users::role))
                .first(connection)
                .optional()?;
            let Some((username, role)) = user else {
                return Ok(None);
            };
            let codes: Vec<i32> = user_permissions::table
                .filter(user_permissions::user_id.eq(session.user_id))
                .select(user_permissions::permission)
                .load(connection)?;
            Ok(Some((session, username, role, codes)))
        })
        .await?;
    let Some((session, username, role, codes)) = found else {
        return Ok(None);
    };
    let visibility = visibility_of(&state.db, &state.features, session.user_id).await?;
    Ok(Some(WebUser {
        caller: Caller {
            token: AccessToken {
                user_id: session.user_id,
                session_id: session.id,
                username,
                permissions: Arc::new(codes.into_iter().filter_map(Permission::from_code).collect()),
                expiry: Utc::now() + chrono::Duration::minutes(1),
            },
            visibility,
        },
        session_id: session.id,
        role: role_of(role),
    }))
}

/// A request from nobody: sent to the sign-in page, and back to where it was going once signed in.
pub struct Unsigned {
    /// The sign-in page, with `next` when the request was a page to open.
    to: String,
    /// An htmx request cannot follow a redirect with a whole page: it asks the browser to go.
    htmx: bool,
}

impl IntoResponse for Unsigned {
    fn into_response(self) -> Response {
        let Ok(to) = HeaderValue::from_str(&self.to) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        if self.htmx {
            ([("hx-redirect", to)], StatusCode::OK).into_response()
        } else {
            (StatusCode::SEE_OTHER, [(LOCATION, to)]).into_response()
        }
    }
}

impl FromRequestParts<AppState> for WebUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let session = Session::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let user = session
            .user(state)
            .await
            .map_err(|error| error.status.into_response())?;
        user.cloned().ok_or_else(|| {
            let next = (parts.method == Method::GET).then(|| parts.uri.path_and_query().map(|p| p.as_str()));
            Unsigned {
                to: match next.flatten().and_then(safe_next) {
                    Some(next) => format!("{LOGIN}?next={}", encode(next)),
                    None => LOGIN.to_owned(),
                },
                htmx: parts.headers.contains_key("hx-request"),
            }
            .into_response()
        })
    }
}

/// Where to go after signing in, only when it is a page of the web UI: a path starting with `/web/`, or `/web`
/// itself, never another site. The sign-in page is no place to go back to.
pub fn safe_next(next: &str) -> Option<&str> {
    let path = next.split(['?', '#']).next().unwrap_or_default();
    let login = path == LOGIN || path.starts_with("/web/login/");
    web_path(next).filter(|_| !login)
}

/// The path when it is one of the web UI, the sign-in page included.
pub fn web_path(next: &str) -> Option<&str> {
    let path = next.split(['?', '#']).next().unwrap_or_default();
    let inside = path == "/web" || path.starts_with("/web/");
    let plain = !next.chars().any(|c| c.is_control() || c == '\\' || c.is_whitespace());
    (inside && plain && !next.starts_with("/web//")).then_some(next)
}

impl From<ApiError> for super::WebError {
    fn from(error: ApiError) -> Self {
        Self(error.status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_is_a_page_of_the_web_ui_and_nothing_else() {
        for next in ["/web", "/web/", "/web/series/3", "/web/series?page=2&x=%20y"] {
            assert_eq!(safe_next(next), Some(next), "{next}");
        }
        for next in [
            "",
            "/",
            "/webs",
            "//evil.test",
            "/web//evil.test",
            "https://evil.test/web/",
            "/api/users",
            "/web/\\evil",
            "/web/a\r\nSet-Cookie: x=1",
            "/web login",
            "/web/login",
            "/web/login?next=/web",
        ] {
            assert_eq!(safe_next(next), None, "{next:?}");
        }
    }
}
