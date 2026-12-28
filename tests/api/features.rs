use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::feature::Feature;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::user::UserRole;
use manax_library::notification::Notification;
use manax_server::features::Features;
use manax_server::hub::Audience;
use serde_json::json;

use crate::common::{PASSWORD, Server};
use crate::opds::{ATOM_ACQUISITION, ATOM_NAVIGATION};
use crate::persons::credit;
use crate::push::{connect, events};
use crate::uploads::{picture, upload};

#[tokio::test]
async fn features_are_listed_and_set() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadFeatures])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let address = server.listen().await;
    let mut socket = connect(address, &reader.access_token).await;

    let features: Vec<Feature> = server
        .call(Method::GET, "/api/features", Some(&reader.access_token), None)
        .await
        .json();
    assert_eq!(
        features.iter().map(|f| (f.key as i32, f.value)).collect::<Vec<_>>(),
        [
            (0, false),
            (1, false),
            (2, false),
            (3, true),
            (4, false),
            (5, true),
            (6, true),
            (7, true),
            (8, true),
            (9, true),
            (10, false),
            (11, false),
        ]
    );
    server
        .call(
            Method::PUT,
            "/api/features/0",
            Some(&reader.access_token),
            Some(json!(true)),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);

    let answer = server
        .call(
            Method::PUT,
            "/api/features/0",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .call(
            Method::PUT,
            "/api/features/RelatedSeries",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .call(
            Method::PUT,
            "/api/features",
            Some(&owner.access_token),
            Some(json!([{"key": 0, "value": true}, {"key": 2, "value": true}])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(
            Method::PUT,
            "/api/features/12",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidFeatureData);
    server
        .call(
            Method::PUT,
            "/api/features",
            Some(&owner.access_token),
            Some(json!([{"key": 1, "value": true}, {"key": 12, "value": true}])),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidFeatureData);

    let features: Vec<Feature> = server
        .call(Method::GET, "/api/features", Some(&owner.access_token), None)
        .await
        .json();
    assert_eq!(
        features.iter().map(|f| (f.key as i32, f.value)).collect::<Vec<_>>(),
        [
            (0, true),
            (1, false),
            (2, true),
            (3, true),
            (4, true),
            (5, true),
            (6, true),
            (7, true),
            (8, true),
            (9, true),
            (10, false),
            (11, false),
        ]
    );
    let stored = Features::load(server.dir.path()).unwrap();
    assert!(stored.is_enabled(FeatureType::Ranks) && !stored.is_enabled(FeatureType::AutomaticIssues));

    // Only the changes go out: Ranks was on already in the list.
    server
        .hub
        .notify(Audience::User(reader.user.id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            json!({"type": "FeatureModified", "payload": {"key": 0, "value": true}}),
            json!({"type": "FeatureModified", "payload": {"key": 4, "value": true}}),
            json!({"type": "FeatureModified", "payload": {"key": 2, "value": true}}),
        ]
    );
}

/// Turning a feature on or off is the owner's alone: an admin is not enough, or a caller could turn off the age rating
/// that hides series from them.
#[tokio::test]
async fn only_the_owner_sets_features() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let admin = server
        .add_user(
            "admin",
            PASSWORD,
            "Teen",
            &[Permission::ReadFeatures, Permission::ReadSeries],
        )
        .await;
    server.set_role(admin, UserRole::Admin).await;
    let token = server.sign_in("admin", PASSWORD).await.access_token;

    server
        .call(
            Method::PUT,
            &format!("/api/features/{}", FeatureType::AgeRating as i32),
            Some(&token),
            Some(json!(false)),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(
            Method::PUT,
            "/api/features",
            Some(&token),
            Some(json!([{"key": FeatureType::AgeRating as i32, "value": false}])),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    assert!(server.state.features.is_enabled(FeatureType::AgeRating));
    server
        .call(Method::GET, &format!("/api/series/{hidden}"), Some(&token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    server
        .set_feature(&owner.access_token, FeatureType::AgeRating, false)
        .await;
    assert!(!server.state.features.is_enabled(FeatureType::AgeRating));
}

#[tokio::test]
async fn turning_off_age_rating_shows_every_serie() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let unrated = server.add_serie("Unrated", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadSeries])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let seen: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&kid.access_token), None)
        .await
        .json();
    assert_eq!(seen, [unrated]);

    let answer = server
        .call(
            Method::PUT,
            "/api/features/3",
            Some(&owner.access_token),
            Some(json!(false)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let seen: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&kid.access_token), None)
        .await
        .json();
    assert_eq!(seen, [unrated, adult]);
    let serie: SerieDto = server
        .call(
            Method::GET,
            &format!("/api/series/{adult}"),
            Some(&kid.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(serie.id, adult);
}

#[tokio::test]
async fn turning_off_persons_hides_them_and_the_credits_of_series() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let person = server.create_person(token, "One").await;
    let credited = server.add_serie("Credited", None).await;
    let other = server.add_serie("Other", None).await;
    server.credit(credited, person, author).await;
    server.add_reader("reader", "Adult").await;
    server.set_feature(token, FeatureType::Persons, false).await;

    for (method, uri, body) in [
        (Method::GET, "/api/persons".to_owned(), None),
        (
            Method::POST,
            "/api/persons".to_owned(),
            Some(json!({ "pseudonym": "Two" })),
        ),
        (Method::GET, format!("/api/persons/{person}/poster"), None),
        (Method::DELETE, format!("/api/persons/{person}"), None),
        (Method::GET, "/api/person-roles".to_owned(), None),
        (Method::DELETE, format!("/api/person-roles/{author}"), None),
    ] {
        server
            .call(method, &uri, Some(token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    }
    upload(
        &server,
        &format!("/api/persons/{person}/poster"),
        token,
        &picture(40, 60, ImageFormat::Webp),
        false,
    )
    .await
    .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);

    // The credits are neither shown, searched nor changed, and come back with the feature.
    assert!(server.serie(token, credited).await.persons.is_empty());
    assert_eq!(
        server.search(token, json!({ "includedPersons": [person] })).await,
        [credited, other]
    );
    assert_eq!(
        server.set_credits(token, credited, json!([])).await.status,
        StatusCode::OK
    );
    server
        .feed("/opds/v1.2/catalog", "reader", ATOM_NAVIGATION)
        .await
        .titles()
        .iter()
        .for_each(|title| assert_ne!(*title, "People"));
    assert_eq!(
        server.opds("/opds/v1.2/persons", "reader").await.status,
        StatusCode::FORBIDDEN
    );
    let feed = server
        .feed(&format!("/opds/v1.2/series/{credited}"), "reader", ATOM_ACQUISITION)
        .await;
    assert!(
        feed.all("author")
            .iter()
            .all(|author| author.all("manax:role").is_empty())
    );
    let filtered = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{person}"),
            "reader",
            ATOM_ACQUISITION,
        )
        .await;
    // Renamed by the update above.
    assert_eq!(filtered.titles(), ["Other", "Serie"]);

    server.set_feature(token, FeatureType::Persons, true).await;
    assert_eq!(server.serie(token, credited).await.persons, [credit(person, author)]);
}

#[tokio::test]
async fn volumes_categories_banners_and_source_plugins_need_their_feature() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    assert_eq!(
        server.create_volume(token, serie, (1, 10), "Vol. 1").await.status,
        StatusCode::CREATED
    );
    let image = picture(40, 60, ImageFormat::Webp);
    let banner = format!("/api/series/{serie}/banner");
    assert_eq!(
        upload(&server, &banner, token, &image, false).await.status,
        StatusCode::CREATED
    );
    for feature in [
        FeatureType::Volumes,
        FeatureType::UserCategories,
        FeatureType::Banners,
        FeatureType::SourcePlugins,
    ] {
        server.set_feature(token, feature, false).await;
    }

    for (method, uri, body) in [
        (Method::GET, format!("/api/series/{serie}/volumes"), None),
        (
            Method::POST,
            "/api/volumes".to_owned(),
            Some(json!({ "serieId": serie, "startIndex": 11, "endIndex": 20, "title": "Vol. 2" })),
        ),
        (Method::GET, "/api/me/categories".to_owned(), None),
        (
            Method::POST,
            "/api/me/categories".to_owned(),
            Some(json!({ "name": "Later" })),
        ),
        (Method::GET, banner.clone(), None),
        (Method::GET, "/api/source-plugins".to_owned(), None),
    ] {
        let answer = server.call(method, &uri, Some(token), body).await;
        assert_eq!(
            (
                answer.status,
                ErrorCode::parse_body(std::str::from_utf8(&answer.body).unwrap())
            ),
            (StatusCode::FORBIDDEN, Some(ErrorCode::FeatureDisabled)),
            "{uri}"
        );
    }
    upload(&server, &banner, token, &image, false)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    // Posters are no banners.
    assert_eq!(
        upload(&server, &format!("/api/series/{serie}/poster"), token, &image, false)
            .await
            .status,
        StatusCode::CREATED
    );

    // What was stored is kept.
    server.set_feature(token, FeatureType::Volumes, true).await;
    server.set_feature(token, FeatureType::Banners, true).await;
    assert_eq!(server.volumes(token, serie).await.len(), 1);
    assert_eq!(
        server.call(Method::GET, &banner, Some(token), None).await.status,
        StatusCode::OK
    );
}

/// Every route gated by a permission with features refuses the owner, who has them all, once those are off.
#[tokio::test]
async fn every_route_of_a_feature_permission_needs_the_feature() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    for feature in FeatureType::ALL {
        server.set_feature(token, *feature, false).await;
    }
    let person = json!({ "firstName": "", "lastName": "", "pseudonym": "One", "description": "" });
    let named = json!({ "name": "One" });
    let rank = json!({ "value": 1, "name": "One" });
    let volume = json!({ "startIndex": 1, "endIndex": 2 });
    let report_chapter = json!({ "chapterId": 1, "problemId": 1 });
    let report_serie = json!({ "serieId": 1, "problemId": 1 });
    let routes = [
        (Method::GET, "/api/ranks", None),
        (Method::POST, "/api/ranks", Some(rank.clone())),
        (Method::PUT, "/api/ranks/1", Some(rank.clone())),
        (Method::DELETE, "/api/ranks/1", None),
        (Method::GET, "/api/me/ranks", None),
        (
            Method::POST,
            "/api/me/ranks",
            Some(json!({ "serieId": 1, "rankId": 1 })),
        ),
        (Method::DELETE, "/api/me/ranks/1", None),
        (Method::GET, "/api/persons", None),
        (Method::POST, "/api/persons", Some(person.clone())),
        (Method::PUT, "/api/persons/1", Some(person)),
        (Method::DELETE, "/api/persons/1", None),
        (Method::GET, "/api/persons/1/poster", None),
        (Method::GET, "/api/person-roles", None),
        (Method::POST, "/api/person-roles", Some(named.clone())),
        (Method::PUT, "/api/person-roles/1", Some(named.clone())),
        (Method::DELETE, "/api/person-roles/1", None),
        (Method::GET, "/api/age-ratings", None),
        (Method::POST, "/api/age-ratings", Some(rank.clone())),
        (Method::PUT, "/api/age-ratings/1", Some(rank)),
        (Method::DELETE, "/api/age-ratings/1", None),
        (Method::GET, "/api/series/1/volumes", None),
        (Method::PUT, "/api/series/1/volumes", Some(json!({}))),
        (
            Method::POST,
            "/api/volumes",
            Some(json!({ "serieId": 1, "startIndex": 1, "endIndex": 2 })),
        ),
        (Method::GET, "/api/volumes/1", None),
        (Method::PUT, "/api/volumes/1", Some(volume)),
        (Method::DELETE, "/api/volumes/1", None),
        (Method::GET, "/api/me/categories", None),
        (Method::POST, "/api/me/categories", Some(named.clone())),
        (Method::PUT, "/api/me/categories/order", Some(json!([]))),
        (Method::PUT, "/api/me/categories/1", Some(named)),
        (Method::DELETE, "/api/me/categories/1", None),
        (Method::PUT, "/api/me/categories/1/series/1", None),
        (Method::DELETE, "/api/me/categories/1/series/1", None),
        (Method::GET, "/api/issues/chapters/automatic", None),
        (Method::GET, "/api/issues/series/automatic", None),
        (Method::GET, "/api/issues/chapters/reported", None),
        (Method::GET, "/api/issues/series/reported", None),
        (Method::GET, "/api/issues/chapters/reported/types", None),
        (Method::GET, "/api/issues/series/reported/types", None),
        (
            Method::POST,
            "/api/issues/chapters/reported",
            Some(report_chapter.clone()),
        ),
        (Method::POST, "/api/issues/series/reported", Some(report_serie.clone())),
        (Method::DELETE, "/api/issues/chapters/reported/1", None),
        (Method::DELETE, "/api/issues/series/reported/1", None),
    ];
    for (method, uri, body) in routes {
        let answer = server.call(method.clone(), uri, Some(token), body).await;
        assert_refused_as_disabled(&answer.body, answer.status, &format!("{method} {uri}"));
    }
    upload(
        &server,
        "/api/persons/1/poster",
        token,
        &picture(40, 60, ImageFormat::Webp),
        false,
    )
    .await
    .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);

    // Automatic issues alone let the permissions through, not the reports.
    server.set_feature(token, FeatureType::AutomaticIssues, true).await;
    for (method, uri, body) in [
        (Method::GET, "/api/issues/chapters/reported", None),
        (Method::POST, "/api/issues/chapters/reported", Some(report_chapter)),
        (Method::POST, "/api/issues/series/reported", Some(report_serie)),
        (Method::DELETE, "/api/issues/chapters/reported/1", None),
        (Method::DELETE, "/api/issues/series/reported/1", None),
    ] {
        let answer = server.call(method.clone(), uri, Some(token), body).await;
        assert_refused_as_disabled(&answer.body, answer.status, &format!("{method} {uri}"));
    }
}

fn assert_refused_as_disabled(body: &[u8], status: StatusCode, route: &str) {
    assert_eq!(
        (
            status,
            ErrorCode::parse_body(std::str::from_utf8(body).unwrap_or_default())
        ),
        (StatusCode::FORBIDDEN, Some(ErrorCode::FeatureDisabled)),
        "{route}"
    );
}
