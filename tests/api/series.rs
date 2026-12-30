use std::time::Duration;

use axum::body::Body;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::LatestChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::ReadDto;
use manax_library::dto::serie::SerieDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::alternative_titles;
use manax_server::schema::chapters;
use manax_server::schema::reads;
use manax_server::schema::save_points;
use manax_server::schema::series;
use serde_json::Value;
use serde_json::json;
use tower::ServiceExt;

use crate::common::{PASSWORD, Server, png};
use crate::push::{connect, events, next};

impl Server {
    pub(crate) async fn set_feature(&self, token: &str, feature: FeatureType, on: bool) {
        let answer = self
            .call(
                Method::PUT,
                &format!("/api/features/{}", feature as i32),
                Some(token),
                Some(json!(on)),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    pub(crate) async fn serie(&self, token: &str, id: i64) -> SerieDto {
        self.call(Method::GET, &format!("/api/series/{id}"), Some(token), None)
            .await
            .json()
    }

    pub(crate) async fn search(&self, token: &str, search: Value) -> Vec<i64> {
        self.call(Method::POST, "/api/series/search", Some(token), Some(search))
            .await
            .json()
    }

    pub(crate) async fn add_read(&self, chapter_id: i64, user_id: i64, page: i64) {
        self.db
            .run(move |c| {
                diesel::insert_into(reads::table)
                    .values((
                        reads::chapter_id.eq(chapter_id),
                        reads::user_id.eq(user_id),
                        reads::page.eq(page),
                        reads::date.eq(chrono::Utc::now()),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

/// A `SerieUpdateDto` with only a title and status, the rest left to the caller.
pub(crate) fn serie_update(title: &str) -> Value {
    json!({ "title": title, "status": 0, "tagIds": [], "persons": [] })
}

#[tokio::test]
async fn series_are_created_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    server
        .call(Method::POST, "/api/series", Some(token), Some(json!({ "title": "  " })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);
    let answer = server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "One" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let id: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/series/{id}"));
    let folder = server.save_point.join(id.to_string());
    assert!(folder.is_dir());
    let created = server.serie(token, id).await;
    assert_eq!(created.title, "One");
    assert_eq!(created.chapter_count, 0);

    let mut update = serie_update("One, edited");
    update["description"] = json!("About one");
    update["status"] = json!(2);
    update["isAgeRatingManual"] = json!(true);
    update["ageRatingId"] = json!(teen);
    update["libraryId"] = json!(9999);
    update["alternativeTitles"] = json!([
        { "name": " Uno ", "language": " es " },
        { "name": "  ", "language": "fr" }
    ]);
    update["creation"] = json!("2020-01-02T03:04:05Z");
    let answer = server
        .call(Method::PUT, &format!("/api/series/{id}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.serie(token, id).await;
    assert_eq!(updated.title, "One, edited");
    assert_eq!(updated.description, "About one");
    assert_eq!(updated.status as i32, 2);
    assert_eq!(updated.library_id, None);
    assert_eq!(updated.age_rating_id, Some(teen));
    assert!(updated.is_age_rating_manual);
    assert_eq!(updated.creation.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    assert_eq!(
        updated
            .alternative_titles
            .iter()
            .map(|t| (t.name.as_str(), t.language.as_str()))
            .collect::<Vec<_>>(),
        [("Uno", "es")]
    );

    server
        .call(
            Method::PUT,
            &format!("/api/series/{id}"),
            Some(token),
            Some(serie_update(" ")),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);
    server
        .call(Method::PUT, "/api/series/9999", Some(token), Some(serie_update("x")))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    std::fs::write(folder.join("poster"), png(2, 2)).unwrap();
    let answer = server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(!folder.exists());
    server
        .call(Method::GET, &format!("/api/series/{id}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    server
        .db
        .run(|c| diesel::delete(save_points::table).execute(c).map_err(DbError::from))
        .await
        .unwrap();
    server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "Two" })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NoSavePointAvailable);
}

#[tokio::test]
async fn a_held_serie_folder_answers_busy() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Busy", None).await;
    let _held = server.folders.hold(serie).await.unwrap();
    server
        .call(
            Method::DELETE,
            &format!("/api/series/{serie}"),
            Some(&owner.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
}

#[tokio::test]
async fn hidden_series_are_neither_shown_nor_changed_through_links() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::RelatedSeries, true).await;
    let one = server.add_serie("One", None).await;
    let two = server.add_serie("Two", None).await;
    let three = server.add_serie("Three", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;

    let mut conflicting = serie_update("One");
    conflicting["relations"] = json!([
        { "relatedSerieId": two, "relationType": 1 },
        { "relatedSerieId": two, "relationType": 0 }
    ]);
    server
        .call(
            Method::PUT,
            &format!("/api/series/{one}"),
            Some(token),
            Some(conflicting),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);

    let mut update = serie_update("One");
    update["relations"] = json!([
        { "relatedSerieId": two, "relationType": 1 },
        { "relatedSerieId": adult, "relationType": 2 },
        { "relatedSerieId": 9999, "relationType": 2 },
        { "relatedSerieId": one, "relationType": 2 }
    ]);
    update["similarSerieIds"] = json!([three, adult, 9999, one]);
    let answer = server
        .call(Method::PUT, &format!("/api/series/{one}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let seen = server.serie(token, one).await;
    assert_eq!(
        seen.relations
            .iter()
            .map(|r| (r.related_serie_id, r.relation_type as i32))
            .collect::<Vec<_>>(),
        [(two, 1), (adult, 2)]
    );
    assert_eq!(seen.similar_serie_ids, [three, adult]);
    // Symmetric, stored once.
    assert_eq!(server.serie(token, three).await.similar_serie_ids, [one]);
    // Two gets the inverse of its relation.
    assert_eq!(relations_of(&server, token, two).await, [(one, 0)]);

    // An editor who cannot see the adult serie neither sees nor removes its links.
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadSeries,
                Permission::WriteSeries,
                Permission::DeleteSeries,
                Permission::ReadChapters,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let kid_view = server.serie(&kid.access_token, one).await;
    assert_eq!(kid_view.relations.len(), 1);
    assert_eq!(kid_view.similar_serie_ids, [three]);
    let looked_up: Vec<SerieDto> = server
        .call(
            Method::POST,
            "/api/series/lookup",
            Some(&kid.access_token),
            Some(json!([one])),
        )
        .await
        .json();
    assert_eq!(looked_up[0].similar_serie_ids, [three]);
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{one}"),
            Some(&kid.access_token),
            Some(serie_update("One")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let after = server.serie(token, one).await;
    assert_eq!(
        after.relations.iter().map(|r| r.related_serie_id).collect::<Vec<_>>(),
        [adult]
    );
    assert_eq!(after.similar_serie_ids, [adult]);
    assert!(relations_of(&server, token, two).await.is_empty());
    assert_eq!(relations_of(&server, token, adult).await, [(one, 3)]);
    assert!(server.serie(token, three).await.similar_serie_ids.is_empty());
    for (method, path) in [
        (Method::GET, format!("/api/series/{adult}/chapter-numbers")),
        (Method::DELETE, format!("/api/series/{adult}")),
    ] {
        server
            .call(method, &path, Some(&kid.access_token), None)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    server
        .call(
            Method::PUT,
            &format!("/api/series/{adult}"),
            Some(&kid.access_token),
            Some(serie_update("Adult")),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // The relations alone.
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([{ "relatedSerieId": one, "relationType": 0 }])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let two_seen = server.serie(token, two).await;
    assert_eq!(two_seen.relations[0].related_serie_id, one);
    assert_eq!(two_seen.title, "Two");
    server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([
                { "relatedSerieId": one, "relationType": 0 },
                { "relatedSerieId": one, "relationType": 1 }
            ])),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);

    // Feature off: the relations endpoint is refused and an update leaves the links alone.
    server.set_feature(token, FeatureType::RelatedSeries, false).await;
    server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([])),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{two}"),
            Some(token),
            Some(serie_update("Two")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie(token, two).await.relations.len(), 1);

    // Deleting a serie drops the links to it.
    server
        .call(Method::DELETE, &format!("/api/series/{adult}"), Some(token), None)
        .await;
    assert_eq!(relations_of(&server, token, one).await, [(two, 1)]);
    assert!(server.serie(token, one).await.similar_serie_ids.is_empty());
}

#[tokio::test]
async fn search_applies_every_filter_to_visible_series_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let owner_id = owner.user.id;
    let library = server.add_library("Everyone").await;
    let teen = server.rating("Teen").await;
    let alpha = server.add_serie("Alpha 50%", None).await;
    let beta = server.add_serie("Beta", Some("Teen")).await;
    let gamma = server.add_serie("Gamma", None).await;
    let adult = server.add_serie("Alpha adult", Some("Adult")).await;
    server
        .db
        .run(move |c| {
            diesel::update(series::table.find(alpha))
                .set((series::library_id.eq(library), series::status.eq(1)))
                .execute(c)?;
            diesel::update(series::table.find(gamma))
                .set(series::description.eq("about ALPHA"))
                .execute(c)?;
            diesel::insert_into(alternative_titles::table)
                .values((
                    alternative_titles::serie_id.eq(beta),
                    alternative_titles::name.eq("alphabet"),
                    alternative_titles::language.eq("en"),
                ))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let alpha_1 = server
        .add_chapter(alpha, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    let alpha_2 = server.add_chapter(alpha, 2, &[("0.png", png(1, 1))]).await;
    let beta_1 = server
        .add_chapter(beta, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    server.add_read(alpha_1, owner_id, 1).await;
    server.add_read(alpha_2, owner_id, 0).await;
    server.add_read(beta_1, owner_id, 0).await;

    assert_eq!(server.search(token, json!({})).await, [alpha, beta, gamma, adult]);
    assert_eq!(
        server.search(token, json!({ "query": " alpha " })).await,
        [alpha, beta, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "query": "50%" })).await, [alpha]);
    assert!(server.search(token, json!({ "query": "a_p" })).await.is_empty());
    assert_eq!(
        server.search(token, json!({ "includedLibraries": [library] })).await,
        [alpha]
    );
    assert_eq!(
        server.search(token, json!({ "excludedLibraries": [library] })).await,
        [beta, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "includedStatuses": [1] })).await, [alpha]);
    assert_eq!(server.search(token, json!({ "excludedStatuses": [0] })).await, [alpha]);
    assert_eq!(
        server.search(token, json!({ "includedAgeRatings": [teen] })).await,
        [beta]
    );
    assert_eq!(
        server.search(token, json!({ "excludedAgeRatings": [teen] })).await,
        [alpha, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "minChapters": 2 })).await, [alpha]);
    assert_eq!(server.search(token, json!({ "maxChapters": 0 })).await, [gamma, adult]);
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [2] })).await,
        [alpha]
    );
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [1] })).await,
        [beta]
    );
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [0] })).await,
        [gamma, adult]
    );
    server.set_feature(token, FeatureType::Ranks, true).await;
    // Nothing ranked: the included rank matches nothing, the excluded one nothing out.
    assert!(server.search(token, json!({ "includedRanks": [1] })).await.is_empty());
    assert_eq!(server.search(token, json!({ "excludedRanks": [1] })).await.len(), 4);

    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadSeries,
                Permission::ReadChapters,
                Permission::ReadChapterRead,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    assert_eq!(
        server.search(&kid.access_token, json!({ "query": "alpha" })).await,
        [alpha, gamma]
    );
    // The reads counted are the caller's own.
    assert_eq!(
        server
            .search(&kid.access_token, json!({ "includedReadStatuses": [0] }))
            .await,
        [alpha, gamma]
    );
}

