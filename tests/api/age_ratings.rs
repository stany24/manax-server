use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::chapter::LatestChapterDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::series;
use manax_server::schema::users;
use serde_json::json;

use crate::common::{PASSWORD, Server};
use crate::push::{connect, events};
use crate::series::serie_update;

impl Server {
    pub(crate) async fn age_ratings(&self, token: &str) -> Vec<AgeRatingDto> {
        self.call(Method::GET, "/api/age-ratings", Some(token), None)
            .await
            .json()
    }

    pub(crate) async fn create_age_rating(&self, token: &str, name: &str, value: i32) -> i64 {
        let answer = self
            .call(
                Method::POST,
                "/api/age-ratings",
                Some(token),
                Some(json!({ "name": name, "value": value })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        answer.json()
    }

    /// The stored rating of a serie, and whether it was set by hand.
    pub(crate) async fn serie_rating(&self, serie: i64) -> (Option<i64>, bool) {
        self.db
            .run(move |c| {
                series::table
                    .find(serie)
                    .select((series::age_rating_id, series::is_age_rating_manual))
                    .first(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    pub(crate) async fn rate_by_hand(&self, serie: i64, rating: Option<i64>) {
        self.db
            .run(move |c| {
                diesel::update(series::table.find(serie))
                    .set((series::age_rating_id.eq(rating), series::is_age_rating_manual.eq(true)))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn age_ratings_are_created_listed_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let names = |ratings: Vec<AgeRatingDto>| {
        ratings
            .into_iter()
            .map(|rating| (rating.name, rating.value))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(server.age_ratings(token).await),
        [
            ("Everyone".to_owned(), 0),
            ("Teen".to_owned(), 12),
            ("Adult".to_owned(), 18)
        ]
    );

    for body in [
        json!({ "name": " ", "value": 3 }),
        json!({ "name": "Kids", "value": -1 }),
        json!({}),
    ] {
        server
            .call(Method::POST, "/api/age-ratings", Some(token), Some(body))
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidAgeRatingData);
    }
    let kids = server.create_age_rating(token, "Kids", 6).await;
    let path = format!("/api/age-ratings/{kids}");
    server
        .call(
            Method::PUT,
            "/api/age-ratings/9999",
            Some(token),
            Some(json!({ "name": "x", "value": 1 })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::AgeRatingDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "", "value": 1 })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidAgeRatingData);
    let answer = server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Children", "value": 7 })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        server.age_ratings(token).await.last(),
        Some(&AgeRatingDto {
            id: kids,
            name: "Children".into(),
            value: 7
        })
    );

    // In use by a user, a serie or a library: refused.
    let user = server.add_user("child", PASSWORD, "Children", &[]).await;
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::AgeRatingInUse);
    server
        .db
        .run(move |c| {
            diesel::delete(users::table.find(user))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let serie = server.add_serie("Rated", Some("Children")).await;
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::AgeRatingInUse);
    server.rate_by_hand(serie, None).await;
    let library = server.add_library("Children").await;
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::AgeRatingInUse);
    server
        .call(Method::DELETE, &format!("/api/libraries/{library}"), Some(token), None)
        .await;

    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::AgeRatingDoesNotExist);
    assert_eq!(server.age_ratings(token).await.len(), 3);
}

#[tokio::test]
async fn age_ratings_need_their_permissions_and_the_feature() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadAgeRatings])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let teen = server.rating("Teen").await;
    let path = format!("/api/age-ratings/{teen}");
    let body = json!({ "name": "Teen", "value": 13 });

    server
        .call(Method::GET, "/api/age-ratings", Some(&nobody), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    assert_eq!(server.age_ratings(&reader).await.len(), 3);
    for (method, uri, body) in [
        (Method::POST, "/api/age-ratings", Some(body.clone())),
        (Method::PUT, path.as_str(), Some(body.clone())),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }

    server
        .set_feature(&owner.access_token, FeatureType::AgeRating, false)
        .await;
    for (method, uri, body) in [
        (Method::GET, "/api/age-ratings", None),
        (Method::POST, "/api/age-ratings", Some(body.clone())),
        (Method::PUT, path.as_str(), Some(body)),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&owner.access_token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    }
}

#[tokio::test]
async fn rating_a_library_rerates_its_series_but_keeps_manual_ratings() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let (everyone, teen, adult) = (
        server.rating("Everyone").await,
        server.rating("Teen").await,
        server.rating("Adult").await,
    );
    let library = server.add_library("Everyone").await;
    let automatic = server.add_serie("Automatic", None).await;
    let manual = server.add_serie("Manual", None).await;
    server.rate_by_hand(manual, Some(teen)).await;
    for serie in [automatic, manual] {
        server.put_in_library(serie, library).await;
    }
    let library_path = format!("/api/libraries/{library}");

    let answer = server
        .call(
            Method::PUT,
            &library_path,
            Some(token),
            Some(json!({ "name": "Library", "ageRatingId": adult })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));
    assert_eq!(server.serie_rating(manual).await, (Some(teen), true));

    // A new value keeps the series on the rating they follow.
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/age-ratings/{adult}"),
            Some(token),
            Some(json!({ "name": "Adult", "value": 21 })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));

