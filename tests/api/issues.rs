use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::IssueChapterAutomaticType;
use manax_library::dto::issue::IssueSerieAutomaticType;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::setting::SettingsDataDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::chapters;
use manax_server::schema::users;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;

use crate::chapter_uploads::post_chapter;
use crate::common::{PASSWORD, Server, png};
use crate::push::{connect, events};
use crate::series::serie_update;
use crate::uploads::{picture, upload};

impl Server {
    pub(crate) async fn enable_issues(&self, token: &str) {
        for feature in [FeatureType::AutomaticIssues, FeatureType::ReportedIssues] {
            let uri = format!("/api/features/{}", feature as i32);
            let answer = self.call(Method::PUT, &uri, Some(token), Some(json!(true))).await;
            assert_eq!(answer.status, StatusCode::OK);
        }
    }

    pub(crate) async fn issues(&self, token: &str, path: &str) -> Vec<Value> {
        self.call(Method::GET, &format!("/api/issues/{path}"), Some(token), None)
            .await
            .json()
    }

    /// Polls the automatic issues of series until one of the problem is there, or not, as wanted.
    pub(crate) async fn serie_problems(&self, token: &str, serie: i64, wanted: &[i64]) -> Vec<i64> {
        let mut found = Vec::new();
        for _ in 0..500 {
            found = self
                .issues(token, "series/automatic")
                .await
                .iter()
                .filter(|issue| issue["serieId"] == serie)
                .map(|issue| issue["problem"].as_i64().unwrap())
                .collect();
            if found == wanted {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        found
    }

    pub(crate) async fn set_min_chapter_width(&self, token: &str, width: u32) {
        let settings = SettingsDataDto {
            min_chapter_width: width,
            ..SettingsDataDto::default()
        };
        let answer = self
            .call(
                Method::PUT,
                "/api/settings",
                Some(token),
                Some(serde_json::to_value(settings).unwrap()),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn lowering_the_minimum_chapter_width_clears_its_issues_without_opening_archives() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    let narrow = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let wide = server.add_chapter(serie, 2, &[("1.png", png(10, 10))]).await;
    server
        .db
        .run(move |c| {
            diesel::update(chapters::table.find(narrow))
                .set(chapters::min_page_width.eq(300))
                .execute(c)?;
            diesel::update(chapters::table.find(wide))
                .set(chapters::min_page_width.eq(700))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;
    // Nothing is opened to find the narrow chapters: the files are gone.
    std::fs::remove_dir_all(server.save_point.join(serie.to_string())).unwrap();

    server.set_min_chapter_width(&token, 600).await;
    let issues = server.issues(&token, "chapters/automatic").await;
    assert_eq!(issues.len(), 1);
    assert_eq!(
        (issues[0]["chapterId"].as_i64(), issues[0]["problem"].as_i64()),
        (Some(narrow), Some(0))
    );
    assert!(issues[0]["createdAt"].is_string());
    let owner_id: i64 = server
        .db
        .run(|c| users::table.select(users::id).first(c).map_err(DbError::from))
        .await
        .unwrap();
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [serde_json::to_value(Notification::AutomaticChapterIssuesChanged(
            IssueChapterAutomaticType::ImageTooSmall
        ))
        .unwrap()]
    );

    server.set_min_chapter_width(&token, 200).await;
    assert_eq!(server.issues(&token, "chapters/automatic").await, Vec::<Value>::new());
    server.set_min_chapter_width(&token, 800).await;
    assert_eq!(server.issues(&token, "chapters/automatic").await.len(), 2);
}

#[tokio::test]
async fn reported_issues_are_created_listed_and_closed() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server
        .add_user(
            "reader",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadAllIssues,
                Permission::WriteIssues,
                Permission::ReadSeries,
            ],
        )
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let chapter = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let hidden_chapter = server.add_chapter(hidden, 1, &[("1.png", png(10, 10))]).await;

    // Off until the feature is on.
    server
        .call(Method::GET, "/api/issues/chapters/reported", Some(token), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    server.enable_issues(token).await;

    let types = server.issues(token, "chapters/reported/types").await;
    assert_eq!(
        types.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
        [
            "Missing pages",
            "Wrong order",
            "Bad quality",
            "Previous chapter's pages"
        ]
    );
    let serie_types = server.issues(token, "series/reported/types").await;
    assert_eq!(serie_types.len(), 3);
    let problem = types[0]["id"].as_i64().unwrap();
    let serie_problem = serie_types[1]["id"].as_i64().unwrap();

    let address = server.listen().await;
    let mut socket = connect(address, token).await;

    let report = json!({ "chapterId": chapter, "problemId": problem });
    let created = server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(report.clone()),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let id: i64 = created.json();
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(report),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::IssueAlreadyExists);
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": chapter, "problemId": 999 })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::IssueDoesNotExist);
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": 999, "problemId": problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    // Hidden from the reader: not found.
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": hidden_chapter, "problemId": problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let on_serie = server
        .call(
            Method::POST,
            "/api/issues/series/reported",
            Some(&reader.access_token),
            Some(json!({ "serieId": serie, "problemId": serie_problem })),
        )
        .await;
    assert_eq!(on_serie.status, StatusCode::CREATED);
    let serie_issue: i64 = on_serie.json();
    server
        .call(
            Method::POST,
            "/api/issues/series/reported",
            Some(&reader.access_token),
            Some(json!({ "serieId": hidden, "problemId": serie_problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // The owner sees the reports, the reader can write but the age rating hides what it cannot see.
    let listed = server.issues(token, "chapters/reported").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], json!(id));
    assert_eq!(listed[0]["chapterId"], json!(chapter));
    assert_eq!(listed[0]["userId"], json!(owner_of(&server, "reader").await));
    assert_eq!(server.issues(token, "series/reported").await.len(), 1);

    let owner_id = owner_of(&server, "owner").await;
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    let seen = events(&mut socket).await;
    assert_eq!(
        seen.iter().map(|event| event["type"].clone()).collect::<Vec<_>>(),
        ["ReportedChapterIssueCreated", "ReportedSerieIssueCreated"]
    );

    // Closing needs its own permission.
    server
        .call(
            Method::DELETE,
            &format!("/api/issues/chapters/reported/{id}"),
            Some(&reader.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    for (path, id) in [("chapters", id), ("series", serie_issue)] {
        let uri = format!("/api/issues/{path}/reported/{id}");
        let closed = server.call(Method::DELETE, &uri, Some(token), None).await;
        assert_eq!(closed.status, StatusCode::NO_CONTENT);
        server
            .call(Method::DELETE, &uri, Some(token), None)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::IssueDoesNotExist);
    }
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            serde_json::to_value(Notification::ReportedChapterIssueDeleted(id)).unwrap(),
            serde_json::to_value(Notification::ReportedSerieIssueDeleted(serie_issue)).unwrap(),
        ]
    );

    // A report stays when its reporter goes.
    let again = server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": chapter, "problemId": problem })),
        )
        .await;
    assert_eq!(again.status, StatusCode::CREATED);
    let reader_id = owner_of(&server, "reader").await;
    server
        .call(Method::DELETE, &format!("/api/users/{reader_id}"), Some(token), None)
        .await;
    let listed = server.issues(token, "chapters/reported").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["userId"], json!(null));
}

pub(crate) async fn owner_of(server: &Server, username: &str) -> i64 {
    let username = username.to_owned();
    server
        .db
        .run(move |c| {
            users::table
                .filter(users::username.eq(username))
                .select(users::id)
                .first(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn issues_are_listed_only_for_the_series_a_reader_may_see() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server.enable_issues(&owner.access_token).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadAllIssues])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    for serie in [open, hidden] {
        let chapter = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
        server
            .db
            .run(move |c| {
                diesel::update(chapters::table.find(chapter))
                    .set(chapters::min_page_width.eq(5))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
    server.set_min_chapter_width(&owner.access_token, 800).await;
    assert_eq!(server.issues(&owner.access_token, "chapters/automatic").await.len(), 2);
    assert_eq!(server.issues(&kid.access_token, "chapters/automatic").await.len(), 1);
}

#[tokio::test]
async fn a_serie_is_checked_for_missing_chapters_and_its_description_after_an_edit() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    server.add_chapter(serie, 3, &[("1.png", png(10, 10))]).await;

    // An empty description is shorter than the minimum, and chapter 2 is missing.
    let edit = |description: &str| {
        let mut body = serie_update("Serie");
        body["description"] = json!(description);
        body
    };
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{serie}"),
            Some(&token),
            Some(edit("")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    // MissingChapter 3, DescriptionTooShort 4.
    assert_eq!(server.serie_problems(&token, serie, &[3, 4]).await, [3, 4]);

    let long = "d".repeat(150);
    server
        .call(
            Method::PUT,
            &format!("/api/series/{serie}"),
            Some(&token),
            Some(edit(&long)),
        )
        .await;
    assert_eq!(server.serie_problems(&token, serie, &[3]).await, [3]);

    // Changing the limits checks every serie again from the database.
    let settings = SettingsDataDto {
        max_description_length: 100,
        ..SettingsDataDto::default()
    };
    server
        .call(
            Method::PUT,
            "/api/settings",
            Some(&token),
            Some(serde_json::to_value(settings).unwrap()),
        )
        .await;
    assert_eq!(server.serie_problems(&token, serie, &[3, 5]).await, [3, 5]);
}

#[tokio::test]
async fn deleting_a_chapter_checks_its_serie_for_missing_chapters_again() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let second = server.add_chapter(serie, 2, &[("1.png", png(10, 10))]).await;
    let third = server.add_chapter(serie, 3, &[("1.png", png(10, 10))]).await;

    for (chapter, problems) in [(second, &[3, 4][..]), (third, &[4])] {
        let uri = format!("/api/chapters/{chapter}");
        let answer = server.call(Method::DELETE, &uri, Some(&token), None).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        assert_eq!(server.serie_problems(&token, serie, problems).await, problems);
    }
}

#[tokio::test]
async fn a_missing_chapter_issue_names_the_chapters_and_follows_them() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let owner_id = owner_of(&server, "owner").await;
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;

    // Whether the readers are told, and the ranges missing, after each upload.
    let steps = [
        (1, false, json!(null)),
        (5, true, json!([{"first": 2, "last": 4}])),
        (3, true, json!([{"first": 2, "last": 2}, {"first": 4, "last": 4}])),
        // The next one: the same are missing.
        (6, false, json!([{"first": 2, "last": 2}, {"first": 4, "last": 4}])),
    ];
    let changed = serde_json::to_value(Notification::AutomaticSerieIssuesChanged(
        IssueSerieAutomaticType::MissingChapter,
    ))
    .unwrap();
    for (number, told, missing) in steps {
        let fields = [("serieId", serie.to_string()), ("number", number.to_string())];
        let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
        assert_eq!(added.status, StatusCode::CREATED);
        server
            .hub
            .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
        let pushed = events(&mut socket).await;
        assert_eq!(pushed.contains(&changed), told, "chapter {number}");

        let issues = server.issues(&token, "series/automatic").await;
        let issue = issues.iter().find(|issue| issue["problem"] == 3);
        let found = issue.map_or(json!(null), |issue| issue["missingChapters"].clone());
        assert_eq!(found, missing, "chapter {number}");
        let others = issues.iter().filter(|issue| issue["problem"] != 3);
        assert!(others.into_iter().all(|issue| issue.get("missingChapters").is_none()));
    }
}

#[tokio::test]
async fn a_serie_that_begins_at_chapter_0_misses_only_the_chapters_after_it() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    for number in [0, 1, 2] {
        server.add_chapter(serie, number, &[("1.png", png(10, 10))]).await;
    }
    let third = server.add_chapter(serie, 3, &[("1.png", png(10, 10))]).await;
    let fourth = server.add_chapter(serie, 4, &[("1.png", png(10, 10))]).await;

    // Without chapter 3 it holds 0, 1, 2 and 4: as many chapters as its highest number, yet one is missing.
    for (chapter, problems) in [(third, &[3, 4][..]), (fourth, &[4])] {
        let uri = format!("/api/chapters/{chapter}");
        let answer = server.call(Method::DELETE, &uri, Some(&token), None).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        assert_eq!(server.serie_problems(&token, serie, problems).await, problems);
    }
}

#[tokio::test]
async fn an_upload_tells_the_readers_of_issues_what_changed() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    server.set_min_chapter_width(&token, 600).await;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let owner_id = owner_of(&server, "owner").await;
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;

    // The pages are 40 pixels wide, chapter 1 is missing and the description is empty.
    let fields = [("serieId", serie.to_string()), ("number", "2".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(added.status, StatusCode::CREATED);
    // Nothing changes for a replacement alike.
    let replaced = post_chapter(&server, "/api/chapters/replacements", &token, &fields, 1).await;
    assert_eq!(replaced.status, StatusCode::OK);
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    let pushed: Vec<Value> = events(&mut socket)
        .await
        .into_iter()
        .filter(|event| event["type"].as_str().unwrap().starts_with("Automatic"))
        .collect();
    let expected = [
        Notification::AutomaticChapterIssuesChanged(IssueChapterAutomaticType::ImageTooSmall),
        Notification::AutomaticSerieIssuesChanged(IssueSerieAutomaticType::MissingChapter),
        Notification::AutomaticSerieIssuesChanged(IssueSerieAutomaticType::DescriptionTooShort),
    ]
    .map(|notification| serde_json::to_value(notification).unwrap());
    assert_eq!(pushed, expected);
}

#[tokio::test]
async fn a_new_serie_has_a_short_description_and_no_missing_chapter() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let created = server
        .call(
            Method::POST,
            "/api/series",
            Some(&token),
            Some(json!({ "title": "Serie" })),
        )
        .await;
    let serie: i64 = created.json();
    // DescriptionTooShort 4.
    assert_eq!(server.serie_problems(&token, serie, &[4]).await, [4]);
}

#[tokio::test]
async fn a_poster_raises_and_clears_its_issues() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let uri = format!("/api/series/{serie}/poster");

    // The settings changing checks every serie: this one has no poster. PosterMissing is 1.
    let settings = SettingsDataDto {
        min_poster_width: 100,
        max_poster_width: 700,
        ..SettingsDataDto::default()
    };
    let put = |settings: SettingsDataDto| {
        server.call(
            Method::PUT,
            "/api/settings",
            Some(&token),
            Some(serde_json::to_value(settings).unwrap()),
        )
    };
    assert_eq!(put(settings).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[1]).await, [1]);

    // 40 pixels wide is under the minimum: PosterTooSmall is 2.
    let created = upload(&server, &uri, &token, &picture(40, 60, ImageFormat::Webp), true).await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(server.serie_problems(&token, serie, &[2]).await, [2]);

    // Lowering the minimum clears it from the stored width.
    let lowered = SettingsDataDto {
        min_poster_width: 30,
        ..settings
    };
    assert_eq!(put(lowered).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[]).await, Vec::<i64>::new());