/// A filter on what the caller may not read would tell which series hold it.
#[tokio::test]
async fn a_search_ignores_the_filters_on_what_the_caller_may_not_read() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let one = server.add_serie("One", None).await;
    let two = server.add_serie("Two", None).await;
    let library = server.add_shelf("Shelf", &[one]).await;
    let tag = server.add_tag("Fantasy", &[one]).await;
    let (_, person) = server.add_credit("Lovelace", "", "author", &[one]).await;
    let rating = server.rating("Teen").await;
    server.set_feature(&token, FeatureType::Ranks, true).await;

    // Each filter keeps other series than both, one way or the other, once its permissions are held.
    let filters = [
        (
            vec![Permission::ReadLibraries],
            Some(FeatureType::AgeRating),
            json!({ "includedLibraries": [library] }),
            json!({ "excludedLibraries": [library] }),
        ),
        (
            vec![Permission::ReadTags],
            None,
            json!({ "includedTags": [tag] }),
            json!({ "excludedTags": [tag] }),
        ),
        (
            vec![Permission::ReadPersons],
            Some(FeatureType::Persons),
            json!({ "includedPersons": [person] }),
            json!({ "excludedPersons": [person] }),
        ),
        (
            vec![Permission::ReadAgeRatings],
            Some(FeatureType::AgeRating),
            json!({ "includedAgeRatings": [rating] }),
            json!({ "includedAgeRatings": [rating] }),
        ),
        (
            vec![Permission::ReadRanks],
            Some(FeatureType::Ranks),
            json!({ "includedRanks": [1] }),
            json!({ "includedRanks": [1] }),
        ),
        (
            vec![Permission::ReadChapters, Permission::ReadChapterRead],
            None,
            json!({ "includedReadStatuses": [2] }),
            json!({ "includedReadStatuses": [1] }),
        ),
    ];
    let every: Vec<Permission> = filters.iter().flat_map(|filter| filter.0.clone()).collect();
    for (index, (needed, feature, included, excluded)) in filters.into_iter().enumerate() {
        let without: Vec<Permission> = every
            .iter()
            .copied()
            .filter(|permission| *permission != needed[0])
            .chain([Permission::ReadSeries])
            .collect();
        let with: Vec<Permission> = needed.iter().copied().chain([Permission::ReadSeries]).collect();
        let (refused, allowed) = (format!("refused{index}"), format!("allowed{index}"));
        server.add_user(&refused, PASSWORD, "Adult", &without).await;
        server.add_user(&allowed, PASSWORD, "Adult", &with).await;
        let refused = server.sign_in(&refused, PASSWORD).await.access_token;
        let allowed = server.sign_in(&allowed, PASSWORD).await.access_token;
        for filter in [included, excluded] {
            assert_eq!(server.search(&refused, filter.clone()).await, [one, two], "{filter}");
            assert_ne!(server.search(&allowed, filter.clone()).await, [one, two], "{filter}");
            // Libraries have no feature: they are filtered on whatever is off.
            if let Some(feature) = feature {
                server.set_feature(&token, feature, false).await;
                let found = server.search(&allowed, filter.clone()).await;
                assert_eq!(found == [one, two], needed != [Permission::ReadLibraries], "{filter}");
                server.set_feature(&token, feature, true).await;
            }
        }
    }
}