    // Back to automatic, a serie follows its library at once.
    let mut update = serie_update("Manual");
    update["libraryId"] = json!(library);
    let answer = server
        .call(Method::PUT, &format!("/api/series/{manual}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie_rating(manual).await, (Some(adult), false));
    // Rated by hand, it keeps its own.
    let mut update = serie_update("Manual");
    update["libraryId"] = json!(library);
    update["isAgeRatingManual"] = json!(true);
    update["ageRatingId"] = json!(everyone);
    server
        .call(Method::PUT, &format!("/api/series/{manual}"), Some(token), Some(update))
        .await;
    assert_eq!(server.serie_rating(manual).await, (Some(everyone), true));

    // Without a library, an automatic serie is unrated.
    let answer = server.call(Method::DELETE, &library_path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie_rating(automatic).await, (None, false));
    assert_eq!(server.serie_rating(manual).await, (Some(everyone), true));
}

#[tokio::test]
async fn age_rating_events_reach_their_readers() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let reader_id = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadAgeRatings])
        .await;
    let nobody_id = server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut reader = connect(address, &server.sign_in("reader", PASSWORD).await.access_token).await;
    let mut nobody = connect(address, &server.sign_in("nobody", PASSWORD).await.access_token).await;

    let id = server.create_age_rating(token, "Kids", 6).await;
    let path = format!("/api/age-ratings/{id}");
    server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Kids", "value": 7 })),
        )
        .await;
    server.call(Method::DELETE, &path, Some(token), None).await;
    for user in [reader_id, nobody_id] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }
    assert_eq!(
        events(&mut reader).await,
        [
            json!({ "type": "AgeRatingCreated", "payload": { "id": id, "name": "Kids", "value": 6 } }),
            json!({ "type": "AgeRatingUpdated", "payload": { "id": id, "name": "Kids", "value": 7 } }),
            json!({ "type": "AgeRatingDeleted", "payload": id }),
        ]
    );
    assert!(events(&mut nobody).await.is_empty());
}

