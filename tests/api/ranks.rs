use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::RankDto;
use manax_library::dto::rank::UserRankDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::users;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{connect, events};

impl Server {
    pub(crate) async fn ranks(&self, token: &str) -> Vec<RankDto> {
        self.call(Method::GET, "/api/ranks", Some(token), None).await.json()
    }

    pub(crate) async fn rank(&self, token: &str, name: &str) -> i64 {
        let found = self.ranks(token).await.into_iter().find(|rank| rank.name == name);
        found.unwrap().id
    }

    pub(crate) async fn rank_serie(&self, token: &str, serie: i64, rank: i64) -> Answer {
        self.call(
            Method::POST,
            "/api/me/ranks",
            Some(token),
            Some(json!({ "serieId": serie, "rankId": rank })),
        )
        .await
    }

    pub(crate) async fn my_ranks(&self, token: &str) -> Vec<(i64, i64)> {
        let ranks: Vec<UserRankDto> = self.call(Method::GET, "/api/me/ranks", Some(token), None).await.json();
        ranks.into_iter().map(|rank| (rank.serie_id, rank.rank_id)).collect()
    }

    pub(crate) async fn delete_rank(&self, token: &str, id: i64, action: &str) -> Answer {
        self.call(
            Method::DELETE,
            &format!("/api/ranks/{id}?action={action}"),
            Some(token),
            None,
        )
        .await
    }
}

pub(crate) const ALL_RANKS: [Permission; 4] = [
    Permission::ReadRanks,
    Permission::WriteRanks,
    Permission::DeleteRanks,
    Permission::SetMyRank,
];