#[tokio::test]
async fn chapter_numbers_reads_and_banners() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let serie = server.add_serie("One", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let second = server.add_chapter(serie, 2, &[("0.png", png(1, 1))]).await;
    let first = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    server.add_read(second, owner.user.id, 0).await;
    server.add_read(first, owner.user.id, 0).await;
    let kid_id = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadSeries,
                Permission::ReadChapters,
                Permission::ReadChapterRead,
            ],
        )
        .await;
    server.add_read(first, kid_id, 0).await;

    let numbers: Vec<u32> = server
        .call(
            Method::GET,
            &format!("/api/series/{serie}/chapter-numbers"),
            Some(token),
            None,
        )
        .await
        .json();
    assert_eq!(numbers, [1, 2]);
    let reads: Vec<ReadDto> = server
        .call(Method::GET, &format!("/api/series/{serie}/reads"), Some(token), None)
        .await
        .json();
    assert_eq!(
        reads.iter().map(|r| (r.chapter_id, r.user_id)).collect::<Vec<_>>(),
        [(first, owner.user.id), (second, owner.user.id)]
    );

    server
        .call(Method::GET, &format!("/api/series/{serie}/banner"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieHasNoBanner);
    std::fs::write(server.save_point.join(serie.to_string()).join("banner"), png(3, 1)).unwrap();
    let answer = server
        .call(Method::GET, &format!("/api/series/{serie}/banner"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), png(3, 1).as_slice());

    let kid = server.sign_in("kid", PASSWORD).await;
    for path in ["chapter-numbers", "reads", "banner"] {
        server
            .call(
                Method::GET,
                &format!("/api/series/{adult}/{path}"),
                Some(&kid.access_token),
                None,
            )
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    server
        .call(Method::GET, "/api/series/9999/reads", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
}

#[tokio::test]
async fn serie_edits_need_their_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("One", None).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    for (method, path, body) in [
        (Method::POST, "/api/series".to_owned(), Some(json!({ "title": "x" }))),
        (Method::PUT, format!("/api/series/{serie}"), Some(serie_update("x"))),
        (Method::PUT, format!("/api/series/{serie}/relations"), Some(json!([]))),
        (Method::DELETE, format!("/api/series/{serie}"), None),
        (Method::GET, format!("/api/series/{serie}/reads"), None),
        (Method::GET, format!("/api/series/{serie}/chapter-numbers"), None),
    ] {
        server
            .call(method, &path, Some(&reader.access_token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn serie_events_name_the_series_changed() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::RelatedSeries, true).await;
    let other = server.add_serie("Other", None).await;
    let reader_id = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let address = server.listen().await;
    let mut socket = connect(address, &server.sign_in("reader", PASSWORD).await.access_token).await;

    let id: i64 = server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "New" })),
        )
        .await
        .json();
    match next(&mut socket).await {
        Some(Notification::SerieCreated(serie)) => assert_eq!(serie.id, id),
        event => panic!("{event:?}"),
    }
    let mut update = serie_update("New");
    update["similarSerieIds"] = json!([other]);
    server
        .call(Method::PUT, &format!("/api/series/{id}"), Some(token), Some(update))
        .await;
    // The series of one update go out in id order.
    for expected in [other, id] {
        match next(&mut socket).await {
            Some(Notification::SerieUpdated(serie)) => assert_eq!(serie.id, expected),
            event => panic!("{event:?}"),
        }
    }
    server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await;
    server
        .hub
        .notify(Audience::User(reader_id), Notification::PersonDeleted(0));
    let rest = events(&mut socket).await;
    assert_eq!(rest, [json!({ "type": "SerieDeleted", "payload": id })]);
}

