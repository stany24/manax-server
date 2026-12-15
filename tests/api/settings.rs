use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::setting::SettingsDataDto;
use serde_json::json;

use crate::common::{PASSWORD, Server};

#[tokio::test]
async fn settings_are_read_and_replaced() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());

    let current: SettingsDataDto = server.call(Method::GET, "/api/settings", token, None).await.json();
    assert_eq!(current, SettingsDataDto::default());

    let wanted = SettingsDataDto {
        poster_quality: 42,
        image_format: ImageFormat::Png,
        ..SettingsDataDto::default()
    };
    let answer = server
        .call(
            Method::PUT,
            "/api/settings",
            token,
            Some(serde_json::to_value(wanted).unwrap()),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let current: SettingsDataDto = server.call(Method::GET, "/api/settings", token, None).await.json();
    assert_eq!(current, wanted);
    let stored: SettingsDataDto =
        serde_json::from_slice(&std::fs::read(server.dir.path().join("settings.json")).unwrap()).unwrap();
    assert_eq!(stored, wanted);
}

#[tokio::test]
async fn invalid_settings_are_refused() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());

    for invalid in [
        json!({ "posterQuality": 0 }),
        json!({ "bannerQuality": 101 }),
        json!({ "maxChapterWidth": 100, "minChapterWidth": 200 }),
    ] {
        server
            .call(Method::PUT, "/api/settings", token, Some(invalid))
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSettings);
    }
    let current: SettingsDataDto = server.call(Method::GET, "/api/settings", token, None).await.json();
    assert_eq!(current, SettingsDataDto::default());
}

#[tokio::test]
async fn settings_need_their_permission() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadServerSettings])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let token = Some(reader.access_token.as_str());

    let answer = server.call(Method::GET, "/api/settings", token, None).await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(Method::PUT, "/api/settings", token, Some(json!({})))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}
