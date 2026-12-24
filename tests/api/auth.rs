use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserLoginResultDto;
use manax_library::dto::user::UserRole;
use manax_server::auth::lockout;
use manax_server::auth::lockout::AttemptKind;
use manax_server::db::DbError;
use manax_server::schema::login_attempts;
use manax_server::schema::sessions;
use manax_server::schema::users;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server, Setup};

#[tokio::test]
async fn first_sign_in_claims_the_server() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    assert_eq!(owner.user.role, UserRole::Owner);
    assert_eq!(owner.user.age_rating_id, server.rating("Adult").await);

    let series = server
        .call(Method::GET, "/api/series", Some(&owner.access_token), None)
        .await;
    assert_eq!(series.json::<Vec<i64>>(), Vec::<i64>::new());

    server
        .login("owner", "wrong")
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server
        .login("nobody", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server.sign_in("owner", PASSWORD).await;
}

#[tokio::test]
async fn the_api_document_and_docs_ui_are_served_in_development_only() {
    let server = Server::start().await;
    for path in ["/openapi/v1.json", "/scalar"] {
        server
            .call(Method::GET, path, None, None)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::EndpointDoesNotExist);
    }
    let server = Server::start_with(Setup {
        development: true,
        ..Setup::default()
    })
    .await;
    let document: serde_json::Value = server.call(Method::GET, "/openapi/v1.json", None, None).await.json();
    assert!(document["paths"]["/api/series/{id}"]["get"].is_object());
    assert_eq!(
        server.call(Method::GET, "/scalar", None, None).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn requests_need_a_valid_token() {
    let server = Server::start().await;
    server
        .call(Method::GET, "/api/series", None, None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::TokenRequired);
    server
        .call(Method::GET, "/api/series", Some("forged"), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .call(Method::GET, "/api/nothing-here", None, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::EndpointDoesNotExist);
}

#[tokio::test]
async fn signing_out_ends_the_session() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let answer = server
        .call(Method::POST, "/api/auth/logout", Some(&owner.access_token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::GET, "/api/series", Some(&owner.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .call(
            Method::POST,
            "/api/auth/refresh",
            None,
            Some(json!({ "refreshToken": owner.refresh_token })),
        )
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
}

#[tokio::test]
async fn refresh_tokens_are_good_for_one_refresh_and_a_reuse_ends_the_session() {
    let server = Server::start().await;
    let refresh = |token: String| {
        let body = json!({ "refreshToken": token });
        let server = &server;
        async move { server.call(Method::POST, "/api/auth/refresh", None, Some(body)).await }
    };
    let first = server.sign_in("owner", PASSWORD).await.refresh_token;
    let other_device = server.sign_in("owner", PASSWORD).await;

    let second: UserLoginResultDto = refresh(first.clone()).await.json();
    let third: UserLoginResultDto = refresh(second.refresh_token.clone()).await.json();
    let series = server
        .call(Method::GET, "/api/series", Some(&third.access_token), None)
        .await;
    assert_eq!(series.status, StatusCode::OK);

    // `second` was traded already: one of its holders stole it, so the session ends for both.
    refresh(second.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .call(Method::GET, "/api/series", Some(&third.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    refresh(third.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    // Older tokens are unknown by then.
    refresh(first)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);

    // The user's other sessions go on.
    let _renewed: UserLoginResultDto = refresh(other_device.refresh_token).await.json();
}

impl Server {
    pub(crate) async fn post_json(&self, uri: &str, token: Option<&str>, body: Value) -> Answer {
        self.call(Method::POST, uri, token, Some(body)).await
    }

    pub(crate) async fn refresh(&self, uri: &str, refresh_token: &str) -> Answer {
        self.post_json(uri, None, json!({ "refreshToken": refresh_token }))
            .await
    }

    pub(crate) async fn change_password(&self, token: &str, current: &str, new: &str) -> Answer {
        let body = json!({ "currentPassword": current, "newPassword": new });
        self.call(Method::PUT, "/api/me/password", Some(token), Some(body))
            .await
    }

    pub(crate) async fn series_status(&self, token: &str) -> StatusCode {
        self.call(Method::GET, "/api/series", Some(token), None).await.status
    }

    pub(crate) async fn attempt_kinds(&self) -> Vec<(String, bool)> {
        self.db
            .run(|c| {
                login_attempts::table
                    .order(login_attempts::id)
                    .select((login_attempts::kind, login_attempts::success))
                    .load(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn claim_makes_the_owner_once_with_a_valid_password() {
    let server = Server::start().await;
    let claim = |password: &str| {
        let body = json!({ "username": "owner", "password": password });
        let server = &server;
        async move { server.post_json("/api/auth/claim", None, body).await }
    };
    let claimable = || async {
        let response = server.call(Method::GET, "/api/auth/claim", None, None).await;
        response.json::<bool>()
    };
    assert!(claimable().await);
    claim("short")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);
    server
        .login("owner", "weak")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);

    let owner: UserLoginResultDto = claim(PASSWORD).await.json();
    assert_eq!(owner.user.role, UserRole::Owner);
    assert!(!claimable().await);
    assert_eq!(server.series_status(&owner.access_token).await, StatusCode::OK);

    claim(PASSWORD)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::ServerAlreadyClaimed);
    assert_eq!(
        server.attempt_kinds().await,
        [("Claim".to_owned(), true), ("Claim".to_owned(), false)]
    );
}

#[tokio::test]
async fn folders_of_the_server_are_listed_for_the_save_point_picker() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let root = server.dir.path().join("listed");
    for folder in ["b", "A", ".hidden"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join("file"), "").unwrap();
    let list = |path: String| {
        let server = &server;
        let token = owner.access_token.clone();
        async move {
            let body = json!({ "path": path });
            server.post_json("/api/filesystem", Some(&token), body).await
        }
    };

    let listing: Value = list(root.to_string_lossy().into_owned()).await.json();
    let names: Vec<&str> = listing["directories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|directory| directory["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["A", "b"]);
    assert_eq!(listing["parent"], server.dir.path().to_string_lossy().as_ref());

    let top: Value = list(String::new()).await.json();
    assert_eq!(top["path"], "/");
    assert_eq!(top["parent"], Value::Null);

    list("relative".to_owned())
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::SavePointPathDoesNotExist);
}

#[tokio::test]
async fn resume_refreshes_and_counts_as_a_sign_in() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let long_ago = chrono::Utc::now() - chrono::Duration::days(10);
    server
        .db
        .run(move |c| {
            diesel::update(users::table)
                .set(users::last_login.eq(long_ago))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();

    let resumed: UserLoginResultDto = server.refresh("/api/auth/resume", &owner.refresh_token).await.json();
    assert!(resumed.user.last_login.unwrap() > long_ago + chrono::Duration::days(9));
    assert_eq!(server.series_status(&resumed.access_token).await, StatusCode::OK);
    assert_eq!(
        server.attempt_kinds().await.last().unwrap(),
        &("Resume".to_owned(), true)
    );

    server
        .refresh("/api/auth/resume", "forged")
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
}

#[tokio::test]
async fn logout_everywhere_ends_every_session_of_the_user() {
    let server = Server::start().await;
    let first = server.sign_in("owner", PASSWORD).await;
    let second = server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;

    let answer = server
        .call(
            Method::POST,
            "/api/auth/logout-everywhere",
            Some(&first.access_token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    for session in [&first, &second] {
        assert_eq!(
            server.series_status(&session.access_token).await,
            StatusCode::UNAUTHORIZED
        );
        server
            .refresh("/api/auth/refresh", &session.refresh_token)
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    }
    assert_eq!(server.series_status(&reader.access_token).await, StatusCode::OK);
    assert_eq!(
        server.attempt_kinds().await.last().unwrap(),
        &("LogoutEverywhere".to_owned(), true)
    );
}

#[tokio::test]
async fn password_change_needs_the_current_one_and_renews_every_session() {
    let server = Server::start().await;
    let first = server.sign_in("owner", PASSWORD).await;
    let second = server.sign_in("owner", PASSWORD).await;
    let new_password = "Another-horse-2";

    server
        .change_password(&first.access_token, "wrong", new_password)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server
        .change_password(&first.access_token, PASSWORD, "weak")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);
    server
        .call(
            Method::PUT,
            "/api/me/password",
            None,
            Some(json!({ "currentPassword": PASSWORD, "newPassword": new_password })),
        )
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::TokenRequired);

    let renewed: UserLoginResultDto = server
        .change_password(&first.access_token, PASSWORD, new_password)
        .await
        .json();
    assert_eq!(server.series_status(&renewed.access_token).await, StatusCode::OK);
    for session in [&first, &second] {
        assert_eq!(
            server.series_status(&session.access_token).await,
            StatusCode::UNAUTHORIZED
        );
        server
            .refresh("/api/auth/refresh", &session.refresh_token)
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    }
    server
        .login("owner", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server.sign_in("owner", new_password).await;
}

#[tokio::test]
async fn wrong_current_passwords_lock_password_change_and_sign_in_out() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    for _ in 0..6 {
        server
            .change_password(&owner.access_token, "wrong", "Another-horse-2")
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    }
    // Neither a resume nor a sign-out is a password guess: they do not lift the lockout.
    let resumed: UserLoginResultDto = server.refresh("/api/auth/resume", &owner.refresh_token).await.json();
    let answer = server
        .call(Method::POST, "/api/auth/logout", Some(&resumed.access_token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);

    let other = server.refresh("/api/auth/resume", &resumed.refresh_token).await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);
    let locked = server.login("owner", PASSWORD).await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    assert!(locked.headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn a_locked_out_password_change_is_refused_with_retry_after() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    for _ in 0..6 {
        server.login("owner", "wrong").await;
    }
    let locked = server
        .change_password(&owner.access_token, PASSWORD, "Another-horse-2")
        .await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    let wait: u64 = locked.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=30).contains(&wait), "Retry-After {wait}");
}

#[tokio::test]
async fn repeated_failures_lock_sign_in_out() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    for _ in 0..6 {
        server
            .login("owner", "wrong")
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    }
    let locked = server.login("owner", PASSWORD).await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    let wait: u64 = locked.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=30).contains(&wait), "Retry-After {wait}");
}

#[tokio::test]
async fn a_username_too_long_for_any_user_is_refused_unstored() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let before = server.attempt_kinds().await.len();
    server
        .login(&"a".repeat(51), PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    assert_eq!(server.attempt_kinds().await.len(), before);
}

#[tokio::test]
async fn the_sweep_forgets_attempts_older_than_the_history() {
    let server = Server::start().await;
    let history = chrono::TimeDelta::days(7);
    server.sign_in("owner", PASSWORD).await;
    let now = chrono::Utc::now();
    let kept = server
        .db
        .run(move |c| {
            let old = diesel::update(login_attempts::table)
                .set(login_attempts::timestamp.eq(now - history - chrono::TimeDelta::seconds(1)))
                .execute(c)?;
            assert!(old > 0);
            lockout::record(c, AttemptKind::Logout, "owner", "127.0.0.1", true)?;
            assert_eq!(lockout::sweep(c, now, history)?, old);
            login_attempts::table
                .select(login_attempts::kind)
                .load::<String>(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(kept, ["Logout"]);
}

/// Guesses sent at once take their turn: each reads the failures recorded before it, so the lockout stops them as it
/// stops guesses sent one after the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guesses_sent_at_once_are_locked_out_as_well() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let answers = futures_util::future::join_all((0..20).map(|_| server.login("owner", "wrong"))).await;
    let statuses: Vec<StatusCode> = answers.iter().map(|answer| answer.status).collect();
    let refused = statuses
        .iter()
        .filter(|status| **status == StatusCode::UNAUTHORIZED)
        .count();
    let locked = statuses
        .iter()
        .filter(|status| **status == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!((refused, locked), (6, 14), "{statuses:?}");
}

#[tokio::test]
async fn an_access_token_lasts_half_an_hour() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let left = server.state.tokens.validate(&token).unwrap().expiry - chrono::Utc::now();
    assert!(left <= chrono::TimeDelta::minutes(30) && left > chrono::TimeDelta::minutes(29));
}

async fn set_expiry(server: &Server, expiry: chrono::DateTime<chrono::Utc>) {
    let change = move |c: &mut manax_server::db::Connection| {
        diesel::update(sessions::table)
            .set(sessions::expiry.eq(expiry))
            .execute(c)
            .map_err(DbError::from)
    };
    server.db.run(change).await.unwrap();
}

async fn expiries(server: &Server) -> Vec<chrono::DateTime<chrono::Utc>> {
    let load =
        |c: &mut manax_server::db::Connection| sessions::table.select(sessions::expiry).load(c).map_err(DbError::from);
    server.db.run(load).await.unwrap()
}

#[tokio::test]
async fn a_session_unused_past_its_idle_time_ends_and_a_refresh_extends_it() {
    let server = Server::start().await;
    let idle = server.state.limits.current().refresh_idle_days;
    let first = server.sign_in("owner", PASSWORD).await;

    set_expiry(&server, chrono::Utc::now() + chrono::TimeDelta::minutes(1)).await;
    let second: UserLoginResultDto = server.refresh("/api/auth/refresh", &first.refresh_token).await.json();
    let extended = expiries(&server).await[0] - chrono::Utc::now();
    assert!(extended > chrono::TimeDelta::days(i64::from(idle) - 1), "{extended}");

    set_expiry(&server, chrono::Utc::now() - chrono::TimeDelta::seconds(1)).await;
    server
        .refresh("/api/auth/refresh", &second.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    assert!(expiries(&server).await.is_empty());
}
