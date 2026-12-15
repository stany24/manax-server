use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie_link::SerieLinkCandidateDto;
use manax_library::dto::serie_link::SerieLinkDto;
use manax_server::db::DbError;
use manax_server::schema::alternative_titles;
use serde_json::json;

use crate::common::{PASSWORD, Server, png};

impl Server {
    pub(crate) async fn candidates(&self, token: &str, query: &str) -> Vec<SerieLinkCandidateDto> {
        let uri = format!("/api/serie-links/candidates?{query}");
        self.call(Method::GET, &uri, Some(token), None).await.json()
    }

    pub(crate) async fn add_alternative_title(&self, serie_id: i64, name: &str) {
        let name = name.to_owned();
        self.db
            .run(move |c| {
                diesel::insert_into(alternative_titles::table)
                    .values((
                        alternative_titles::serie_id.eq(serie_id),
                        alternative_titles::name.eq(name),
                        alternative_titles::language.eq("fr"),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn serie_links_are_set_repointed_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let directory = "/home/me/up & down/First";
    let put = async |directory: &str, serie: i64| {
        let body = json!({ "directory": directory, "serieId": serie });
        server.call(Method::PUT, "/api/serie-links", token, Some(body)).await
    };
    let links =
        async || -> Vec<SerieLinkDto> { server.call(Method::GET, "/api/serie-links", token, None).await.json() };

    assert_eq!(put(directory, first).await.status, StatusCode::OK);
    assert_eq!(put(directory, second).await.status, StatusCode::OK);
    assert_eq!(
        links().await,
        [SerieLinkDto {
            directory: directory.to_owned(),
            serie_id: second
        }]
    );

    put(" ", first)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieLinkData);
    put(&"a".repeat(256), first)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieLinkData);
    put("Other", 999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    let uri = "/api/serie-links?directory=%2Fhome%2Fme%2Fup+%26+down%2FFirst";
    let deleted = server.call(Method::DELETE, uri, token, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    server
        .call(Method::DELETE, uri, token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieLinkDoesNotExist);

    // Deleting the serie deletes its links.
    assert_eq!(put(directory, first).await.status, StatusCode::OK);
    let uri = format!("/api/series/{first}");
    assert!(server.call(Method::DELETE, &uri, token, None).await.status.is_success());
    assert_eq!(links().await, []);
}

#[tokio::test]
async fn serie_links_to_hidden_series_are_left_alone() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let open = server.add_serie("Open", None).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::UploadChapter])
        .await;
    server.add_user("reader", PASSWORD, "Everyone", &[]).await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let kid = Some(kid.access_token.as_str());
    let body = |serie: i64| Some(json!({ "directory": "folder", "serieId": serie }));
    let uri = "/api/serie-links";

    let set = server
        .call(Method::PUT, uri, Some(&owner.access_token), body(adult))
        .await;
    assert_eq!(set.status, StatusCode::OK);

    let links: Vec<SerieLinkDto> = server.call(Method::GET, uri, kid, None).await.json();
    assert_eq!(links, []);
    server
        .call(Method::PUT, uri, kid, body(open))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SerieLinkAlreadyExists);
    server
        .call(Method::PUT, uri, kid, body(adult))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .call(Method::DELETE, "/api/serie-links?directory=folder", kid, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieLinkDoesNotExist);

    for (method, uri, body) in [
        (Method::GET, uri, None),
        (Method::PUT, uri, body(open)),
        (Method::DELETE, "/api/serie-links?directory=folder", None),
        (Method::GET, "/api/serie-links/candidates?directory=Open", None),
    ] {
        server
            .call(method, uri, Some(&reader.access_token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn serie_link_candidates_match_by_name_and_chapter() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let one = server.add_serie("Serie 1", None).await;
    let two = server.add_serie("Zed", None).await;
    let three = server.add_serie("Alpha", None).await;
    server.add_chapter(one, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(one, 2, &[("0.png", png(1, 1))]).await;
    server.add_chapter(two, 1, &[("0.png", png(1, 1))]).await;
    server.add_alternative_title(two, "Shared").await;
    server.add_alternative_title(three, "Shared").await;
    server.add_alternative_title(three, "Troisième Série").await;
    let found = |serie_id, last_chapter, matches_name, matches_chapter| SerieLinkCandidateDto {
        serie_id,
        last_chapter,
        matches_name,
        matches_chapter,
    };

    // Title inside the folder name, whole words only.
    assert_eq!(
        server.candidates(token, "directory=Serie_1+%5BEN%5D").await,
        [found(one, Some(2), true, false)]
    );
    assert_eq!(server.candidates(token, "directory=Series+10").await, []);
    // Alternative title.
    assert_eq!(
        server.candidates(token, "directory=troisi%C3%A8me+s%C3%A9rie").await,
        [found(three, None, true, false)]
    );
    // Last chapter just before the first local one.
    assert_eq!(
        server.candidates(token, "directory=Unrelated&firstChapter=3").await,
        [found(one, Some(2), false, true)]
    );
    assert_eq!(server.candidates(token, "directory=Unrelated&firstChapter=0").await, []);
    assert_eq!(server.candidates(token, "directory=%5B%5D+-+()").await, []);
    // Name and chapter before name alone, whatever the titles.
    assert_eq!(
        server.candidates(token, "directory=Shared&firstChapter=2").await,
        [found(two, Some(1), true, true), found(three, None, true, false)]
    );
    // Ties by title.
    assert_eq!(
        server.candidates(token, "directory=Shared").await,
        [found(three, None, true, false), found(two, Some(1), true, false)]
    );
}

#[tokio::test]
async fn serie_link_candidates_are_age_rated() {
    let server = Server::start().await;
    server.add_serie("Adult", Some("Adult")).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::UploadChapter])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    assert_eq!(server.candidates(&kid.access_token, "directory=Adult").await, []);
}
