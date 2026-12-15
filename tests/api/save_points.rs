use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::save_point::SavePointDto;
use manax_library::dto::user::UserRole;
use serde_json::json;

use crate::common::{PASSWORD, Server};

#[tokio::test]
async fn save_points_are_created_read_and_listed() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let folder = server.dir.path().join("other");
    std::fs::create_dir(&folder).unwrap();

    // Written with a trailing separator and a dot: stored one way.
    let answer = server
        .call(
            Method::POST,
            "/api/save-points",
            token,
            Some(json!({ "path": format!("{}/./", folder.display()) })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let id: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/save-points/{id}"));

    let ids: Vec<i64> = server.call(Method::GET, "/api/save-points", token, None).await.json();
    assert_eq!(ids, vec![server.save_point_id, id]);
    let save_point: SavePointDto = server
        .call(Method::GET, &format!("/api/save-points/{id}"), token, None)
        .await
        .json();
    assert_eq!(save_point.path, folder.to_string_lossy());
    server
        .call(Method::GET, "/api/save-points/999", token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SavePointDoesNotExist);
}

#[tokio::test]
async fn missing_relative_duplicate_and_nested_save_points_are_refused() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let inner = server.save_point.join("inner");
    std::fs::create_dir(&inner).unwrap();
    let post = |path: String| server.call(Method::POST, "/api/save-points", token, Some(json!({ "path": path })));

    post(server.dir.path().join("missing").to_string_lossy().into_owned())
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::SavePointPathDoesNotExist);
    post("save".to_owned())
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::SavePointPathDoesNotExist);
    post(format!("{}/", server.save_point.display()))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SavePointAlreadyExists);
    post(inner.to_string_lossy().into_owned())
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SavePointCannotBeNested);
    post(server.dir.path().to_string_lossy().into_owned())
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SavePointCannotBeNested);
    // A link does not hide that it lies inside one.
    let link = server.dir.path().join("link");
    std::os::unix::fs::symlink(&inner, &link).unwrap();
    post(link.to_string_lossy().into_owned())
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SavePointCannotBeNested);

    let ids: Vec<i64> = server.call(Method::GET, "/api/save-points", token, None).await.json();
    assert_eq!(ids, vec![server.save_point_id]);
}

#[tokio::test]
async fn save_points_are_the_owners_alone() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    // Every permission, yet not the owner.
    server.add_user("admin", PASSWORD, "Adult", Permission::ALL).await;
    let admin = server.sign_in("admin", PASSWORD).await;
    server.set_role(admin.user.id, UserRole::Admin).await;
    let token = Some(admin.access_token.as_str());

    let folder = json!({ "path": server.dir.path().to_string_lossy() });
    let save_point = format!("/api/save-points/{}", server.save_point_id);
    let preview = format!("{save_point}/deletion-preview");
    for (method, uri, body) in [
        (Method::GET, "/api/save-points", None),
        (Method::POST, "/api/save-points", Some(folder.clone())),
        (Method::GET, "/api/save-points/deletions", None),
        (Method::GET, save_point.as_str(), None),
        (Method::DELETE, save_point.as_str(), None),
        (Method::GET, preview.as_str(), None),
        (Method::POST, "/api/filesystem", Some(folder)),
    ] {
        server
            .call(method, uri, token, body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}
