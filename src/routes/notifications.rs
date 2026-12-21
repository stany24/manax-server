//! The push channel endpoint: a WebSocket, authenticated at its handshake like any
//! request. `Connected` goes first, then the events [`crate::hub`] hands the connection, until either side closes it
//! or the session signs out.
//!
//! The client sends nothing but control frames, so messages are kept small. It is pinged every `PING_INTERVAL`, and
//! the connection closed when nothing came from it for `SILENCE_LIMIT`: one that vanished without closing does not
//! stay open. A user has at most [`MAX_CONNECTIONS_PER_USER`] open; past it the handshake is refused, 429
//! `TooManyRequests`.

use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use manax_library::ErrorCode;
use manax_library::notification::{self, Notification};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};

use crate::auth::Caller;
use crate::error::ApiError;
use crate::hub::{Hub, Kind, MAX_CONNECTIONS_PER_USER};
use crate::state::AppState;

/// Above any control frame (125 bytes of payload at most).
const MAX_MESSAGE_SIZE: usize = 4 * 1024;
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// Two pings missed.
const SILENCE_LIMIT: Duration = Duration::from_secs(60);

pub fn routes() -> Router<AppState> {
    Router::new().route(notification::PATH, get(connect))
}

/// A connection of the hub, unregistered when dropped: by the socket's task, or with the upgrade if it fails.
struct Registration {
    hub: Hub,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.unregister(self.id);
        tracing::info!("Hub disconnected: {}", self.id);
    }
}

#[utoipa::path(
    get,
    path = "/notificationHub",
    operation_id = "notifications_connect",
    tag = "notifications",
    description = "connect",
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn connect(State(state): State<AppState>, caller: Caller, upgrade: WebSocketUpgrade) -> Response {
    open(state, &caller, Kind::Client, upgrade)
}

/// Registers a connection of the caller's session and upgrades the request. Shared with the web UI's `/web/push`,
/// which differs by how the caller signed in and by the kind of connection only.
pub fn open(state: AppState, caller: &Caller, kind: Kind, upgrade: WebSocketUpgrade) -> Response {
    // Registered before `Connected` is written, so nothing raised after it is missed.
    let Some((id, frames)) = state.hub.register(caller.user_id(), caller.token.session_id, kind) else {
        tracing::warn!(
            "Hub connection of {} refused: {MAX_CONNECTIONS_PER_USER} open already",
            caller.log_name()
        );
        return ApiError::new(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyRequests).into_response();
    };
    let registration = Registration { hub: state.hub, id };
    tracing::info!("Hub connected: {id} ({kind:?}), User: {}", caller.log_name());
    upgrade
        .max_message_size(MAX_MESSAGE_SIZE)
        .max_frame_size(MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| serve(registration, frames, socket))
}

async fn serve(registration: Registration, mut frames: mpsc::Receiver<Utf8Bytes>, mut socket: WebSocket) {
    let connected = serde_json::to_string(&Notification::Connected).expect("a unit variant serializes");
    let mut open = socket.send(Message::Text(Utf8Bytes::from(connected))).await.is_ok();
    let mut heard = Instant::now();
    let mut pings = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while open {
        tokio::select! {
            frame = frames.recv() => match frame {
                Some(frame) => open = socket.send(Message::Text(frame)).await.is_ok(),
                // Dropped by the hub: signed out, or too slow to read.
                None => {
                    let _ = socket.send(Message::Close(None)).await;
                    open = false;
                }
            },
            // Pings are answered by the socket itself; nothing else is expected from the client.
            message = socket.recv() => {
                heard = Instant::now();
                open = matches!(message, Some(Ok(message)) if !matches!(message, Message::Close(_)));
            }
            _ = pings.tick() => {
                if heard.elapsed() >= SILENCE_LIMIT {
                    tracing::info!("Hub connection {} silent for {}s: closed", registration.id, SILENCE_LIMIT.as_secs());
                    open = false;
                } else {
                    open = socket.send(Message::Ping(Default::default())).await.is_ok();
                }
            }
        }
    }
    drop(registration);
}
