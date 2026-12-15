use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::volume::VolumeDto;
use manax_library::notification::Notification;
use manax_server::hub::Audience;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{Socket, connect, events};

impl Server {
    pub(crate) async fn create_volume(&self, token: &str, serie: i64, range: (u32, u32), title: &str) -> Answer {
        let body = json!({ "serieId": serie, "startIndex": range.0, "endIndex": range.1, "title": title });
        self.call(Method::POST, "/api/volumes", Some(token), Some(body)).await
    }

    pub(crate) async fn volumes(&self, token: &str, serie: i64) -> Vec<VolumeDto> {
        self.call(Method::GET, &format!("/api/series/{serie}/volumes"), Some(token), None)
            .await
            .json()
    }

    pub(crate) async fn edit_volumes(&self, token: &str, serie: i64, edit: Value) -> Answer {
        self.call(
            Method::PUT,
            &format!("/api/series/{serie}/volumes"),
            Some(token),
            Some(edit),
        )
        .await
    }
}

/// `(title, start, end)` of each volume, by first chapter.
pub(crate) fn volume_ranges(volumes: &[VolumeDto]) -> Vec<(&str, u32, u32)> {
    volumes
        .iter()
        .map(|volume| (volume.title.as_str(), volume.start_index, volume.end_index))
        .collect()
}