/// A value moves within the caller's reach only, or they could show themselves what a rating hides.
#[tokio::test]
async fn a_value_is_moved_only_within_the_callers_own_rating() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    server
        .add_user(
            "writer",
            PASSWORD,
            "Teen",
            &[Permission::WriteAgeRatings, Permission::ReadSeries],
        )
        .await;
    let token = server.sign_in("writer", PASSWORD).await.access_token;
    let (everyone, teen, adult) = (
        server.rating("Everyone").await,
        server.rating("Teen").await,
        server.rating("Adult").await,
    );
    let put = async |token: &str, id: i64, name: &str, value: i32| {
        server
            .call(
                Method::PUT,
                &format!("/api/age-ratings/{id}"),
                Some(token),
                Some(json!({ "name": name, "value": value })),
            )
            .await
    };

    // Lowering a rating above the caller's, or raising theirs past it, is refused.
    put(&token, adult, "Adult", 10)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    put(&token, teen, "Teen", 18)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    let serie = format!("/api/series/{hidden}");
    server
        .call(Method::GET, &serie, Some(&token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // Within reach, or the name alone, it changes; the owner moves any.
    assert_eq!(put(&token, everyone, "Everyone", 6).await.status, StatusCode::OK);
    assert_eq!(put(&token, teen, "Teen", 11).await.status, StatusCode::OK);
    assert_eq!(put(&token, adult, "Mature", 18).await.status, StatusCode::OK);
    assert_eq!(
        put(&owner.access_token, adult, "Mature", 10).await.status,
        StatusCode::OK
    );
    assert_eq!(
        server.call(Method::GET, &serie, Some(&token), None).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_home_rows_leave_out_the_series_rated_above_the_maximum_asked_for() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let (me, token) = (owner.user.id, owner.access_token);
    let permissions = [
        Permission::ReadSeries,
        Permission::ReadChapters,
        Permission::ReadChapterRead,
    ];
    let teen_id = server.add_user("teen", PASSWORD, "Teen", &permissions).await;
    let teen = server.sign_in("teen", PASSWORD).await.access_token;
    let permissions = [&permissions[..], &[Permission::ReadAgeRatings]].concat();
    let rater_id = server.add_user("rater", PASSWORD, "Teen", &permissions).await;
    let rater = server.sign_in("rater", PASSWORD).await.access_token;
    // One per rating, each with a chapter added and read after the one before: the rows list them from the last.
    let mut series = Vec::new();
    let mut chapters = Vec::new();
    for (day, rating) in [None, Some("Everyone"), Some("Teen"), Some("Adult")]
        .into_iter()
        .enumerate()
    {
        let serie = server.add_serie(&format!("Serie {day}"), rating).await;
        let chapter = server.add_pages(serie, 1, 2).await;
        let date = format!("2020-01-0{}T00:00:00Z", day + 1);
        server.add_read_at(chapter, me, 0, &date).await;
        server.add_read_at(chapter, teen_id, 0, &date).await;
        server.add_read_at(chapter, rater_id, 0, &date).await;
        series.push(serie);
        chapters.push(chapter);
    }
    let latest = async |token: &str, query: &str| -> Vec<i64> {
        server
            .call(
                Method::GET,
                &format!("/api/series/latest-chapters{query}"),
                Some(token),
                None,
            )
            .await
            .json::<Vec<LatestChapterDto>>()
            .into_iter()
            .map(|latest| latest.serie_id)
            .collect()
    };
    let reading = async |token: &str, query: &str| -> Vec<i64> {
        let found = server.continue_reading(token, query).await;
        found.into_iter().map(|(chapter, _)| chapter).collect()
    };
    // Those of these places in the order they were added, the last first.
    let of = |ids: &[i64], places: &[usize]| -> Vec<i64> { places.iter().map(|&place| ids[place]).collect() };

    for (token, query, places) in [
        (&token, "", &[3, 2, 1, 0][..]),
        (&token, "?maxAgeRating=18", &[3, 2, 1, 0]),
        (&token, "?maxAgeRating=12", &[2, 1, 0]),
        (&token, "?maxAgeRating=6", &[1, 0]),
        // Before the count: the row stays full.
        (&token, "?count=1&maxAgeRating=12", &[2]),
        // Never past the limit of the account.
        (&rater, "", &[2, 1, 0]),
        (&rater, "?maxAgeRating=18", &[2, 1, 0]),
        (&rater, "?maxAgeRating=0", &[1, 0]),
        // Ignored from who may not read the ratings: it would tell them.
        (&teen, "?maxAgeRating=0", &[2, 1, 0]),
    ] {
        assert_eq!(latest(token, query).await, of(&series, places), "{query}");
        assert_eq!(reading(token, query).await, of(&chapters, places), "{query}");
    }

    for path in ["/api/series/latest-chapters", "/api/me/continue-reading"] {
        server
            .call(Method::GET, &format!("{path}?maxAgeRating=teen"), Some(&token), None)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    }

    server.set_feature(&token, FeatureType::AgeRating, false).await;
    assert_eq!(latest(&token, "?maxAgeRating=0").await, of(&series, &[3, 2, 1, 0]));
    assert_eq!(reading(&token, "?maxAgeRating=0").await, of(&chapters, &[3, 2, 1, 0]));
}
