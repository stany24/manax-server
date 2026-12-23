use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::series;
use serde_json::Value;
use serde_json::json;

use crate::common::{PASSWORD, Server};
use crate::push::{Socket, connect, events};

impl Server {
    pub(crate) async fn library(&self, token: &str, id: i64) -> LibraryDto {
        let answer = self
            .call(Method::GET, &format!("/api/libraries/{id}"), Some(token), None)
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    pub(crate) async fn library_ids(&self, token: &str) -> Vec<i64> {
        let answer = self.call(Method::GET, "/api/libraries", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    pub(crate) async fn library_of(&self, serie: i64) -> Option<i64> {
        self.db
            .run(move |c| {
                series::table
                    .find(serie)
                    .select(series::library_id)
                    .first(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    pub(crate) async fn put_in_library(&self, serie: i64, library: i64) {
        self.db
            .run(move |c| {
                diesel::update(series::table.find(serie))
                    .set(series::library_id.eq(library))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn libraries_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": " " })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidLibraryData);
    let answer = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Manga", "ageRatingId": teen })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let manga: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/libraries/{manga}"));
    let created = server.library(token, manga).await;
    assert_eq!(created.name, "Manga");
    assert_eq!(created.age_rating_id, Some(teen));
    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Manga" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    // An unknown age rating leaves it unrated.
    let comics: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Comics", "ageRatingId": 9999 })),
        )
        .await
        .json();
    assert_eq!(server.library(token, comics).await.age_rating_id, None);
    assert_eq!(server.library_ids(token).await, [manga, comics]);

    let path = format!("/api/libraries/{comics}");
    let answer = server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Bandes dessinées", "ageRatingId": teen })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.library(token, comics).await;
    assert_eq!(updated.name, "Bandes dessinées");
    assert_eq!(updated.age_rating_id, Some(teen));
    assert_eq!(updated.creation, server.library(token, comics).await.creation);
    // Its own name is no conflict.
    let answer = server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Bandes dessinées" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.library(token, comics).await.age_rating_id, None);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "Manga" })))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "" })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidLibraryData);
    server
        .call(
            Method::PUT,
            "/api/libraries/9999",
            Some(token),
            Some(json!({ "name": "x" })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);

    let serie = server.add_serie("In comics", None).await;
    server.put_in_library(serie, comics).await;
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        server.library_of(serie).await,
        None,
        "the serie is kept, without a library"
    );
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    assert_eq!(server.library_ids(token).await, [manga]);
}

#[tokio::test]
async fn hidden_libraries_are_not_found_but_keep_their_name() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let adult = server.add_library("Adult").await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadLibraries,
                Permission::WriteLibraries,
                Permission::DeleteLibraries,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let token = kid.access_token.as_str();
    let path = format!("/api/libraries/{adult}");

    assert!(server.library_ids(token).await.is_empty());
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "Mine" })))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Library" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    let mine: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Mine" })),
        )
        .await
        .json();
    server
        .call(
            Method::PUT,
            &format!("/api/libraries/{mine}"),
            Some(token),
            Some(json!({ "name": "Library" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    assert_eq!(server.library_ids(token).await, [mine]);
}

#[tokio::test]
async fn libraries_need_their_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let library = server.add_library("Everyone").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadLibraries])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let path = format!("/api/libraries/{library}");

    for (method, uri) in [(Method::GET, "/api/libraries"), (Method::GET, path.as_str())] {
        server
            .call(method, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    assert_eq!(server.library_ids(&reader).await, [library]);
    let body = json!({ "name": "Other" });
    server
        .call(Method::POST, "/api/libraries", Some(&reader), Some(body.clone()))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::PUT, &path, Some(&reader), Some(body))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::DELETE, &path, Some(&reader), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}

#[tokio::test]
async fn library_events_follow_its_age_rating() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let readers = [Permission::ReadLibraries, Permission::ReadSeries];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &readers).await;
    let adult_id = server.add_user("adult", PASSWORD, "Adult", &readers).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap().to_owned();
                let detail = match kind.as_str() {
                    "SerieUpdated" => event["payload"]["libraryId"].clone(),
                    "LibraryDeleted" | "SerieDeleted" => event["payload"].clone(),
                    _ => event["payload"]["name"].clone(),
                };
                format!("{kind} {detail}")
            })
            .collect::<Vec<_>>()
    };
    // The events of each step, read before the next: the hub reads the rating as each event goes out.
    let step = async |kid: &mut Socket, adult: &mut Socket| {
        for user in [kid_id, adult_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (summary(events(kid).await), summary(events(adult).await))
    };

    let library: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Library", "ageRatingId": adult_rating })),
        )
        .await
        .json();
    let (kid_events, adult_events) = step(&mut kid, &mut adult).await;
    assert!(kid_events.is_empty());
    assert_eq!(adult_events, ["LibraryCreated \"Library\""]);
    server.put_in_library(serie, library).await;
    let path = format!("/api/libraries/{library}");
    let put = async |name: &str, rating: Value| {
        let answer = server
            .call(
                Method::PUT,
                &path,
                Some(token),
                Some(json!({ "name": name, "ageRatingId": rating })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    };

    put("Library", Value::Null).await;
    let shown = [
        "LibraryUpdated \"Library\"".to_owned(),
        format!("SerieUpdated {library}"),
    ];
    assert_eq!(step(&mut kid, &mut adult).await, (shown.to_vec(), shown.to_vec()));
    put("Library", json!(adult_rating)).await;
    // The serie, not rated by hand, is rated from its library: hidden from the kid along.
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("LibraryDeleted {library}"), format!("SerieDeleted {serie}")],
            shown.to_vec()
        )
    );
    // Same rating: the series are not sent again.
    put("Renamed", json!(adult_rating)).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("LibraryDeleted {library}")],
            vec!["LibraryUpdated \"Renamed\"".to_owned()]
        )
    );
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    // Without a library, the serie is unrated again: shown to the kid.
    let deleted = vec![format!("LibraryDeleted {library}"), "SerieUpdated null".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (deleted.clone(), deleted));
}

