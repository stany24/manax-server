use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonDto;
use manax_library::dto::person::PersonSerieDto;
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::serie::SeriePersonDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::serie_persons;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server, png};
use crate::push::{Socket, connect, events};
use crate::series::serie_update;

impl Server {
    pub(crate) async fn create_person(&self, token: &str, pseudonym: &str) -> i64 {
        let answer = self
            .call(
                Method::POST,
                "/api/persons",
                Some(token),
                Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": pseudonym })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        answer.json()
    }

    pub(crate) async fn persons(&self, token: &str) -> Vec<PersonDto> {
        let answer = self.call(Method::GET, "/api/persons", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    pub(crate) async fn person_roles(&self, token: &str) -> Vec<PersonRoleDto> {
        let answer = self.call(Method::GET, "/api/person-roles", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    pub(crate) async fn role(&self, token: &str, name: &str) -> i64 {
        self.person_roles(token)
            .await
            .into_iter()
            .find(|role| role.name == name)
            .unwrap()
            .id
    }

    /// Stored as is, so the serie keeps its rating.
    pub(crate) async fn credit(&self, serie: i64, person: i64, role: i64) {
        self.db
            .run(move |c| {
                diesel::insert_into(serie_persons::table)
                    .values((
                        serie_persons::serie_id.eq(serie),
                        serie_persons::person_id.eq(person),
                        serie_persons::person_role_id.eq(role),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    pub(crate) async fn set_credits(&self, token: &str, serie: i64, credits: Value) -> Answer {
        let mut update = serie_update("Serie");
        update["persons"] = credits;
        self.call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
            .await
    }
}

pub(crate) fn credit(person_id: i64, person_role_id: i64) -> SeriePersonDto {
    SeriePersonDto {
        person_id,
        person_role_id,
    }
}

#[tokio::test]
async fn persons_are_created_listed_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let artist = server.role(token, "artist").await;
    let serie = server.add_serie("Serie", None).await;

    server
        .call(
            Method::POST,
            "/api/persons",
            Some(token),
            Some(json!({ "firstName": " ", "lastName": "", "pseudonym": "\t", "description": "x" })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonData);
    let one = server.create_person(token, "One").await;
    let two = server.create_person(token, "Two").await;
    server
        .call(
            Method::POST,
            "/api/persons",
            Some(token),
            Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": "One" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonAlreadyExists);
    assert_eq!(
        server.persons(token).await,
        [
            PersonDto {
                id: one,
                first_name: "First".into(),
                last_name: "Last".into(),
                pseudonym: "One".into(),
                description: String::new(),
                serie_ids: Vec::new(),
                series: Vec::new(),
            },
            PersonDto {
                id: two,
                first_name: "First".into(),
                last_name: "Last".into(),
                pseudonym: "Two".into(),
                description: String::new(),
                serie_ids: Vec::new(),
                series: Vec::new(),
            },
        ]
    );

    // A serie's credits are replaced by its update; those naming an unknown person or role are dropped.
    let answer = server
        .set_credits(
            token,
            serie,
            json!([
                { "personId": one, "personRoleId": author },
                { "personId": one, "personRoleId": artist },
                { "personId": one, "personRoleId": author },
                { "personId": two, "personRoleId": 999 },
                { "personId": 999, "personRoleId": author },
            ]),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let mut credits = vec![credit(one, author), credit(one, artist)];
    credits.sort_by_key(|credit| credit.person_role_id);
    assert_eq!(server.serie(token, serie).await.persons, credits);
    let persons = server.persons(token).await;
    assert_eq!(persons[0].serie_ids, [serie]);
    assert_eq!(persons[0].series.len(), 2);
    assert!(persons[0].series.contains(&PersonSerieDto {
        serie_id: serie,
        person_role_id: artist,
    }));
    assert!(persons[1].series.is_empty());
    server
        .set_credits(token, serie, json!([{ "personId": two, "personRoleId": artist }]))
        .await;
    assert_eq!(server.serie(token, serie).await.persons, [credit(two, artist)]);

    let path = format!("/api/persons/{one}");
    let update =
        |pseudonym: &str| json!({ "firstName": "", "lastName": "", "pseudonym": pseudonym, "description": "d" });
    server
        .call(Method::PUT, "/api/persons/999", Some(token), Some(update("Other")))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(update(" ")))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonData);
    server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": "Two" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonAlreadyExists);
    let answer = server.call(Method::PUT, &path, Some(token), Some(update("Uno"))).await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.persons(token).await.remove(0);
    assert_eq!(
        (
            updated.first_name.as_str(),
            updated.pseudonym.as_str(),
            updated.description.as_str()
        ),
        ("", "Uno", "d")
    );

    // The poster is read from the data folder.
    let poster = format!("/api/persons/{two}/poster");
    server
        .call(Method::GET, &poster, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonHasNoPoster);
    server
        .call(Method::GET, "/api/persons/999/poster", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
    let file = server.dir.path().join("persons").join(two.to_string());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, png(2, 3)).unwrap();
    let answer = server.call(Method::GET, &poster, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), png(2, 3).as_slice());

    // Deleting takes them off every serie, with their poster.
    let path = format!("/api/persons/{two}");
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.serie(token, serie).await.persons.is_empty());
    assert!(!file.exists());
    assert_eq!(server.persons(token).await.len(), 1);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
}

#[tokio::test]
async fn person_roles_are_created_listed_renamed_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let names: Vec<String> = server
        .person_roles(token)
        .await
        .into_iter()
        .map(|role| role.name)
        .collect();
    assert_eq!(names, ["author", "writer", "artist"]);

    server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": " " })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonRoleData);
    server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "author" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonRoleAlreadyExists);
    let answer = server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "colorist" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let colorist: i64 = answer.json();
    assert_eq!(
        server.person_roles(token).await.last(),
        Some(&PersonRoleDto {
            id: colorist,
            name: "colorist".into(),
        })
    );

    let path = format!("/api/person-roles/{colorist}");
    server
        .call(
            Method::PUT,
            "/api/person-roles/999",
            Some(token),
            Some(json!({ "name": "inker" })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonRoleDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "" })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonRoleData);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "artist" })))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonRoleAlreadyExists);
    let answer = server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "inker" })))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.person_roles(token).await.last().unwrap().name, "inker");

    // Deleting takes its credits off every serie.
    let serie = server.add_serie("Serie", None).await;
    let person = server.create_person(token, "One").await;
    let author = server.role(token, "author").await;
    server.credit(serie, person, colorist).await;
    server.credit(serie, person, author).await;
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie(token, serie).await.persons, [credit(person, author)]);
    assert_eq!(server.person_roles(token).await.len(), 3);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonRoleDoesNotExist);
}

