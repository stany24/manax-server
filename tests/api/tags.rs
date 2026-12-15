use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::tag::TagDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::serie_tags;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{Socket, connect, events};
use crate::series::serie_update;

impl Server {
    pub(crate) async fn create_tag(&self, token: &str, name: &str) -> i64 {
        let answer = self
            .call(
                Method::POST,
                "/api/tags",
                Some(token),
                Some(json!({ "name": name, "colorArgb": -65536 })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        answer.json()
    }

    pub(crate) async fn update_tag(&self, token: &str, id: i64, name: &str, rating: Option<i64>) -> Answer {
        self.call(
            Method::PUT,
            &format!("/api/tags/{id}"),
            Some(token),
            Some(json!({ "id": id, "name": name, "colorArgb": 255, "ageRatingId": rating })),
        )
        .await
    }

    pub(crate) async fn tag(&self, token: &str, id: i64) -> TagDto {
        let answer = self
            .call(Method::GET, &format!("/api/tags/{id}"), Some(token), None)
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    pub(crate) async fn tag_series(&self, serie: i64, tags: &[i64]) {
        let tags = tags.to_vec();
        self.db
            .run(move |c| {
                for tag in tags {
                    diesel::insert_into(serie_tags::table)
                        .values((serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(tag)))
                        .execute(c)?;
                }
                Ok::<_, DbError>(())
            })
            .await
            .unwrap();
    }

    pub(crate) async fn tags_of(&self, serie: i64) -> Vec<i64> {
        self.db
            .run(move |c| {
                serie_tags::table
                    .filter(serie_tags::serie_id.eq(serie))
                    .order(serie_tags::tag_id)
                    .select(serie_tags::tag_id)
                    .load(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn tags_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;
    let serie = server.add_serie("Serie", None).await;

    server
        .call(
            Method::POST,
            "/api/tags",
            Some(token),
            Some(json!({ "name": " ", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidTagData);
    let action = server.create_tag(token, "Action").await;
    let drama = server.create_tag(token, "Drama").await;
    server
        .call(
            Method::POST,
            "/api/tags",
            Some(token),
            Some(json!({ "name": "Action", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);
    let ids: Vec<i64> = server.call(Method::GET, "/api/tags", Some(token), None).await.json();
    assert_eq!(ids, [action, drama]);
    assert_eq!(
        server.tag(token, action).await,
        TagDto {
            id: action,
            name: "Action".into(),
            color_argb: -65536,
            age_rating_id: None,
            serie_ids: Vec::new(),
        }
    );

    // A serie's tags are replaced by its update; unknown ones are dropped.
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([action, drama, 999]);
    let answer = server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie(token, serie).await.tag_ids, [action, drama]);
    assert_eq!(server.tag(token, action).await.serie_ids, [serie]);
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([drama]);
    server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
        .await;
    assert_eq!(server.serie(token, serie).await.tag_ids, [drama]);

    server
        .update_tag(token, action, " ", None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidTagData);
    server
        .update_tag(token, action, "Drama", None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);
    server
        .update_tag(token, 999, "Other", None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    assert_eq!(
        server.update_tag(token, action, "Fight", Some(teen)).await.status,
        StatusCode::OK
    );
    let updated = server.tag(token, action).await;
    assert_eq!(
        (updated.name.as_str(), updated.color_argb, updated.age_rating_id),
        ("Fight", 255, Some(teen))
    );
    // An unknown rating leaves it unrated.
    server.update_tag(token, action, "Fight", Some(999)).await;
    assert_eq!(server.tag(token, action).await.age_rating_id, None);

    let path = format!("/api/tags/{drama}");
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.serie(token, serie).await.tag_ids.is_empty());
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
}

#[tokio::test]
async fn hidden_tags_are_left_out_and_kept() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult = server.rating("Adult").await;
    let open = server.create_tag(token, "Open").await;
    let hidden = server.create_tag(token, "Hidden").await;
    server.update_tag(token, hidden, "Hidden", Some(adult)).await;
    // Rated by hand, so the hidden tag does not hide the serie.
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.tag_series(serie, &[open, hidden]).await;
    server.tag_series(adult_serie, &[open]).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadTags,
                Permission::WriteTags,
                Permission::DeleteTags,
                Permission::ReadSeries,
                Permission::WriteSeries,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let kid = kid.as_str();

    let ids: Vec<i64> = server.call(Method::GET, "/api/tags", Some(kid), None).await.json();
    assert_eq!(ids, [open]);
    // Its hidden series are left out.
    assert_eq!(server.tag(kid, open).await.serie_ids, [serie]);
    assert_eq!(server.tag(token, open).await.serie_ids, [serie, adult_serie]);
    let path = format!("/api/tags/{hidden}");
    server
        .call(Method::GET, &path, Some(kid), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .update_tag(kid, hidden, "Renamed", None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(kid), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    // Its name stays taken.
    server
        .call(
            Method::POST,
            "/api/tags",
            Some(kid),
            Some(json!({ "name": "Hidden", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);

    assert_eq!(server.serie(kid, serie).await.tag_ids, [open]);
    assert_eq!(
        server.search(kid, json!({ "includedTags": [hidden] })).await,
        Vec::<i64>::new()
    );
    assert_eq!(server.search(kid, json!({ "excludedTags": [hidden] })).await, [serie]);
    // An edit leaves the hidden tag on the serie, and cannot add it.
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([]);
    server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(kid), Some(update))
        .await;
    assert_eq!(server.tags_of(serie).await, [hidden]);
    let other = server.add_serie("Other", None).await;
    let mut update = serie_update("Other");
    update["tagIds"] = json!([hidden, open]);
    server
        .call(Method::PUT, &format!("/api/series/{other}"), Some(kid), Some(update))
        .await;
    assert_eq!(server.tags_of(other).await, [open]);

    // Deleting a tag removes it from the series hidden from the deleter too.
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{open}"), Some(kid), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.tags_of(adult_serie).await.is_empty());
}

#[tokio::test]
async fn search_filters_by_tags() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let action = server.create_tag(token, "Action").await;
    let drama = server.create_tag(token, "Drama").await;
    let both = server.add_serie("Both", None).await;
    let action_only = server.add_serie("Action only", None).await;
    let none = server.add_serie("None", None).await;
    server.tag_series(both, &[action, drama]).await;
    server.tag_series(action_only, &[action]).await;

    assert_eq!(server.search(token, json!({ "includedTags": [drama] })).await, [both]);
    assert_eq!(
        server.search(token, json!({ "includedTags": [action, drama] })).await,
        [both, action_only]
    );
    assert_eq!(
        server.search(token, json!({ "excludedTags": [drama] })).await,
        [action_only, none]
    );
    assert_eq!(
        server
            .search(token, json!({ "includedTags": [action], "excludedTags": [drama] }))
            .await,
        [action_only]
    );
}

#[tokio::test]
async fn rating_a_tag_rerates_its_series() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let (everyone, teen, adult) = (
        server.rating("Everyone").await,
        server.rating("Teen").await,
        server.rating("Adult").await,
    );
    let library = server.add_library("Teen").await;
    let automatic = server.add_serie("Automatic", None).await;
    let manual = server.add_serie("Manual", None).await;
    server.rate_by_hand(manual, Some(everyone)).await;
    let tag = server.create_tag(token, "Tag").await;
    for serie in [automatic, manual] {
        server.put_in_library(serie, library).await;
        server.tag_series(serie, &[tag]).await;
    }
    // An editor who cannot see the tag once it is Adult, nor its series, still rerates them.
    server
        .add_user(
            "editor",
            PASSWORD,
            "Teen",
            &[Permission::WriteTags, Permission::WriteAgeRatings],
        )
        .await;
    let editor = server.sign_in("editor", PASSWORD).await.access_token;

    // The highest of the tags and library.
    assert_eq!(
        server.update_tag(token, tag, "Tag", Some(adult)).await.status,
        StatusCode::OK
    );
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));
    assert_eq!(server.serie_rating(manual).await, (Some(everyone), true));
    server.update_tag(token, tag, "Tag", Some(everyone)).await;
    assert_eq!(server.serie_rating(automatic).await, (Some(teen), false));
    server.update_tag(token, tag, "Tag", Some(adult)).await;

    // A new value of a rating can make another one the highest.
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/age-ratings/{teen}"),
            Some(&editor),
            Some(json!({ "name": "Teen", "value": 30 })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie_rating(automatic).await, (Some(teen), false));
    server
        .call(
            Method::PUT,
            &format!("/api/age-ratings/{teen}"),
            Some(token),
            Some(json!({ "name": "Teen", "value": 12 })),
        )
        .await;
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));

    // A rating a tag has cannot be deleted.
    server.rate_by_hand(manual, None).await;
    server.put_in_library(automatic, library).await;
    let answer = server
        .call(Method::DELETE, &format!("/api/libraries/{library}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));
    server
        .call(Method::DELETE, &format!("/api/age-ratings/{adult}"), Some(token), None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::AgeRatingInUse);

    // Deleting the tag rerates its series.
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{tag}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie_rating(automatic).await, (None, false));
}

#[tokio::test]
async fn tags_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let tag = server.create_tag(&owner.access_token, "Tag").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadTags])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let path = format!("/api/tags/{tag}");
    let body = json!({ "id": tag, "name": "Tag", "colorArgb": 0 });

    for uri in ["/api/tags", path.as_str()] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    for (method, uri, body) in [
        (Method::POST, "/api/tags", Some(body.clone())),
        (Method::PUT, path.as_str(), Some(body)),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn tag_events_follow_its_age_rating() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let readers = [Permission::ReadTags, Permission::ReadSeries];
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
                    "SerieUpdated" => format!("{} {}", event["payload"]["id"], event["payload"]["tagIds"]),
                    "TagUpdated" | "TagCreated" => {
                        format!("{} {}", event["payload"]["name"], event["payload"]["serieIds"])
                    }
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

    let tag = server.create_tag(token, "Tag").await;
    let created = vec!["TagCreated \"Tag\" []".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (created.clone(), created));
    server.tag_series(serie, &[tag]).await;
    server.tag_series(adult_serie, &[tag]).await;

    // Its series are cut per reader.
    server.update_tag(token, tag, "Renamed", None).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("TagUpdated \"Renamed\" [{serie}]")],
            vec![format!("TagUpdated \"Renamed\" [{serie},{adult_serie}]")]
        )
    );
    // Hidden from the kid: gone for them, and out of the series they get. Both series are sent, rerated or not; the
    // hidden one is gone for the kid.
    server.update_tag(token, tag, "Renamed", Some(adult_rating)).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieDeleted {adult_serie}"),
            ],
            vec![
                format!("TagUpdated \"Renamed\" [{serie},{adult_serie}]"),
                format!("SerieUpdated {serie} [{tag}]"),
                format!("SerieUpdated {adult_serie} [{tag}]"),
            ]
        )
    );
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{tag}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieDeleted {adult_serie}"),
            ],
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieUpdated {adult_serie} []"),
            ]
        )
    );
}
