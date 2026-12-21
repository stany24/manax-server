//! `/web/push`: the push channel for the pages. The same WebSocket and the same events as the API's
//! (`/notificationHub`, [`crate::routes::notifications`]), reached with the session cookie instead of a Bearer token.
//! A browser sends the cookie on a handshake from any site, so the `Origin` must name this server, as the CSRF check
//! requires of every request that changes something. It counts in the user's connections, and ends with the session.

use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

use super::WebError;
use super::request::Ctx;
use super::session::WebUser;
use crate::hub::Kind;
use crate::routes::notifications;
use crate::state::AppState;

pub async fn connect(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, WebError> {
    if !ctx.same_origin(&headers) {
        tracing::warn!(
            "Refused /web/push of {}: not from a page of this server",
            user.caller.log_name()
        );
        return Err(WebError(StatusCode::FORBIDDEN));
    }
    Ok(notifications::open(state, &user.caller, Kind::Web, upgrade))
}