#[tokio::test]
async fn persons_show_credits_on_visible_series_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let person = server.create_person(token, "One").await;
    let author = server.role(token, "author").await;
    server.credit(serie, person, author).await;
    server.credit(adult_serie, person, author).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadPersons, Permission::ReadSeries],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;

    let seen = server.persons(&kid).await.remove(0);
    assert_eq!(seen.serie_ids, [serie]);
    assert_eq!(
        seen.series,
        [PersonSerieDto {
            serie_id: serie,
            person_role_id: author,
        }]
    );
    assert_eq!(server.persons(token).await[0].serie_ids, [serie, adult_serie]);
    // Searching by a person finds none of the hidden series.
    assert_eq!(
        server.search(&kid, json!({ "includedPersons": [person] })).await,
        [serie]
    );
}

#[tokio::test]
async fn search_filters_by_persons() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let artist = server.role(token, "artist").await;
    let one = server.create_person(token, "One").await;
    let two = server.create_person(token, "Two").await;
    let both = server.add_serie("Both", None).await;
    let one_only = server.add_serie("One only", None).await;
    let none = server.add_serie("None", None).await;
    server.credit(both, one, author).await;
    server.credit(both, two, artist).await;
    server.credit(one_only, one, artist).await;

    assert_eq!(server.search(token, json!({ "includedPersons": [two] })).await, [both]);
    assert_eq!(
        server.search(token, json!({ "includedPersons": [one, two] })).await,
        [both, one_only]
    );
    assert_eq!(
        server.search(token, json!({ "excludedPersons": [two] })).await,
        [one_only, none]
    );
    assert_eq!(
        server
            .search(token, json!({ "includedPersons": [one], "excludedPersons": [two] }))
            .await,
        [one_only]
    );
}

