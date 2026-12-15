use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use serde_json::json;

use crate::common::{PASSWORD, Server, png};

#[tokio::test]
async fn age_rating_hides_series_and_their_chapters() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let unrated = server.add_serie("Unrated", None).await;
    let teen = server.add_serie("Teen", Some("Teen")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_chapter = server.add_chapter(adult, 1, &[("0.png", png(1, 1))]).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadSeries, Permission::ReadChapters],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;

    let seen: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&kid.access_token), None)
        .await
        .json();
    assert_eq!(seen, [unrated]);
    let all: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&owner.access_token), None)
        .await
        .json();
    assert_eq!(all, [unrated, teen, adult]);

    let looked_up: Vec<SerieDto> = server
        .call(
            Method::POST,
            "/api/series/lookup",
            Some(&kid.access_token),
            Some(json!([unrated, teen, adult, 9999])),
        )
        .await
        .json();
    assert_eq!(looked_up.iter().map(|s| s.id).collect::<Vec<_>>(), [unrated]);

    server
        .call(
            Method::GET,
            &format!("/api/series/{adult}"),
            Some(&kid.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .call(
            Method::GET,
            &format!("/api/chapters/{adult_chapter}"),
            Some(&kid.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    server
        .call(
            Method::GET,
            &format!("/api/chapters/{adult_chapter}/pages/0"),
            Some(&kid.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let serie: SerieDto = server
        .call(
            Method::GET,
            &format!("/api/series/{adult}"),
            Some(&owner.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(serie.chapter_count, 1);
}

#[tokio::test]
async fn actions_need_their_permission() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;

    let answer = server
        .call(Method::GET, "/api/series", Some(&reader.access_token), None)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(
            Method::GET,
            &format!("/api/series/{serie}/chapters"),
            Some(&reader.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}