#[tokio::test]
async fn volumes_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;

    let answer = server.create_volume(token, serie, (11, 20), "Two").await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let two: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/volumes/{two}"));
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    server
        .create_volume(token, serie, (10, 10), "Overlap")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::VolumesCannotOverlap);
    server
        .create_volume(token, serie, (30, 29), "Backwards")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidVolumeData);
    server
        .create_volume(token, serie + 100, (1, 1), "Nowhere")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("One", 1, 10), ("Two", 11, 20)]
    );
    let volume: VolumeDto = server
        .call(Method::GET, &format!("/api/volumes/{one}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        volume,
        VolumeDto {
            id: one,
            serie_id: serie,
            start_index: 1,
            end_index: 10,
            title: "One".into(),
        }
    );

    let path = format!("/api/volumes/{one}");
    let update = |start: u32, end: u32| json!({ "startIndex": start, "endIndex": end, "title": "First" });
    server
        .call(Method::PUT, &path, Some(token), Some(update(1, 11)))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::VolumesCannotOverlap);
    server
        .call(Method::PUT, &path, Some(token), Some(update(5, 4)))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidVolumeData);
    // Its own range does not count.
    let answer = server.call(Method::PUT, &path, Some(token), Some(update(2, 10))).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("First", 2, 10), ("Two", 11, 20)]
    );

    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    for (method, body) in [
        (Method::GET, None),
        (Method::PUT, Some(update(1, 1))),
        (Method::DELETE, None),
    ] {
        server
            .call(method, &path, Some(token), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
    }
    assert_eq!(volume_ranges(&server.volumes(token, serie).await), [("Two", 11, 20)]);
    server
        .call(
            Method::GET,
            &format!("/api/series/{}/volumes", serie + 100),
            Some(token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // Deleting the serie takes its volumes along.
    let answer = server
        .call(Method::DELETE, &format!("/api/series/{serie}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::GET, &format!("/api/volumes/{two}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
}

#[tokio::test]
async fn two_volumes_trade_ranges_in_one_save() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let two: i64 = server.create_volume(token, serie, (11, 20), "Two").await.json();
    let three: i64 = server.create_volume(token, serie, (21, 30), "Three").await.json();

    let answer = server
        .edit_volumes(
            token,
            serie,
            json!({
                "deleted": [three, three, 999],
                "updated": [
                    { "id": one, "startIndex": 11, "endIndex": 20 },
                    { "id": two, "startIndex": 1, "endIndex": 10, "title": null },
                ],
                "created": [{ "startIndex": 21, "endIndex": 25, "title": "New" }],
            }),
        )
        .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    let volumes = server.volumes(token, serie).await;
    assert_eq!(
        volume_ranges(&volumes),
        [("Two", 1, 10), ("One", 11, 20), ("New", 21, 25)]
    );
    assert_eq!(volumes[0].id, two);
    assert_eq!(volumes[1].id, one);
    // Only what is given changes.
    let answer = server
        .edit_volumes(token, serie, json!({ "updated": [{ "id": one, "title": "First" }] }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("Two", 1, 10), ("First", 11, 20), ("New", 21, 25)]
    );
}

#[tokio::test]
async fn a_refused_volume_save_changes_nothing() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    let other = server.add_serie("Other", None).await;
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let two: i64 = server.create_volume(token, serie, (11, 20), "Two").await.json();
    let elsewhere: i64 = server.create_volume(token, other, (1, 5), "Elsewhere").await.json();
    let before = server.volumes(token, serie).await;

    for (edit, status, code) in [
        (
            json!({
                "deleted": [two],
                "updated": [{ "id": one, "title": "Renamed", "endIndex": 12 }],
                "created": [{ "startIndex": 12, "endIndex": 15, "title": "New" }],
            }),
            StatusCode::BAD_REQUEST,
            ErrorCode::VolumesCannotOverlap,
        ),
        (
            json!({ "deleted": [two], "updated": [{ "id": one, "startIndex": 11, "endIndex": 10 }] }),
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidVolumeData,
        ),
        // Not a volume of the serie.
        (
            json!({ "deleted": [two], "updated": [{ "id": elsewhere, "title": "Moved" }] }),
            StatusCode::NOT_FOUND,
            ErrorCode::VolumeDoesNotExist,
        ),
        // Deleted in the same save.
        (
            json!({ "deleted": [two], "updated": [{ "id": two, "title": "Gone" }] }),
            StatusCode::NOT_FOUND,
            ErrorCode::VolumeDoesNotExist,
        ),
    ] {
        server
            .edit_volumes(token, serie, edit)
            .await
            .assert_refused(status, code);
        assert_eq!(server.volumes(token, serie).await, before);
    }
    server
        .edit_volumes(token, serie + 100, json!({}))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        volume_ranges(&server.volumes(token, other).await),
        [("Elsewhere", 1, 5)]
    );
}

#[tokio::test]
async fn volumes_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let volume: i64 = server.create_volume(&owner, serie, (1, 10), "One").await.json();
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadVolumes])
        .await;
    server
        .add_user("writer", PASSWORD, "Adult", &[Permission::WriteVolumes])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let writer = server.sign_in("writer", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let serie_path = format!("/api/series/{serie}/volumes");
    let path = format!("/api/volumes/{volume}");

    for uri in [serie_path.as_str(), path.as_str()] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    let update = json!({ "startIndex": 1, "endIndex": 10, "title": "One" });
    let create = json!({ "serieId": serie, "startIndex": 20, "endIndex": 30, "title": "Two" });
    for (method, uri, body) in [
        (Method::POST, "/api/volumes", Some(create)),
        (Method::PUT, path.as_str(), Some(update)),
        (Method::PUT, serie_path.as_str(), Some(json!({}))),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    // Deleting in a save needs DeleteVolumes too.
    server
        .edit_volumes(&writer, serie, json!({ "deleted": [volume] }))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::DELETE, &path, Some(&writer), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    let answer = server
        .edit_volumes(
            &writer,
            serie,
            json!({ "updated": [{ "id": volume, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn volumes_of_hidden_series_are_not_found() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(serie, Some(adult_rating)).await;
    let volume: i64 = server.create_volume(&owner, serie, (1, 10), "One").await.json();
    let permissions = [
        Permission::ReadVolumes,
        Permission::WriteVolumes,
        Permission::DeleteVolumes,
    ];
    server.add_user("kid", PASSWORD, "Everyone", &permissions).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let serie_path = format!("/api/series/{serie}/volumes");
    let path = format!("/api/volumes/{volume}");

    for (method, uri, body) in [
        (Method::GET, serie_path.as_str(), None),
        (Method::PUT, serie_path.as_str(), Some(json!({ "deleted": [volume] }))),
        (
            Method::POST,
            "/api/volumes",
            Some(json!({ "serieId": serie, "startIndex": 20, "endIndex": 30, "title": "Two" })),
        ),
    ] {
        server
            .call(method, uri, Some(&kid), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    for (method, body) in [
        (Method::GET, None),
        (
            Method::PUT,
            Some(json!({ "startIndex": 1, "endIndex": 10, "title": "Kid" })),
        ),
        (Method::DELETE, None),
    ] {
        server
            .call(method, &path, Some(&kid), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
    }
    assert_eq!(volume_ranges(&server.volumes(&owner, serie).await), [("One", 1, 10)]);
}

#[tokio::test]
async fn volume_events_follow_the_age_rating_of_their_serie() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let token = owner.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let kid_id = server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadVolumes])
        .await;
    let adult_id = server
        .add_user("adult", PASSWORD, "Adult", &[Permission::ReadVolumes])
        .await;
    let other_id = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;
    let mut other = connect(address, &server.sign_in("other", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let detail = match &event["payload"] {
                    Value::Object(volume) => volume["title"].to_string(),
                    payload => payload.to_string(),
                };
                format!("{} {detail}", event["type"].as_str().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let step = async |kid: &mut Socket, adult: &mut Socket, other: &mut Socket| {
        for user in [kid_id, adult_id, other_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (
            summary(events(kid).await),
            summary(events(adult).await),
            summary(events(other).await),
        )
    };

    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let hidden: i64 = server.create_volume(token, adult_serie, (1, 10), "Hidden").await.json();
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec!["VolumeCreated \"One\"".to_owned()],
            vec![
                "VolumeCreated \"One\"".to_owned(),
                "VolumeCreated \"Hidden\"".to_owned()
            ],
            vec![]
        )
    );

    let answer = server
        .edit_volumes(
            token,
            serie,
            json!({
                "deleted": [one],
                "created": [{ "startIndex": 1, "endIndex": 5, "title": "New" }],
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .edit_volumes(
            token,
            adult_serie,
            json!({ "updated": [{ "id": hidden, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    // Unchanged: nothing goes out.
    let answer = server
        .edit_volumes(
            token,
            adult_serie,
            json!({ "updated": [{ "id": hidden, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec![format!("VolumeDeleted {one}"), "VolumeCreated \"New\"".to_owned()],
            vec![
                format!("VolumeDeleted {one}"),
                "VolumeCreated \"New\"".to_owned(),
                "VolumeUpdated \"Renamed\"".to_owned()
            ],
            vec![]
        )
    );

    // A deletion goes to every ReadVolumes holder.
    let answer = server
        .call(Method::DELETE, &format!("/api/volumes/{hidden}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec![format!("VolumeDeleted {hidden}")],
            vec![format!("VolumeDeleted {hidden}")],
            vec![]
        )
    );
}
