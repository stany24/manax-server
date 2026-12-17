use axum::http::Method;
use axum::http::StatusCode;
use chrono::{TimeDelta, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::limits::{PasswordRulesDto, ServerLimitsDto};
use manax_library::dto::permission::Permission;
use manax_server::db::DbError;
use manax_server::schema::sessions;
use serde_json::json;

use crate::chapter_uploads::post_chapter;
use crate::common::{PASSWORD, Server};
use crate::uploads::upload;

async fn set(server: &Server, token: &str, limits: ServerLimitsDto) {
    let body = serde_json::to_value(limits).unwrap();
    let answer = server.call(Method::PUT, "/api/limits", Some(token), Some(body)).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn the_owner_reads_and_replaces_the_limits() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();

    let current: ServerLimitsDto = server.call(Method::GET, "/api/limits", Some(token), None).await.json();
    assert_eq!(current, ServerLimitsDto::default());

    let wanted = ServerLimitsDto {
        session_lifetime_days: 7,
        refresh_idle_days: 2,
        ..ServerLimitsDto::default()
    };
    set(&server, token, wanted).await;
    let current: ServerLimitsDto = server.call(Method::GET, "/api/limits", Some(token), None).await.json();
    assert_eq!(current, wanted);
    let stored: ServerLimitsDto =
        serde_json::from_slice(&std::fs::read(server.dir.path().join("limits.json")).unwrap()).unwrap();
    assert_eq!(stored, wanted);

    server
        .call(
            Method::PUT,
            "/api/limits",
            Some(token),
            Some(json!({ "minPasswordLength": 1 })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSettings);
}

#[tokio::test]
async fn the_limits_are_the_owners_alone() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server
        .add_user(
            "admin",
            PASSWORD,
            "Adult",
            &[Permission::ReadServerSettings, Permission::WriteServerSettings],
        )
        .await;
    let admin = server.sign_in("admin", PASSWORD).await;
    let token = Some(admin.access_token.as_str());

    let read = server.call(Method::GET, "/api/limits", token, None).await;
    assert_eq!(read.status, StatusCode::FORBIDDEN);
    let written = server.call(Method::PUT, "/api/limits", token, Some(json!({}))).await;
    assert_eq!(written.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_shortest_password_is_told_and_asked_for() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    set(
        &server,
        token,
        ServerLimitsDto {
            min_password_length: 20,
            ..ServerLimitsDto::default()
        },
    )
    .await;

    let rules: PasswordRulesDto = server
        .call(Method::GET, "/api/auth/password-rules", None, None)
        .await
        .json();
    assert_eq!(rules.min_length, 20);
    let change = json!({ "currentPassword": PASSWORD, "newPassword": PASSWORD });
    server
        .call(Method::PUT, "/api/me/password", Some(token), Some(change))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);
}

#[tokio::test]
async fn a_shortened_lifetime_ends_the_older_sessions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .db
        .run(|c| {
            diesel::update(sessions::table)
                .set(sessions::created.eq(Utc::now() - TimeDelta::days(3)))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    set(
        &server,
        &owner.access_token,
        ServerLimitsDto {
            session_lifetime_days: 2,
            refresh_idle_days: 2,
            ..ServerLimitsDto::default()
        },
    )
    .await;

    let body = json!({ "refreshToken": owner.refresh_token });
    let answer = server.call(Method::POST, "/api/auth/refresh", None, Some(body)).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn chapters_over_the_limits_are_refused() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    set(
        &server,
        token,
        ServerLimitsDto {
            max_chapter_pages: 100,
            ..ServerLimitsDto::default()
        },
    )
    .await;

    let fields = [("serieId", serie.to_string()), ("number", "1".to_owned())];
    post_chapter(&server, "/api/chapters", token, &fields, 101)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidChapterData);
    let taken = post_chapter(&server, "/api/chapters", token, &fields, 100).await;
    assert_eq!(taken.status, StatusCode::CREATED);
}

#[tokio::test]
async fn an_image_over_the_limit_is_refused() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let limits = ServerLimitsDto {
        max_image_upload_mb: 1,
        ..ServerLimitsDto::default()
    };
    set(&server, &token, limits).await;

    let uri = format!("/api/series/{serie}/poster");
    let over = vec![0; 1024 * 1024 + 1];
    upload(&server, &uri, &token, &over, false)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPosterData);
    // Far past the limit, the form itself is refused.
    let far_over = vec![0; 12 * 1024 * 1024];
    let answer = upload(&server, &uri, &token, &far_over, false).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
}
