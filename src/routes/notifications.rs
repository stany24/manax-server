//! The push channel endpoint (the C# `NotificationHub`): a WebSocket, authenticated at its handshake like any
//! request. `Connected` goes first, then the events [`crate::hub`] hands the connection, until either side closes it
//! or the session signs out.

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use manax_library::notification::{self, Notification};

use crate::auth::Caller;
use crate::hub::Hub;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route(notification::PATH, get(connect))
}

async fn connect(State(state): State<AppState>, caller: Caller, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| serve(state.hub, caller, socket))
}

async fn serve(hub: Hub, caller: Caller, mut socket: WebSocket) {
    // Registered before `Connected` is written, so nothing raised after it is missed.
    let (id, mut frames) = hub.register(caller.user_id(), caller.token.session_id);
    tracing::info!("Hub connected: {id}, User: {}", caller.log_name());

    let connected = serde_json::to_string(&Notification::Connected).expect("a unit variant serializes");
    let mut open = socket.send(Message::Text(Utf8Bytes::from(connected))).await.is_ok();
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
            message = socket.recv() => open = matches!(message, Some(Ok(message)) if !matches!(message, Message::Close(_))),
        }
    }

    hub.unregister(id);
    tracing::info!("Hub disconnected: {id}");
}
