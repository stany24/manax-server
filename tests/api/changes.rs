//! Changes run to their end, with what follows them, whether the request that asked for them still waits or not.

use std::sync::mpsc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::error::ApiError;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::common::{PASSWORD, Server};
use crate::push::{connect, next};

#[tokio::test]
async fn what_follows_a_change_runs_without_its_request() {
    let server = Server::start().await;
    let (go_on, wait) = mpsc::channel::<()>();
    let (followed, outcome) = tokio::sync::oneshot::channel();
    let mut request = Box::pin(server.state.change(
        move |_| {
            wait.recv().unwrap();
            Ok(7)
        },
        async move |_, stored| followed.send(stored).unwrap(),
    ));
    assert!(futures_util::poll!(&mut request).is_pending());
    drop(request);
    go_on.send(()).unwrap();
    assert_eq!(outcome.await, Ok(7));
}

#[tokio::test]
async fn a_change_refused_is_followed_by_nothing() {
    let server = Server::start().await;
    let refused = server
        .state
        .change(
            |_| Err::<(), _>(ApiError::conflict(ErrorCode::TagAlreadyExists)),
            async |_, ()| panic!("followed"),
        )
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::TagAlreadyExists);
}

/// Sends the request and drops it, as when the client gives up, while its change waits to be stored.
async fn give_up(server: &Server, method: Method, uri: &str, token: &str, body: Value) {
    let (go_on, wait) = mpsc::channel::<()>();
    let (locked, is_locked) = tokio::sync::oneshot::channel();
    let db = server.db.clone();
    let writer = tokio::spawn(async move {
        db.run(move |connection| {
            connection.immediate_transaction(|_| {
                locked.send(()).unwrap();
                wait.recv().unwrap();
                Ok::<_, DbError>(())
            })
        })
        .await
    });
    is_locked.await.unwrap();

    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let mut answer = Box::pin(server.app.clone().oneshot(request));
    while server.state.changes.is_empty() {
        assert!(
            futures_util::poll!(&mut answer).is_pending(),
            "answered before its change"
        );
        tokio::task::yield_now().await;
    }
    drop(answer);
    go_on.send(()).unwrap();
    writer.await.unwrap().unwrap();
}

#[tokio::test]
async fn permissions_changed_by_a_client_that_gave_up_revoke_the_access_tokens() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    assert_eq!(server.series_status(&token).await, StatusCode::OK);
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;

    let uri = format!("/api/users/{reader}/permissions");
    give_up(&server, Method::PUT, &uri, &owner, json!([])).await;

    match next(&mut socket).await {
        Some(Notification::PermissionModified(permissions)) => assert!(permissions.is_empty()),
        event => panic!("{event:?}"),
    }
    assert_eq!(server.series_status(&token).await, StatusCode::UNAUTHORIZED);
}
