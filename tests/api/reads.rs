use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::reads;
use serde_json::Value;
use serde_json::json;

use crate::chapter_uploads::{chapter_with_pages, post_chapter};
use crate::common::{Answer, PASSWORD, Server, png};
use crate::push::{connect, events};

impl Server {
    /// A chapter of `pages` pages.
    pub(crate) async fn add_pages(&self, serie_id: i64, number: i64, pages: usize) -> i64 {
        let names: Vec<String> = (0..pages).map(|page| format!("{page:03}.png")).collect();
        let pages: Vec<(&str, Vec<u8>)> = names.iter().map(|name| (name.as_str(), png(1, 1))).collect();
        self.add_chapter(serie_id, number, &pages).await
    }

    pub(crate) async fn add_read_at(&self, chapter_id: i64, user_id: i64, page: i64, date: &str) {
        let date = chrono::DateTime::parse_from_rfc3339(date).unwrap().to_utc();
        self.db
            .run(move |c| {
                diesel::insert_into(reads::table)
                    .values((
                        reads::chapter_id.eq(chapter_id),
                        reads::user_id.eq(user_id),
                        reads::page.eq(page),
                        reads::date.eq(date),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    pub(crate) async fn stored_read(
        &self,
        chapter_id: i64,
        user_id: i64,
    ) -> Option<(i64, chrono::DateTime<chrono::Utc>)> {
        self.db
            .run(move |c| {
                reads::table
                    .find((chapter_id, user_id))
                    .select((reads::page, reads::date))
                    .first(c)
                    .optional()
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    pub(crate) async fn mark_read(&self, token: &str, body: Value) -> Answer {
        self.call(Method::POST, "/api/me/reads", Some(token), Some(body)).await
    }

    /// The chapter ids and pages read of `continue-reading`.
    pub(crate) async fn continue_reading(&self, token: &str, count: &str) -> Vec<(i64, Option<u32>)> {
        let answer = self
            .call(
                Method::GET,
                &format!("/api/me/continue-reading{count}"),
                Some(token),
                None,
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer
            .json::<Vec<Value>>()
            .into_iter()
            .map(|item| {
                (
                    item["chapter"]["id"].as_i64().unwrap(),
                    item["read"]["page"].as_u64().map(|page| page as u32),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn reads_record_the_page_reached_and_a_finished_chapter_stays_finished() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let serie = server.add_serie("One", None).await;
    let chapter = server.add_pages(serie, 1, 5).await;
    let other = server.add_pages(serie, 2, 3).await;

    let answer = server
        .mark_read(token, json!({ "chapterId": chapter, "page": 0 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.stored_read(chapter, me).await.unwrap().0, 0);
    server
        .mark_read(token, json!({ "chapterId": chapter, "page": 2 }))
        .await;
    assert_eq!(server.stored_read(chapter, me).await.unwrap().0, 2);

    // Past the last page is the last page; finished, it is kept with its date.
    server
        .mark_read(token, json!({ "chapterId": chapter, "page": 99 }))
        .await;
    let finished = server.stored_read(chapter, me).await.unwrap();
    assert_eq!(finished.0, 4);
    server
        .mark_read(
            token,
            json!({ "chapterId": chapter, "page": 1, "date": "2020-01-01T00:00:00Z" }),
        )
        .await;
    assert_eq!(server.stored_read(chapter, me).await.unwrap(), finished);

    // A past date is taken, a future one is now.
    server
        .mark_read(
            token,
            json!({ "chapterId": other, "page": 0, "date": "2020-01-02T03:04:05" }),
        )
        .await;
    assert_eq!(
        server.stored_read(other, me).await.unwrap().1,
        chrono::DateTime::parse_from_rfc3339("2020-01-02T03:04:05Z").unwrap()
    );
    let before = chrono::Utc::now();
    server
        .mark_read(
            token,
            json!({ "chapterId": other, "page": 1, "date": "2999-01-01T00:00:00Z" }),
        )
        .await;
    let (page, date) = server.stored_read(other, me).await.unwrap();
    assert_eq!(page, 1);
    assert!(date >= before && date <= chrono::Utc::now());

    // Other users' reads are their own.
    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::WriteChapterRead, Permission::ReadChapterRead],
        )
        .await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    server
        .mark_read(&kid_session.access_token, json!({ "chapterId": chapter, "page": 1 }))
        .await;
    assert_eq!(server.stored_read(chapter, kid).await.unwrap().0, 1);
    assert_eq!(server.stored_read(chapter, me).await.unwrap(), finished);

    server
        .mark_read(token, json!({ "chapterId": 9999, "page": 0 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden = server.add_pages(adult, 1, 2).await;
    server
        .mark_read(&kid_session.access_token, json!({ "chapterId": hidden, "page": 0 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    assert_eq!(server.stored_read(hidden, kid).await, None);
}

#[tokio::test]
async fn reading_before_a_chapter_finishes_the_earlier_ones_and_unread_forgets_one() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 3).await;
    let second = server.add_pages(serie, 2, 4).await;
    let third = server.add_pages(serie, 3, 2).await;
    let fourth = server.add_pages(serie, 4, 2).await;
    let elsewhere = server.add_pages(server.add_serie("Two", None).await, 1, 2).await;
    server.add_read_at(first, me, 2, "2020-01-01T00:00:00Z").await;
    server.add_read_at(second, me, 1, "2020-01-01T00:00:00Z").await;

    let before = chrono::Utc::now();
    let answer = server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{fourth}"),
            Some(token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let finished_first = server.stored_read(first, me).await.unwrap();
    assert_eq!(finished_first.0, 2);
    assert_eq!(
        finished_first.1,
        chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap()
    );
    let (page, date) = server.stored_read(second, me).await.unwrap();
    assert_eq!(page, 3);
    assert!(date >= before);
    assert_eq!(server.stored_read(third, me).await.unwrap().0, 1);
    assert_eq!(server.stored_read(fourth, me).await, None);
    assert_eq!(server.stored_read(elsewhere, me).await, None);
    server
        .call(Method::POST, "/api/me/reads/before/9999", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);

    let answer = server
        .call(Method::DELETE, &format!("/api/me/reads/{second}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.stored_read(second, me).await, None);
    let answer = server
        .call(Method::DELETE, &format!("/api/me/reads/{second}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);

    // A read of a chapter hidden from the caller is left alone.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden = server.add_pages(adult, 1, 2).await;
    let kid = server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::WriteChapterRead])
        .await;
    server.add_read(hidden, kid, 0).await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    let answer = server
        .call(
            Method::DELETE,
            &format!("/api/me/reads/{hidden}"),
            Some(&kid_session.access_token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.stored_read(hidden, kid).await.unwrap().0, 0);
    server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{hidden}"),
            Some(&kid_session.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
}

#[tokio::test]
async fn read_events_reach_the_reader_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let other = server
        .add_user("other", PASSWORD, "Adult", &[Permission::ReadChapterRead])
        .await;
    let address = server.listen().await;
    let mut socket = connect(address, token).await;
    let other_session = server.sign_in("other", PASSWORD).await;
    let mut other_socket = connect(address, &other_session.access_token).await;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 3).await;
    let second = server.add_pages(serie, 2, 3).await;
    let third = server.add_pages(serie, 3, 3).await;

    server
        .mark_read(
            token,
            json!({ "chapterId": first, "page": 1, "date": "2020-01-01T00:00:00Z" }),
        )
        .await;
    server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{third}"),
            Some(token),
            None,
        )
        .await;
    server
        .call(Method::DELETE, &format!("/api/me/reads/{first}"), Some(token), None)
        .await;
    server
        .call(Method::DELETE, &format!("/api/me/reads/{first}"), Some(token), None)
        .await;
    for user in [me, other] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    let received = events(&mut socket).await;
    let summary: Vec<(Value, Value)> = received
        .iter()
        .map(|event| {
            let payload = &event["payload"];
            let target = if payload.is_object() {
                json!([payload["chapterId"], payload["page"], payload["userId"]])
            } else {
                payload.clone()
            };
            (event["type"].clone(), target)
        })
        .collect();
    assert_eq!(
        summary,
        [
            (json!("ReadCreated"), json!([first, 1, me])),
            (json!("ReadCreated"), json!([first, 2, me])),
            (json!("ReadCreated"), json!([second, 2, me])),
            (json!("ReadDeleted"), json!(first)),
        ]
    );
    assert_eq!(received[0]["payload"]["date"], json!("2020-01-01T00:00:00Z"));
    assert_eq!(events(&mut other_socket).await, Vec::<Value>::new());
}

#[tokio::test]
async fn the_reads_of_a_replaced_chapter_follow_its_pages() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let other = server
        .add_user("other", PASSWORD, "Adult", &[Permission::ReadChapterRead])
        .await;
    let serie = server.add_serie("One", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    let added = post_chapter(&server, "/api/chapters", token, &fields, 4).await;
    assert_eq!(added.status, StatusCode::CREATED);
    let (chapter, _) = chapter_with_pages(&server, serie, 4).await;
    server.add_read_at(chapter, me, 3, "2020-01-01T00:00:00Z").await;
    server.add_read_at(chapter, other, 1, "2020-01-02T00:00:00Z").await;
    let dates = [
        server.stored_read(chapter, me).await.unwrap().1,
        server.stored_read(chapter, other).await.unwrap().1,
    ];
    let mut socket = connect(server.listen().await, token).await;

    // Finished by the owner, half read by the other: longer, shorter, then as long.
    for (pages, finished, half) in [(6, 5, 2), (2, 1, 0), (2, 1, 0)] {
        let replaced = post_chapter(&server, "/api/chapters/replacements", token, &fields, pages).await;
        assert_eq!(replaced.status, StatusCode::OK);
        assert_eq!(server.stored_read(chapter, me).await, Some((finished, dates[0])));
        assert_eq!(server.stored_read(chapter, other).await, Some((half, dates[1])));
    }

    // Each user hears of their own read, when it moved.
    server.hub.notify(Audience::User(me), Notification::PersonDeleted(0));
    let received: Vec<Value> = events(&mut socket)
        .await
        .into_iter()
        .filter(|event| event["type"] == "ReadCreated")
        .map(|event| json!([event["payload"]["userId"], event["payload"]["page"]]))
        .collect();
    assert_eq!(received, [json!([me, 5]), json!([me, 1])]);
}

#[tokio::test]
async fn continue_reading_lists_series_in_progress_with_their_next_chapter() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    assert_eq!(server.continue_reading(token, "").await, []);

    // Partly read: continued where the user stopped.
    let partly = server.add_serie("Partly", None).await;
    let partly_one = server.add_pages(partly, 1, 5).await;
    server.add_read_at(partly_one, me, 2, "2020-01-01T00:00:00Z").await;
    // Finished chapter: the next one, never opened.
    let next = server.add_serie("Next", None).await;
    let next_one = server.add_pages(next, 1, 2).await;
    let next_two = server.add_pages(next, 2, 2).await;
    server.add_read_at(next_one, me, 1, "2020-01-02T00:00:00Z").await;
    // Finished serie: not in progress.
    let done = server.add_serie("Done", None).await;
    let done_one = server.add_pages(done, 1, 2).await;
    server.add_read_at(done_one, me, 1, "2020-01-05T00:00:00Z").await;
    // An earlier chapter read again is where the user is; finished chapters after it are skipped.
    let again = server.add_serie("Again", None).await;
    let again_one = server.add_pages(again, 1, 2).await;
    let again_two = server.add_pages(again, 2, 2).await;
    let again_three = server.add_pages(again, 3, 2).await;
    let again_four = server.add_pages(again, 4, 2).await;
    server.add_read_at(again_three, me, 1, "2020-01-03T00:00:00Z").await;
    server.add_read_at(again_four, me, 0, "2020-01-03T00:00:00Z").await;
    server.add_read_at(again_one, me, 0, "2020-01-04T00:00:00Z").await;
    server.add_read_at(again_two, me, 1, "2020-01-01T00:00:00Z").await;
    // Of chapters read together, the furthest is where the user is.
    let together = server.add_serie("Together", None).await;
    let together_one = server.add_pages(together, 1, 2).await;
    let together_two = server.add_pages(together, 2, 2).await;
    let together_three = server.add_pages(together, 3, 2).await;
    server.add_read_at(together_one, me, 1, "2019-06-01T00:00:00Z").await;
    server.add_read_at(together_two, me, 1, "2019-06-01T00:00:00Z").await;
    // Nothing unfinished after the chapter read last: back to an earlier unfinished one.
    let back = server.add_serie("Back", None).await;
    let back_one = server.add_pages(back, 1, 2).await;
    let back_two = server.add_pages(back, 2, 2).await;
    server.add_read_at(back_two, me, 1, "2019-03-01T00:00:00Z").await;
    // Another user's reads are ignored.
    let theirs = server.add_serie("Theirs", None).await;
    let theirs_one = server.add_pages(theirs, 1, 2).await;
    let other = server.add_user("other", PASSWORD, "Adult", &[]).await;
    server.add_read_at(theirs_one, other, 0, "2021-01-01T00:00:00Z").await;
    // Hidden from a kid.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_one = server.add_pages(adult, 1, 2).await;

    assert_eq!(
        server.continue_reading(token, "").await,
        [
            (again_one, Some(0)),
            (next_two, None),
            (partly_one, Some(2)),
            (together_three, None),
            (back_one, None),
        ]
    );
    assert_eq!(
        server.continue_reading(token, "?count=2").await,
        [(again_one, Some(0)), (next_two, None)]
    );
    for count in ["?count=0", "?count=-5"] {
        assert_eq!(server.continue_reading(token, count).await, [(again_one, Some(0))]);
    }
    server
        .call(Method::GET, "/api/me/continue-reading?count=many", Some(token), None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);

    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadChapterRead, Permission::ReadChapters],
        )
        .await;
    server.add_read_at(adult_one, kid, 0, "2020-01-01T00:00:00Z").await;
    server.add_read_at(partly_one, kid, 0, "2019-01-01T00:00:00Z").await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    assert_eq!(
        server.continue_reading(&kid_session.access_token, "").await,
        [(partly_one, Some(0))]
    );
}

#[tokio::test]
async fn progress_counts_the_finished_chapters_of_each_serie_started() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let progress = |token: String| {
        let server = &server;
        async move {
            let answer = server.call(Method::GET, "/api/me/progress", Some(&token), None).await;
            assert_eq!(answer.status, StatusCode::OK);
            answer
                .json::<Vec<Value>>()
                .into_iter()
                .map(|item| {
                    (
                        item["serieId"].as_i64().unwrap(),
                        item["chapters"].as_u64().unwrap(),
                        item["finished"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(progress(token.clone()).await, []);

    // Three chapters: one finished, one started.
    let started = server.add_serie("Started", None).await;
    let started_one = server.add_pages(started, 1, 2).await;
    let started_two = server.add_pages(started, 2, 3).await;
    server.add_pages(started, 3, 2).await;
    server.add_read_at(started_one, me, 1, "2020-01-01T00:00:00Z").await;
    server.add_read_at(started_two, me, 0, "2020-01-01T00:00:00Z").await;
    // Never read: left out.
    let unread = server.add_serie("Unread", None).await;
    server.add_pages(unread, 1, 2).await;
    // Another user's reads are not the caller's.
    let other = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let theirs = server.add_serie("Theirs", None).await;
    let theirs_one = server.add_pages(theirs, 1, 2).await;
    server.add_read_at(theirs_one, other, 1, "2020-01-01T00:00:00Z").await;
    // Hidden from a kid.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_one = server.add_pages(adult, 1, 2).await;
    server.add_read_at(adult_one, me, 1, "2020-01-01T00:00:00Z").await;

    assert_eq!(progress(token.clone()).await, [(started, 3, 1), (adult, 1, 1)]);

    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadChapterRead, Permission::ReadChapters],
        )
        .await;
    server.add_read_at(adult_one, kid, 1, "2020-01-01T00:00:00Z").await;
    server.add_read_at(started_one, kid, 0, "2020-01-01T00:00:00Z").await;
    let kid_token = server.sign_in("kid", PASSWORD).await.access_token;
    assert_eq!(progress(kid_token).await, [(started, 3, 0)]);
}

#[tokio::test]
async fn a_one_page_chapter_is_finished_on_its_only_page() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Short", None).await;
    let chapter = server.add_pages(serie, 1, 1).await;
    let answer = server.mark_read(&token, json!({"chapterId": chapter, "page": 0})).await;
    assert_eq!(answer.status, StatusCode::OK);

    let answer = server.call(Method::GET, "/api/me/progress", Some(&token), None).await;
    assert_eq!(
        answer.json::<Value>(),
        json!([{"serieId": serie, "chapters": 1, "finished": 1}])
    );
}

#[tokio::test]
async fn reading_progress_needs_its_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("One", None).await;
    let chapter = server.add_pages(serie, 1, 2).await;
    server
        .add_user(
            "reader",
            PASSWORD,
            "Adult",
            &[Permission::ReadChapterRead, Permission::ReadSeries],
        )
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/me/reads".to_owned(),
            Some(json!({ "chapterId": chapter, "page": 0 })),
        ),
        (Method::POST, format!("/api/me/reads/before/{chapter}"), None),
        (Method::DELETE, format!("/api/me/reads/{chapter}"), None),
        (Method::GET, "/api/me/continue-reading".to_owned(), None),
        (Method::GET, "/api/me/progress".to_owned(), None),
    ] {
        server
            .call(method, &uri, Some(&token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }

    // The other half of `Action::ReadProgress`: the chapters without what was read of them.
    server
        .add_user("chapters", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    let token = server.sign_in("chapters", PASSWORD).await.access_token;
    for uri in ["/api/me/continue-reading", "/api/me/progress"] {
        server
            .call(Method::GET, uri, Some(&token), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn the_owner_alone_imports_the_reads_of_another_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let serie = server.add_serie("One", None).await;
    let chapter = server.add_pages(serie, 1, 5).await;
    server
        .add_user("reader", PASSWORD, "Everyone", &[Permission::WriteChapterRead])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let url = format!("/api/users/{}/reads", reader.user.id);
    let import = async |token: &str, url: &str, page: u32| {
        let body = json!({ "chapterId": chapter, "page": page, "date": "2020-01-02T03:04:05Z" });
        server.call(Method::POST, url, Some(token), Some(body)).await
    };

    assert_eq!(
        import(&reader.access_token, &url, 1).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(server.stored_read(chapter, reader.user.id).await.is_none());

    assert_eq!(import(token, &url, 3).await.status, StatusCode::OK);
    assert_eq!(server.stored_read(chapter, reader.user.id).await.unwrap().0, 3);
    assert!(server.stored_read(chapter, owner.user.id).await.is_none());

    // A read not as far is left alone.
    assert_eq!(import(token, &url, 1).await.status, StatusCode::OK);
    assert_eq!(server.stored_read(chapter, reader.user.id).await.unwrap().0, 3);

    assert_eq!(
        import(token, "/api/users/999/reads", 1).await.status,
        StatusCode::NOT_FOUND
    );
}