#[tokio::test]
async fn saving_a_serie_keeps_a_library_hidden_from_the_editor() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let hidden = server.add_library("Adult").await;
    let shown: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(&owner),
            Some(json!({ "name": "Shown" })),
        )
        .await
        .json();
    let serie = server.add_serie("Serie", None).await;
    server.put_in_library(serie, hidden).await;
    let permissions = [
        Permission::ReadSeries,
        Permission::WriteSeries,
        Permission::ReadLibraries,
    ];
    server.add_user("editor", PASSWORD, "Teen", &permissions).await;
    let token = server.sign_in("editor", PASSWORD).await.access_token;
    let uri = format!("/api/series/{serie}");
    // Rated by hand: its library would hide it along otherwise.
    let save = async |library: Value| {
        let body = json!({
            "title": "Renamed", "status": 0, "tagIds": [], "persons": [],
            "isAgeRatingManual": true, "libraryId": library
        });
        let answer = server.call(Method::PUT, &uri, Some(&token), Some(body)).await;
        assert_eq!(answer.status, StatusCode::OK);
    };

    save(Value::Null).await;
    let seen: Value = server.call(Method::GET, &uri, Some(&token), None).await.json();
    assert_eq!(seen["libraryId"], Value::Null);
    assert_eq!(server.library_of(serie).await, Some(hidden));
    // Named without being shown: as one that does not exist.
    save(json!(hidden)).await;
    assert_eq!(server.library_of(serie).await, Some(hidden));

    save(json!(shown)).await;
    assert_eq!(server.library_of(serie).await, Some(shown));
    save(json!(hidden)).await;
    assert_eq!(server.library_of(serie).await, None, "cannot be put in a hidden one");
    save(json!(shown)).await;
    save(Value::Null).await;
    assert_eq!(server.library_of(serie).await, None);
}

/// A library hidden from the caller matches no search: a visible serie in it would be told to be there.
#[tokio::test]
async fn a_hidden_library_matches_no_search() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let (inside, outside) = (
        server.add_serie("Inside", None).await,
        server.add_serie("Outside", None).await,
    );
    let hidden = server.add_shelf("Hidden", &[inside]).await;
    let visible = server.add_shelf("Visible", &[outside]).await;
    let adult = server.rating("Adult").await;
    server
        .db
        .run(move |c| {
            use manax_server::schema::libraries;
            diesel::update(libraries::table.find(hidden))
                .set(libraries::age_rating_id.eq(adult))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    server
        .add_user(
            "reader",
            PASSWORD,
            "Teen",
            &[Permission::ReadSeries, Permission::ReadLibraries],
        )
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    assert_eq!(server.serie(&token, inside).await.library_id, None);

    let search = async |filter: Value| server.search(&token, filter).await;
    assert!(search(json!({ "includedLibraries": [hidden] })).await.is_empty());
    assert_eq!(
        search(json!({ "includedLibraries": [hidden, visible] })).await,
        [outside]
    );
    assert_eq!(
        search(json!({ "excludedLibraries": [hidden] })).await,
        [inside, outside]
    );
    assert_eq!(search(json!({ "excludedLibraries": [visible] })).await, [inside]);
}