#[tokio::test]
async fn persons_and_roles_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let person = server.create_person(&owner.access_token, "One").await;
    let role = server.role(&owner.access_token, "author").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadPersons])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let person_path = format!("/api/persons/{person}");
    let poster = format!("/api/persons/{person}/poster");
    let role_path = format!("/api/person-roles/{role}");
    let person_body = json!({ "pseudonym": "Other" });
    let role_body = json!({ "name": "other" });

    for uri in ["/api/persons", "/api/person-roles"] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    server
        .call(Method::GET, &poster, Some(&nobody), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    for (method, uri, body) in [
        (Method::POST, "/api/persons", Some(person_body.clone())),
        (Method::PUT, person_path.as_str(), Some(person_body)),
        (Method::DELETE, person_path.as_str(), None),
        (Method::POST, "/api/person-roles", Some(role_body.clone())),
        (Method::PUT, role_path.as_str(), Some(role_body)),
        (Method::DELETE, role_path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn person_events_cut_credits_per_reader() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let author = server.role(token, "author").await;
    let readers = [Permission::ReadPersons];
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
                    "PersonCreated" | "PersonUpdated" => {
                        format!("{} {}", event["payload"]["pseudonym"], event["payload"]["serieIds"])
                    }
                    "PersonRoleCreated" | "PersonRoleUpdated" => event["payload"]["name"].to_string(),
                    _ => event["payload"].to_string(),
                };
                format!("{kind} {detail}")
            })
            .collect::<Vec<_>>()
    };
    let step = async |kid: &mut Socket, adult: &mut Socket| {
        for user in [kid_id, adult_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (summary(events(kid).await), summary(events(adult).await))
    };

    let person = server.create_person(token, "One").await;
    let created = vec!["PersonCreated \"One\" []".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (created.clone(), created));
    server.credit(adult_serie, person, author).await;

    // Crediting them on a serie updates them, their credits cut per reader.
    server
        .set_credits(token, serie, json!([{ "personId": person, "personRoleId": author }]))
        .await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("PersonUpdated \"One\" [{serie}]")],
            vec![format!("PersonUpdated \"One\" [{serie},{adult_serie}]")]
        )
    );
    // An unchanged credit list sends nothing about them.
    server
        .set_credits(token, serie, json!([{ "personId": person, "personRoleId": author }]))
        .await;
    assert_eq!(step(&mut kid, &mut adult).await, (Vec::new(), Vec::new()));
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/persons/{person}"),
            Some(token),
            Some(json!({ "pseudonym": "Uno" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("PersonUpdated \"Uno\" [{serie}]")],
            vec![format!("PersonUpdated \"Uno\" [{serie},{adult_serie}]")]
        )
    );

    let answer = server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "inker" })),
        )
        .await;
    let inker: i64 = answer.json();
    server
        .call(
            Method::PUT,
            &format!("/api/person-roles/{inker}"),
            Some(token),
            Some(json!({ "name": "colorist" })),
        )
        .await;
    server
        .call(Method::DELETE, &format!("/api/person-roles/{inker}"), Some(token), None)
        .await;
    let roles = vec![
        "PersonRoleCreated \"inker\"".to_owned(),
        "PersonRoleUpdated \"colorist\"".to_owned(),
        format!("PersonRoleDeleted {inker}"),
    ];
    assert_eq!(step(&mut kid, &mut adult).await, (roles.clone(), roles));

    let answer = server
        .call(Method::DELETE, &format!("/api/persons/{person}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let deleted = vec![format!("PersonDeleted {person}")];
    assert_eq!(step(&mut kid, &mut adult).await, (deleted.clone(), deleted));
}

#[tokio::test]
async fn a_new_person_does_not_get_a_poster_left_by_another() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let first = server.create_person(&token, "One").await;
    // As a restore brings back those set after its snapshot.
    std::fs::create_dir_all(server.dir.path().join("persons")).unwrap();
    std::fs::write(server.dir.path().join(format!("persons/{}", first + 1)), b"left").unwrap();
    assert_eq!(server.create_person(&token, "Two").await, first + 2);
}
