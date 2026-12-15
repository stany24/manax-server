use axum::Router;
use axum::body::Body;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use http_body_util::BodyExt;
use manax_library::ErrorCode;
use manax_server::db::DbError;
use manax_server::pipeline;
use manax_server::rate_limit::RateLimiter;
use manax_server::schema::login_attempts;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;
use tower::ServiceExt;

use crate::common::{Answer, PASSWORD, Server, Setup, png};

#[tokio::test]
async fn lookups_are_bounded() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let ids: Vec<i64> = (0..1001).collect();
    server
        .call(
            Method::POST,
            "/api/series/lookup",
            Some(&owner.access_token),
            Some(json!(ids)),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::TooManySeriesRequested);
}

pub(crate) fn raw(method: Method, uri: &str, content_type: Option<&str>, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    request.body(body.into()).unwrap()
}

#[tokio::test]
async fn framework_refusals_answer_their_error_code() {
    let server = Server::start().await;
    let json = Some("application/json");

    server
        .send(raw(Method::POST, "/api/auth/login", json, "{\"username\": "))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    // Well-formed, but not a login.
    server
        .send(raw(Method::POST, "/api/auth/login", json, "{\"username\": 3}"))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    server
        .send(raw(Method::POST, "/api/auth/login", Some("text/plain"), "{}"))
        .await
        .assert_refused(StatusCode::UNSUPPORTED_MEDIA_TYPE, ErrorCode::UnsupportedMediaType);
    server
        .send(raw(Method::POST, "/api/auth/login", None, "{}"))
        .await
        .assert_refused(StatusCode::UNSUPPORTED_MEDIA_TYPE, ErrorCode::UnsupportedMediaType);

    let wrong_method = server.send(raw(Method::DELETE, "/api/auth/login", None, "")).await;
    wrong_method.assert_refused(StatusCode::METHOD_NOT_ALLOWED, ErrorCode::MethodNotAllowed);
    assert_eq!(wrong_method.headers[header::ALLOW], "POST");
    assert_eq!(wrong_method.headers[header::CONTENT_TYPE], "application/json");

    let huge = format!(
        "{{\"username\": \"{}\", \"password\": \"x\"}}",
        "a".repeat(3 * 1024 * 1024)
    );
    server
        .send(raw(Method::POST, "/api/auth/login", json, huge))
        .await
        .assert_refused(StatusCode::PAYLOAD_TOO_LARGE, ErrorCode::RequestTooLarge);

    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .call(Method::GET, "/api/chapters/abc", Some(&owner.access_token), None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    // The refusals of the routes are left as they are.
    server
        .send(raw(Method::GET, "/api/nothing", None, ""))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::EndpointDoesNotExist);
    server
        .send(raw(Method::GET, "/api/chapters/1", None, ""))
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::TokenRequired);
}

#[tokio::test]
async fn a_panic_answers_500_with_a_trace_id() {
    let app = pipeline::wrap(Router::new().route(
        "/panic",
        axum::routing::get(|| async {
            panic!("boom");
        }),
    ));
    let response = app.oneshot(raw(Method::GET, "/panic", None, "")).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let answer = Answer { status, headers, body };
    answer.assert_refused(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::InternalServerError);
    assert_eq!(answer.headers[pipeline::TRACE_ID_HEADER].len(), 36);
}

#[tokio::test]
async fn a_request_past_its_time_limit_answers_busy() {
    let routes = Router::new().route(
        "/slow",
        axum::routing::get(|| async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }),
    );
    let app = pipeline::wrap(pipeline::time_limit(routes, std::time::Duration::from_millis(50)));
    let response = app.oneshot(raw(Method::GET, "/slow", None, "")).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Answer { status, headers, body }.assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
}

#[tokio::test]
async fn cross_origin_requests_are_not_allowed() {
    let server = Server::start().await;
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/auth/login")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
        .body(Body::empty())
        .unwrap();
    let answer = server.send(preflight).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(
        !answer
            .headers
            .keys()
            .any(|name| name.as_str().starts_with("access-control-")),
        "{:?}",
        answer.headers
    );

    let mut headers = HeaderMap::new();
    headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    let answer = server
        .call_with(Method::GET, "/api/chapters/1", None, None, headers)
        .await;
    assert!(!answer.headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
}

pub(crate) fn forwarded_for(address: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", address.parse().unwrap());
    headers
}

/// The login lockout counts per address: the address it saw is the one the failures are stored under.
pub(crate) async fn failed_login_origins(server: &Server) -> Vec<String> {
    server
        .db
        .run(|c| {
            login_attempts::table
                .select(login_attempts::origin)
                .load::<String>(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_client_address_is_forwarded_by_trusted_proxies_only() {
    let wrong = Some(json!({ "username": "owner", "password": "wrong" }));

    // Loopback is trusted.
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server
        .call_with(
            Method::POST,
            "/api/auth/login",
            None,
            wrong.clone(),
            forwarded_for("203.0.113.9"),
        )
        .await;
    assert!(failed_login_origins(&server).await.contains(&"203.0.113.9".to_owned()));

    // A configured proxy is.
    let server = Server::start_with(Setup {
        peer: SocketAddr::from(([172, 18, 0, 2], 40000)),
        trusted_proxies: vec!["172.16.0.0/12".parse().unwrap()],
        ..Setup::default()
    })
    .await;
    server.sign_in("owner", PASSWORD).await;
    server
        .call_with(
            Method::POST,
            "/api/auth/login",
            None,
            wrong.clone(),
            forwarded_for("10.1.0.1, 203.0.113.9"),
        )
        .await;
    assert!(failed_login_origins(&server).await.contains(&"203.0.113.9".to_owned()));

    // Anyone else is not.
    let server = Server::start_with(Setup {
        peer: SocketAddr::from(([192, 0, 2, 7], 40000)),
        ..Setup::default()
    })
    .await;
    server.sign_in("owner", PASSWORD).await;
    server
        .call_with(
            Method::POST,
            "/api/auth/login",
            None,
            wrong,
            forwarded_for("203.0.113.9"),
        )
        .await;
    let origins = failed_login_origins(&server).await;
    assert!(origins.contains(&"192.0.2.7".to_owned()), "{origins:?}");
    assert!(!origins.contains(&"203.0.113.9".to_owned()));
}

#[tokio::test]
async fn pages_are_rate_limited_per_address() {
    let server = Server::start_with(Setup {
        pages: Some(RateLimiter::new(2, Duration::from_millis(500), 1)),
        ..Setup::default()
    })
    .await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    let page = format!("/api/chapters/{chapter}/pages/0");

    for _ in 0..2 {
        let answer = server.call(Method::GET, &page, token, None).await;
        assert_eq!(answer.status, StatusCode::OK);
    }
    // One waits for the next token, the other finds the queue full.
    let (first, second) = tokio::join!(
        server.call(Method::GET, &page, token, None),
        server.call(Method::GET, &page, token, None)
    );
    let (waited, refused) = if first.status == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(waited.status, StatusCode::OK);
    refused.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyRequests);
    assert_eq!(refused.headers[header::RETRY_AFTER], "1");

    // Another address has its own bucket, and other endpoints are not limited.
    let other = server
        .call_with(Method::GET, &page, token, None, forwarded_for("203.0.113.9"))
        .await;
    assert_eq!(other.status, StatusCode::OK);
    let chapter = server
        .call(Method::GET, &format!("/api/chapters/{chapter}"), token, None)
        .await;
    assert_eq!(chapter.status, StatusCode::OK);
}
