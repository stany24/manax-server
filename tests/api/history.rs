use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::history::HistoryEntryDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::stats::UserStatsDto;
use manax_server::db::DbError;
use manax_server::schema::history;
use serde_json::json;

use crate::common::{PASSWORD, Server};

impl Server {
    async fn add_history(&self, chapter_id: i64, user_id: i64, seconds: i64) {
        self.db
            .run(move |c| {
                diesel::insert_into(history::table)
                    .values((
                        history::chapter_id.eq(chapter_id),
                        history::user_id.eq(user_id),
                        history::date.eq(chrono::Utc::now()),
                        history::seconds.eq(seconds),
                        history::listed.eq(true),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    /// The chapter ids of the history.
    async fn history(&self, token: &str, query: &str) -> Vec<i64> {
        let answer = self
            .call(Method::GET, &format!("/api/me/history{query}"), Some(token), None)
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer
            .json::<Vec<HistoryEntryDto>>()
            .into_iter()
            .map(|entry| entry.chapter.id)
            .collect()
    }

    async fn reading_time(&self, token: &str) -> String {
        let stats: UserStatsDto = self.call(Method::GET, "/api/me/stats", Some(token), None).await.json();
        stats.reading_time
    }

    async fn delete_history(&self, token: &str, path: &str) {
        self.call(Method::DELETE, &format!("/api/me/history{path}"), Some(token), None)
            .await;
    }
}

#[tokio::test]
async fn a_finished_chapter_read_again_enters_the_history() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 2).await;
    let second = server.add_pages(serie, 2, 2).await;
    let other_serie = server.add_serie("Two", None).await;
    let other = server.add_pages(other_serie, 1, 2).await;

    server
        .mark_read(token, json!({ "chapterId": first, "page": 1, "seconds": 60 }))
        .await;
    let read = server.stored_read(first, owner.user.id).await;
    server.mark_read(token, json!({ "chapterId": other, "page": 0 })).await;
    server.mark_read(token, json!({ "chapterId": second, "page": 0 })).await;
    assert_eq!(server.history(token, "").await, [second, other]);

    server
        .mark_read(token, json!({ "chapterId": first, "page": 0, "seconds": 30 }))
        .await;
    assert_eq!(server.history(token, "").await, [first, other]);
    assert_eq!(server.stored_read(first, owner.user.id).await, read);
    assert_eq!(server.reading_time(token).await, "00:01:30");
    // A report adds an hour at most.
    server
        .mark_read(token, json!({ "chapterId": first, "page": 0, "seconds": u32::MAX }))
        .await;
    assert_eq!(server.reading_time(token).await, "01:01:30");

    let entries: Vec<HistoryEntryDto> = server
        .call(Method::GET, "/api/me/history?count=1", Some(token), None)
        .await
        .json();
    let before = entries[0].date.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    // The older entries, without the first serie coming back through its older chapter.
    assert_eq!(server.history(token, &format!("?before={before}")).await, [other]);
    server
        .call(Method::GET, "/api/me/history?before=yesterday", Some(token), None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn marks_and_unread_leave_the_history_alone() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 2).await;
    let second = server.add_pages(serie, 2, 2).await;

    server
        .mark_read(
            token,
            json!({ "chapterId": first, "page": 1, "seconds": 60, "mark": true }),
        )
        .await;
    server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{second}"),
            Some(token),
            None,
        )
        .await;
    assert_eq!(server.history(token, "").await, [0_i64; 0]);
    assert_eq!(server.reading_time(token).await, "00:00:00");

    server.mark_read(token, json!({ "chapterId": second, "page": 0 })).await;
    server
        .call(Method::DELETE, &format!("/api/me/reads/{second}"), Some(token), None)
        .await;
    assert_eq!(server.history(token, "").await, [second]);
}

#[tokio::test]
async fn removing_from_the_history_keeps_the_time() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 2).await;
    let second = server.add_pages(serie, 2, 2).await;
    let other_serie = server.add_serie("Two", None).await;
    let other = server.add_pages(other_serie, 1, 2).await;
    for chapter in [first, second, other] {
        server
            .mark_read(token, json!({ "chapterId": chapter, "page": 0, "seconds": 10 }))
            .await;
    }

    server.delete_history(token, &format!("/{serie}")).await;
    assert_eq!(server.history(token, "").await, [other]);
    server.delete_history(token, "").await;
    assert_eq!(server.history(token, "").await, [0_i64; 0]);
    assert_eq!(server.reading_time(token).await, "00:00:30");

    // Read again: only that chapter is listed again, with its time added up.
    server
        .mark_read(token, json!({ "chapterId": first, "page": 0, "seconds": 5 }))
        .await;
    assert_eq!(server.history(token, "").await, [first]);
    assert_eq!(server.reading_time(token).await, "00:00:35");
}

#[tokio::test]
async fn a_hidden_serie_is_left_out_of_the_history() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Open", None).await;
    let chapter = server.add_pages(serie, 1, 2).await;
    let hidden_serie = server.add_serie("Hidden", Some("Adult")).await;
    let hidden = server.add_pages(hidden_serie, 1, 2).await;
    let kid_id = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadChapterRead,
                Permission::ReadChapters,
                Permission::WriteChapterRead,
                Permission::ReadSelfStats,
            ],
        )
        .await;
    let token = server.sign_in("kid", PASSWORD).await.access_token;
    server
        .mark_read(&token, json!({ "chapterId": chapter, "page": 0, "seconds": 10 }))
        .await;
    // Read before the serie was rated above the reader.
    server.add_history(hidden, kid_id, 100).await;

    assert_eq!(server.history(&token, "").await, [chapter]);
    assert_eq!(server.reading_time(&token).await, "00:00:10");
}

#[tokio::test]
async fn the_history_needs_the_permissions_of_reading_progress() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadChapterRead])
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    for (method, uri) in [
        (Method::GET, "/api/me/history"),
        (Method::DELETE, "/api/me/history"),
        (Method::DELETE, "/api/me/history/1"),
    ] {
        server
            .call(method, uri, Some(&token), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}
