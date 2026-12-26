use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::batch::BatchResultDto;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::hub::Audience;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{connect, events};

impl Server {
    pub(crate) async fn batch(&self, token: &str, path: &str, body: Value) -> Answer {
        self.call(Method::POST, path, Some(token), Some(body)).await
    }
}

/// The series the batch did not change.
fn failed(answer: Answer) -> Vec<i64> {
    let result: BatchResultDto = answer.json();
    result.failed.into_iter().map(|failure| failure.serie_id).collect()
}

#[tokio::test]
async fn whole_series_are_marked_read_and_unread() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Teen", &[Permission::WriteChapterRead])
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let started = server.add_pages(first, 1, 3).await;
    let unread = server.add_pages(first, 2, 3).await;
    let other = server.add_pages(second, 1, 2).await;
    let secret = server.add_pages(hidden, 1, 2).await;
    server.add_read_at(started, reader, 1, "2020-01-01T00:00:00Z").await;

    let address = server.listen().await;
    let mut socket = connect(address, &token).await;
    let body = json!({"serieIds": [first, second, hidden, 999, first], "read": true});
    let answer = server.batch(&token, "/api/me/reads/series", body.clone()).await;
    assert_eq!(failed(answer), [hidden, 999]);
    for chapter in [started, unread] {
        assert_eq!(server.stored_read(chapter, reader).await.unwrap().0, 2);
    }
    assert_eq!(server.stored_read(other, reader).await.unwrap().0, 1);
    assert_eq!(server.stored_read(secret, reader).await, None);
    // Nothing left to mark: nothing is told.
    server.batch(&token, "/api/me/reads/series", body).await;
    server
        .batch(
            &token,
            "/api/me/reads/series",
            json!({"serieIds": [first], "read": false}),
        )
        .await;
    assert_eq!(server.stored_read(started, reader).await, None);
    assert_eq!(server.stored_read(unread, reader).await, None);
    assert!(server.stored_read(other, reader).await.is_some());
    server
        .hub
        .notify(Audience::User(reader), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            json!({"type": "ReadsChanged", "payload": [first, second]}),
            json!({"type": "ReadsChanged", "payload": [first]}),
        ]
    );
}

#[tokio::test]
async fn a_batch_takes_from_one_to_its_most_series() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    for serie_ids in [Vec::new(), (1..=101).collect()] {
        server
            .batch(
                &token,
                "/api/me/reads/series",
                json!({"serieIds": serie_ids, "read": true}),
            )
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    }
    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    server
        .batch(&token, "/api/me/reads/series", json!({"serieIds": [1], "read": true}))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}