    // A file damaged on the disk is no poster: PosterMissing is 1.
    std::fs::write(
        server.save_point.join(serie.to_string()).join("poster"),
        b"not an image",
    )
    .unwrap();
    let again = SettingsDataDto {
        min_poster_width: 31,
        max_poster_width: 600,
        ..lowered
    };
    assert_eq!(put(again).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[1]).await, [1]);
}

#[tokio::test]
async fn a_poster_tells_the_readers_of_issues_what_changed() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let uri = format!("/api/series/{serie}/poster");
    let settings = SettingsDataDto {
        min_poster_width: 100,
        ..SettingsDataDto::default()
    };
    // The serie has no poster.
    let put = server
        .call(
            Method::PUT,
            "/api/settings",
            Some(&token),
            Some(serde_json::to_value(settings).unwrap()),
        )
        .await;
    assert_eq!(put.status, StatusCode::OK);
    let owner_id = owner_of(&server, "owner").await;
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;

    // 40 pixels wide is under the minimum. The same picture again changes nothing, a wider one clears it.
    for width in [40, 40, 120] {
        let sent = upload(&server, &uri, &token, &picture(width, 60, ImageFormat::Webp), false).await;
        assert!(sent.status.is_success());
    }
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    let pushed: Vec<Value> = events(&mut socket)
        .await
        .into_iter()
        .filter(|event| event["type"].as_str().unwrap().starts_with("Automatic"))
        .collect();
    let expected = [
        IssueSerieAutomaticType::PosterMissing,
        IssueSerieAutomaticType::PosterTooSmall,
        IssueSerieAutomaticType::PosterTooSmall,
    ]
    .map(|problem| serde_json::to_value(Notification::AutomaticSerieIssuesChanged(problem)).unwrap());
    assert_eq!(pushed, expected);
}