/// Sends the request and drops it as soon as the row it deletes is gone, as when the client gives up.
async fn give_up_once_deleted(
    server: &Server,
    token: &str,
    uri: &str,
    count: impl Fn(&mut SqliteConnection) -> i64 + Copy + Send + 'static,
) {
    let request = Request::delete(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let mut answer = Box::pin(server.app.clone().oneshot(request));
    loop {
        let _ = futures_util::poll!(&mut answer);
        let left = server
            .db
            .run(move |connection| Ok::<_, DbError>(count(connection)))
            .await
            .unwrap();
        if left == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn a_deletion_whose_client_gave_up_still_removes_the_files_and_tells() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let folder = server.save_point.join(serie.to_string());
    let files = || std::fs::read_dir(&folder).unwrap().count();
    assert_eq!(files(), 1);
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;

    let uri = format!("/api/chapters/{chapter}");
    give_up_once_deleted(&server, &token, &uri, |connection| {
        chapters::table.count().get_result(connection).unwrap()
    })
    .await;
    while !matches!(next(&mut socket).await, Some(Notification::ChapterRemoved(id)) if id == chapter) {}
    assert_eq!(files(), 0);

    let uri = format!("/api/series/{serie}");
    give_up_once_deleted(&server, &token, &uri, |connection| {
        series::table.count().get_result(connection).unwrap()
    })
    .await;
    while !matches!(next(&mut socket).await, Some(Notification::SerieDeleted(id)) if id == serie) {}
    assert!(!folder.exists());
}

/// The relations of the serie: the related one and the type.
async fn relations_of(server: &Server, token: &str, serie: i64) -> Vec<(i64, i32)> {
    let relations = server.serie(token, serie).await.relations;
    relations
        .iter()
        .map(|relation| (relation.related_serie_id, relation.relation_type as i32))
        .collect()
}

#[tokio::test]
async fn a_relation_changes_on_both_series_at_once() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::RelatedSeries, true).await;
    let one = server.add_serie("One", None).await;
    let two = server.add_serie("Two", None).await;
    let three = server.add_serie("Three", None).await;
    let set = async |serie: i64, relations: Value| {
        let uri = format!("/api/series/{serie}/relations");
        let answer = server.call(Method::PUT, &uri, Some(token), Some(relations)).await;
        assert_eq!(answer.status, StatusCode::OK);
    };
    set(two, json!([{ "relatedSerieId": three, "relationType": 1 }])).await;
    let address = server.listen().await;
    let mut socket = connect(address, token).await;

    // A side story: the other serie is told it has a main story, and keeps its own relations.
    set(one, json!([{ "relatedSerieId": two, "relationType": 2 }])).await;
    assert_eq!(relations_of(&server, token, two).await, [(one, 3), (three, 1)]);
    server
        .hub
        .notify(Audience::User(owner.user.id), Notification::PersonDeleted(0));
    let mut updated: Vec<i64> = events(&mut socket)
        .await
        .iter()
        .filter(|event| event["type"] == "SerieUpdated")
        .filter_map(|event| event["payload"]["id"].as_i64())
        .collect();
    updated.sort_unstable();
    assert_eq!(updated, [one, two]);

    // Its main story instead: which inverse is not known, so the contradicting one goes and none is chosen.
    set(one, json!([{ "relatedSerieId": two, "relationType": 3 }])).await;
    assert_eq!(relations_of(&server, token, two).await, [(three, 1)]);
    // Answered by the editor, and kept on both sides.
    set(
        two,
        json!([{ "relatedSerieId": three, "relationType": 1 }, { "relatedSerieId": one, "relationType": 4 }]),
    )
    .await;
    assert_eq!(relations_of(&server, token, one).await, [(two, 3)]);
    assert_eq!(relations_of(&server, token, two).await, [(one, 4), (three, 1)]);

    set(one, json!([])).await;
    assert_eq!(relations_of(&server, token, two).await, [(three, 1)]);
}

