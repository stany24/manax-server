use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::source::SerieSourceLinkDto;
use manax_library::dto::source::SourcePluginDto;
use manax_server::db::DbError;
use manax_server::schema::serie_sources;
use serde_json::Value;
use serde_json::json;

use crate::common::{PASSWORD, Server};

pub(crate) fn source_plugin(key: &str) -> Value {
    json!({
        "key": key,
        "name": "Example",
        "hosts": ["api.example.org"],
        "search": {
            "request": {"url": "https://api.example.org/search?q=${query}"},
            "results": {"path": "results[*]"},
            "id": {"path": "id"},
            "title": {"path": "title"}
        },
        "serie": {"request": {"url": "https://api.example.org/series/${id}"}}
    })
}

#[tokio::test]
async fn source_plugins_start_empty_and_are_added_replaced_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let list = || async {
        let plugins: Vec<SourcePluginDto> = server
            .call(Method::GET, "/api/source-plugins", token, None)
            .await
            .json();
        plugins
    };
    assert!(list().await.is_empty());
    let answer = server
        .call(Method::POST, "/api/source-plugins", token, Some(source_plugin("first")))
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);

    let answer = server
        .call(
            Method::POST,
            "/api/source-plugins",
            token,
            Some(source_plugin("example")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let id: i64 = answer.json();
    server
        .call(
            Method::POST,
            "/api/source-plugins",
            token,
            Some(source_plugin("example")),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SourcePluginAlreadyExists);
    let mut outside = source_plugin("other");
    outside["serie"]["request"]["url"] = "https://elsewhere.org/${id}".into();
    server
        .call(Method::POST, "/api/source-plugins", token, Some(outside))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSourcePluginData);

    let mut renamed = source_plugin("example");
    renamed["name"] = "Renamed".into();
    let path = format!("/api/source-plugins/{id}");
    let answer = server.call(Method::PUT, &path, token, Some(renamed)).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let plugin = list().await.into_iter().find(|plugin| plugin.id == id).unwrap();
    assert_eq!(plugin.definition.name, "Renamed");
    server
        .call(Method::PUT, &path, token, Some(source_plugin("first")))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::SourcePluginAlreadyExists);
    server
        .call(Method::PUT, "/api/source-plugins/999", token, Some(source_plugin("x")))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SourcePluginDoesNotExist);

    assert_eq!(
        server.call(Method::DELETE, &path, token, None).await.status,
        StatusCode::NO_CONTENT
    );
    server
        .call(Method::DELETE, &path, token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SourcePluginDoesNotExist);
    let keys: Vec<String> = list().await.into_iter().map(|plugin| plugin.definition.key).collect();
    assert_eq!(keys, ["first"]);
}

#[tokio::test]
async fn series_are_matched_to_source_entries() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let id: i64 = server
        .call(
            Method::POST,
            "/api/source-plugins",
            token,
            Some(source_plugin("example")),
        )
        .await
        .json();
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let links_path = format!("/api/source-plugins/{id}/links");
    let set = |serie_id: i64, external_id: &str| {
        server.call(
            Method::PUT,
            &links_path,
            token,
            Some(json!({"serieId": serie_id, "externalId": external_id})),
        )
    };
    assert_eq!(set(first, "1").await.status, StatusCode::NO_CONTENT);
    assert_eq!(set(second, " 2 ").await.status, StatusCode::NO_CONTENT);
    assert_eq!(set(first, "3").await.status, StatusCode::NO_CONTENT);
    set(first, " ")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieSourceLinkData);
    set(999, "4")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    let links: Vec<SerieSourceLinkDto> = server.call(Method::GET, &links_path, token, None).await.json();
    let link = |serie_id: i64, external_id: &str| SerieSourceLinkDto {
        serie_id,
        external_id: external_id.into(),
    };
    assert_eq!(links, [link(first, "3"), link(second, "2")]);

    let answer = server
        .call(Method::DELETE, &format!("{links_path}/{first}"), token, None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let links: Vec<SerieSourceLinkDto> = server.call(Method::GET, &links_path, token, None).await.json();
    assert_eq!(links, [link(second, "2")]);

    // Deleting the plugin forgets its matches.
    server
        .call(Method::DELETE, &format!("/api/source-plugins/{id}"), token, None)
        .await;
    let left: i64 = server
        .db
        .run(|c| serie_sources::table.count().get_result(c).map_err(DbError::from))
        .await
        .unwrap();
    assert_eq!(left, 0);
    server
        .call(Method::GET, &links_path, token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SourcePluginDoesNotExist);
}

#[tokio::test]
async fn source_plugins_are_the_owners_alone() {
    let server = Server::start().await;
    let every: Vec<Permission> = Permission::ALL.to_vec();
    server.add_user("admin", PASSWORD, "Adult", &every).await;
    let admin = server.sign_in("admin", PASSWORD).await.access_token;
    let token = Some(admin.as_str());
    for (method, path, body) in [
        (Method::GET, "/api/source-plugins", None),
        (Method::POST, "/api/source-plugins", Some(source_plugin("x"))),
        (Method::DELETE, "/api/source-plugins/1", None),
        (Method::GET, "/api/source-plugins/1/links", None),
    ] {
        server
            .call(method, path, token, body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}
