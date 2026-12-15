use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::feature::Feature;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::setting::ImageFormat;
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
            (9, true)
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
            "/api/features/10",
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
            Some(json!([{"key": 1, "value": true}, {"key": 10, "value": true}])),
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
            (9, true)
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