#[tokio::test]
async fn series_are_listed_by_the_chapter_they_got_last() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    server.add_serie("Empty", None).await;
    server.add_chapter(first, 1, &[]).await;
    server.add_chapter(second, 7, &[]).await;
    server.add_chapter(hidden, 1, &[]).await;
    // Added after the others, though its number is lower than the one held.
    server.add_chapter(first, 5, &[]).await;
    server.add_chapter(first, 2, &[]).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadSeries, Permission::ReadChapters],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let latest = async |token: &str, query: &str| -> Vec<(i64, u32)> {
        let answer = server
            .call(
                Method::GET,
                &format!("/api/series/latest-chapters{query}"),
                Some(token),
                None,
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer
            .json::<Vec<LatestChapterDto>>()
            .into_iter()
            .map(|latest| (latest.serie_id, latest.number))
            .collect()
    };

    assert_eq!(latest(&owner, "").await, [(first, 2), (hidden, 1), (second, 7)]);
    assert_eq!(latest(&owner, "?count=1").await, [(first, 2)]);
    assert_eq!(latest(&kid, "").await, [(first, 2), (second, 7)]);
}

#[tokio::test]
async fn a_new_serie_does_not_get_a_folder_left_by_another() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let first = server.add_serie("First", None).await;
    // As a restore brings back those of series created after its snapshot. An empty one gives nothing away.
    let folder = |id: i64| server.save_point.join(id.to_string());
    std::fs::create_dir(folder(first + 1)).unwrap();
    std::fs::write(folder(first + 1).join("poster"), b"left").unwrap();
    std::fs::create_dir(folder(first + 2)).unwrap();
    let created: i64 = server
        .call(
            Method::POST,
            "/api/series",
            Some(&token),
            Some(json!({ "title": "New" })),
        )
        .await
        .json();
    assert_eq!(created, first + 2);
    assert_eq!(std::fs::read(folder(first + 1).join("poster")).unwrap(), b"left");
}