#[tokio::test]
async fn ranks_are_seeded_created_updated_and_refused_when_taken_or_blank() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    let ranks = server.ranks(token).await;
    assert_eq!(ranks.len(), 8);
    assert_eq!((ranks[0].name.as_str(), ranks[0].value), ("E", 2));
    assert_eq!((ranks[7].name.as_str(), ranks[7].value), ("SSS", 16));

    let answer = server
        .call(
            Method::POST,
            "/api/ranks",
            Some(token),
            Some(json!({ "value": 20, "name": "Legend" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let id: i64 = answer.json();
    assert_eq!(server.rank(token, "Legend").await, id);
    for body in [
        json!({ "value": 21, "name": "SS" }),
        json!({ "value": 16, "name": "Other" }),
    ] {
        server
            .call(Method::POST, "/api/ranks", Some(token), Some(body))
            .await
            .assert_refused(StatusCode::CONFLICT, ErrorCode::RankAlreadyExists);
    }
    server
        .call(
            Method::POST,
            "/api/ranks",
            Some(token),
            Some(json!({ "value": 22, "name": "  " })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRankData);

    let path = format!("/api/ranks/{id}");
    let put = |body| server.call(Method::PUT, &path, Some(token), Some(body));
    assert_eq!(
        put(json!({ "value": 20, "name": "Mythic" })).await.status,
        StatusCode::OK
    );
    assert_eq!(server.rank(token, "Mythic").await, id);
    put(json!({ "value": 14, "name": "Mythic" }))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::RankAlreadyExists);
    put(json!({ "value": 20, "name": "" }))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRankData);
    server
        .call(
            Method::PUT,
            "/api/ranks/99999",
            Some(token),
            Some(json!({ "value": 1, "name": "x" })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::RankDoesNotExist);
}

#[tokio::test]
async fn deleting_a_rank_removes_or_moves_what_every_user_ranked() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    server.add_user("reader", PASSWORD, "Adult", &ALL_RANKS).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let (a, b, c, e) = (
        server.rank(token, "A").await,
        server.rank(token, "B").await,
        server.rank(token, "C").await,
        server.rank(token, "E").await,
    );
    let (sss, serie1, serie2) = (
        server.rank(token, "SSS").await,
        server.add_serie("One", None).await,
        server.add_serie("Two", None).await,
    );
    for (who, serie, rank) in [(token, serie1, b), (token, serie2, c), (&reader, serie1, b)] {
        assert_eq!(server.rank_serie(who, serie, rank).await.status, StatusCode::OK);
    }

    // Moves to the next rank by value: B (8) goes to A (10) for both users.
    assert_eq!(
        server.delete_rank(token, b, "MoveAbove").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.my_ranks(token).await, [(serie1, a), (serie2, c)]);
    assert_eq!(server.my_ranks(&reader).await, [(serie1, a)]);
    // C (6) goes below to D (4)... after D is gone to E (2).
    let d = server.rank(token, "D").await;
    assert_eq!(
        server.delete_rank(token, d, "Remove").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server.delete_rank(token, c, "MoveBelow").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.my_ranks(token).await, [(serie1, a), (serie2, e)]);
    // The default removes what was ranked.
    let answer = server
        .call(Method::DELETE, &format!("/api/ranks/{a}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.my_ranks(token).await, [(serie2, e)]);
    assert!(server.my_ranks(&reader).await.is_empty());

    // Nothing below the lowest, nothing above the highest: refused, and nothing changes.
    server
        .delete_rank(token, e, "MoveBelow")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NoRankToMoveTo);
    server
        .delete_rank(token, sss, "MoveAbove")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NoRankToMoveTo);
    assert_eq!(server.my_ranks(token).await, [(serie2, e)]);
    assert!(server.ranks(token).await.iter().any(|rank| rank.id == sss));
    server
        .delete_rank(token, 99999, "Remove")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::RankDoesNotExist);
    assert_eq!(
        server.delete_rank(token, e, "Sideways").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn moving_ranks_also_moves_series_hidden_from_the_caller() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    server.add_user("kid", PASSWORD, "Everyone", &ALL_RANKS).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let (b, a) = (server.rank(token, "B").await, server.rank(token, "A").await);
    let open = server.add_serie("Open", Some("Everyone")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    assert_eq!(server.rank_serie(token, adult, b).await.status, StatusCode::OK);
    assert_eq!(server.rank_serie(&kid, open, b).await.status, StatusCode::OK);
    // A hidden serie cannot be ranked.
    server
        .rank_serie(&kid, adult, b)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    assert_eq!(
        server.delete_rank(&owner.access_token, b, "MoveAbove").await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.my_ranks(token).await, [(adult, a)]);
    assert_eq!(server.my_ranks(&kid).await, [(open, a)]);
    // The kid's own list never shows what is hidden from them.
    server
        .db
        .run(move |c| {
            diesel::insert_into(manax_server::schema::user_ranks::table)
                .values((
                    manax_server::schema::user_ranks::user_id.eq(owner_of_kid(c)),
                    manax_server::schema::user_ranks::serie_id.eq(adult),
                    manax_server::schema::user_ranks::rank_id.eq(a),
                ))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(server.my_ranks(&kid).await, [(open, a)]);
}

pub(crate) fn owner_of_kid(connection: &mut SqliteConnection) -> i64 {
    users::table
        .filter(users::username.eq("kid"))
        .select(users::id)
        .first(connection)
        .unwrap()
}

#[tokio::test]
async fn ranking_a_serie_replaces_the_previous_rank_and_filters_the_search() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    let (a, b) = (server.rank(token, "A").await, server.rank(token, "B").await);
    let (one, two) = (server.add_serie("One", None).await, server.add_serie("Two", None).await);
    server.rank_serie(token, one, a).await;
    server.rank_serie(token, two, b).await;
    server.rank_serie(token, one, b).await;
    assert_eq!(server.my_ranks(token).await, [(one, b), (two, b)]);
    server.rank_serie(token, two, a).await;
    assert_eq!(server.search(token, json!({ "includedRanks": [a] })).await, [two]);
    assert_eq!(server.search(token, json!({ "includedRanks": [b] })).await, [one]);
    assert_eq!(server.search(token, json!({ "excludedRanks": [b] })).await, [two]);
    server
        .rank_serie(token, 99999, a)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .rank_serie(token, one, 99999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::RankDoesNotExist);
}

#[tokio::test]
async fn a_rank_given_is_dropped_by_its_user_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    server
        .add_user(
            "ranker",
            PASSWORD,
            "Adult",
            &[Permission::ReadRanks, Permission::SetMyRank],
        )
        .await;
    let ranker = server.sign_in("ranker", PASSWORD).await.access_token;
    let a = server.rank(token, "A").await;
    let (one, two) = (server.add_serie("One", None).await, server.add_serie("Two", None).await);
    server.rank_serie(token, one, a).await;
    server.rank_serie(token, two, a).await;
    server.rank_serie(&ranker, one, a).await;
    let unrank = |token: String, serie: i64| {
        let server = &server;
        async move {
            server
                .call(Method::DELETE, &format!("/api/me/ranks/{serie}"), Some(&token), None)
                .await
        }
    };
    assert_eq!(unrank(token.to_owned(), one).await.status, StatusCode::NO_CONTENT);
    assert_eq!(server.my_ranks(token).await, [(two, a)]);
    assert_eq!(server.my_ranks(&ranker).await, [(one, a)]);
    // Nothing left to drop.
    assert_eq!(unrank(token.to_owned(), one).await.status, StatusCode::NO_CONTENT);
    unrank(token.to_owned(), 99999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
}

#[tokio::test]
async fn ranks_need_their_permissions_and_the_feature() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadRanks])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let body = json!({ "value": 30, "name": "X" });
    let rank_body = json!({ "serieId": 1, "rankId": 1 });
    let requests = [
        (Method::GET, "/api/ranks", None),
        (Method::POST, "/api/ranks", Some(body.clone())),
        (Method::PUT, "/api/ranks/1", Some(body)),
        (Method::DELETE, "/api/ranks/1", None),
        (Method::GET, "/api/me/ranks", None),
        (Method::POST, "/api/me/ranks", Some(rank_body)),
        (Method::DELETE, "/api/me/ranks/1", None),
    ];
    // Off by default.
    for (method, uri, body) in requests.clone() {
        server
            .call(method, uri, Some(token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    }
    server.set_feature(token, FeatureType::Ranks, true).await;
    assert_eq!(server.ranks(&reader).await.len(), 8);
    assert!(server.my_ranks(&reader).await.is_empty());
    for (method, uri, body) in requests.clone() {
        let readable = method == Method::GET;
        let answer = server.call(method.clone(), uri, Some(&nobody), body.clone()).await;
        answer.assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        if !readable {
            server
                .call(method, uri, Some(&reader), body)
                .await
                .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        }
    }
}

#[tokio::test]
async fn rank_events_reach_their_readers() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::Ranks, true).await;
    let reader_id = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadRanks])
        .await;
    let nobody_id = server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut reader = connect(address, &server.sign_in("reader", PASSWORD).await.access_token).await;
    let mut nobody = connect(address, &server.sign_in("nobody", PASSWORD).await.access_token).await;

    let id: i64 = server
        .call(
            Method::POST,
            "/api/ranks",
            Some(token),
            Some(json!({ "value": 30, "name": "X" })),
        )
        .await
        .json();
    server
        .call(
            Method::PUT,
            &format!("/api/ranks/{id}"),
            Some(token),
            Some(json!({ "value": 31, "name": "X" })),
        )
        .await;
    server.delete_rank(token, id, "Remove").await;
    for user in [reader_id, nobody_id] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }
    assert_eq!(
        events(&mut reader).await,
        [
            json!({ "type": "RankCreated", "payload": { "id": id, "value": 30, "name": "X" } }),
            json!({ "type": "RankUpdated", "payload": { "id": id, "value": 31, "name": "X" } }),
            json!({ "type": "RankDeleted", "payload": id }),
        ]
    );
    assert!(events(&mut nobody).await.is_empty());
}
