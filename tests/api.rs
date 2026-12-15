use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use diesel::prelude::*;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use manax_library::ErrorCode;
use manax_library::dto::age_rating::AgeRatingDto;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::issue::IssueChapterAutomaticType;
use manax_library::dto::library::LibraryDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::{PersonDto, PersonSerieDto};
use manax_library::dto::person_role::PersonRoleDto;
use manax_library::dto::rank::{RankDto, UserRankDto};
use manax_library::dto::read::ReadDto;
use manax_library::dto::save_point::{SavePointDeletionDto, SavePointDeletionPreviewDto, SavePointDto};
use manax_library::dto::serie::{SerieDto, SeriePersonDto};
use manax_library::dto::serie_link::{SerieLinkCandidateDto, SerieLinkDto};
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use manax_library::dto::source::{SerieSourceLinkDto, SourcePluginDto};
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::{UserDto, UserLoginResultDto, UserRole};
use manax_library::dto::user_category::UserCategoryDto;
use manax_library::dto::volume::VolumeDto;
use manax_library::notification::{self, Notification, NotificationType};
use manax_server::address::Network;
use manax_server::auth::lockout::{self, AttemptKind};
use manax_server::auth::password;
use manax_server::config::Config;
use manax_server::db::{Database, DbError};
use manax_server::features::Features;
use manax_server::hub::{Audience, Hub, MAX_CONNECTIONS_PER_USER, Rated};
use manax_server::images;
use manax_server::rate_limit::RateLimiter;
use manax_server::schema::{
    age_ratings, alternative_titles, chapters, libraries, login_attempts, person_roles, persons, reads, save_points,
    serie_persons, serie_sources, serie_tags, series, tags, user_permissions, users,
};
use manax_server::server::{self, Limits};
use manax_server::settings::Settings;
use manax_server::storage::SerieFolders;
use manax_server::{AppState, pipeline, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// Meets the rule for a new password, as a claim needs.
const PASSWORD: &str = "Correct-horse-1";

struct Server {
    app: Router,
    hub: Hub,
    folders: SerieFolders,
    db: Database,
    save_point: PathBuf,
    save_point_id: i64,
    dir: TempDir,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        assert!(
            self.status.is_success(),
            "{}: {}",
            self.status,
            String::from_utf8_lossy(&self.body)
        );
        serde_json::from_slice(&self.body).unwrap()
    }

    fn assert_refused(&self, status: StatusCode, code: ErrorCode) {
        assert_eq!(self.status, status, "{}", String::from_utf8_lossy(&self.body));
        assert_eq!(
            ErrorCode::parse_body(std::str::from_utf8(&self.body).unwrap()),
            Some(code)
        );
    }
}

/// How a test server differs from the default one.
struct Setup {
    peer: SocketAddr,
    trusted_proxies: Vec<Network>,
    pages: Option<RateLimiter>,
    development: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            peer: SocketAddr::from(([127, 0, 0, 1], 40000)),
            trusted_proxies: Vec::new(),
            pages: None,
            development: false,
        }
    }
}

impl Server {
    async fn start() -> Self {
        Self::start_with(Setup::default()).await
    }

    async fn start_with(setup: Setup) -> Self {
        let dir = TempDir::new().unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            listen: "127.0.0.1:0".parse().unwrap(),
            trusted_proxies: setup.trusted_proxies,
            development: setup.development,
        };
        let db = Database::open(&config.database_path()).unwrap();
        let save_point = dir.path().join("save");
        std::fs::create_dir_all(&save_point).unwrap();
        let path = save_point.to_string_lossy().into_owned();
        let save_point_id = db
            .run(move |c| {
                diesel::insert_into(save_points::table)
                    .values((save_points::path.eq(path), save_points::creation.eq(chrono::Utc::now())))
                    .returning(save_points::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
        let mut state = AppState::new(db.clone(), config.clone(), settings_of(&config), features_of(&config));
        if let Some(pages) = setup.pages {
            state.pages = Arc::new(pages);
        }
        let hub = state.hub.clone();
        let folders = state.serie_folders.clone();
        let app = router(state).layer(MockConnectInfo(setup.peer));
        Self {
            app,
            hub,
            folders,
            db,
            save_point,
            save_point_id,
            dir,
        }
    }

    async fn call(&self, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Answer {
        self.call_with(method, uri, token, body, HeaderMap::new()).await
    }

    async fn call_with(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        headers: HeaderMap,
    ) -> Answer {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        self.send(request).await
    }

    async fn send(&self, request: Request<Body>) -> Answer {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer { status, headers, body }
    }

    async fn login(&self, username: &str, password: &str) -> Answer {
        self.call(
            Method::POST,
            "/api/auth/login",
            None,
            Some(json!({ "username": username, "password": password })),
        )
        .await
    }

    async fn sign_in(&self, username: &str, password: &str) -> UserLoginResultDto {
        self.login(username, password).await.json()
    }

    async fn rating(&self, name: &str) -> i64 {
        let name = name.to_owned();
        self.db
            .run(move |c| {
                age_ratings::table
                    .filter(age_ratings::name.eq(name))
                    .select(age_ratings::id)
                    .first(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    async fn add_user(&self, username: &str, password: &str, rating: &str, permissions: &[Permission]) -> i64 {
        let rating = self.rating(rating).await;
        let hash = password::hash(password);
        let username = username.to_owned();
        let permissions = permissions.to_vec();
        self.db
            .run(move |c| {
                let id = diesel::insert_into(users::table)
                    .values((
                        users::username.eq(username),
                        users::password_hash.eq(hash),
                        users::role.eq(1),
                        users::creation.eq(chrono::Utc::now()),
                        users::age_rating_id.eq(rating),
                    ))
                    .returning(users::id)
                    .get_result(c)?;
                for permission in permissions {
                    diesel::insert_into(user_permissions::table)
                        .values((
                            user_permissions::user_id.eq(id),
                            user_permissions::permission.eq(permission as i32),
                        ))
                        .execute(c)?;
                }
                Ok::<_, DbError>(id)
            })
            .await
            .unwrap()
    }

    async fn add_serie(&self, title: &str, rating: Option<&str>) -> i64 {
        let rating = match rating {
            Some(name) => Some(self.rating(name).await),
            None => None,
        };
        let title = title.to_owned();
        let save_point = self.save_point_id;
        self.db
            .run(move |c| {
                let now = chrono::Utc::now();
                diesel::insert_into(series::table)
                    .values((
                        series::save_point_id.eq(save_point),
                        series::age_rating_id.eq(rating),
                        series::title.eq(title),
                        series::description.eq(""),
                        series::status.eq(0),
                        series::is_age_rating_manual.eq(false),
                        series::creation.eq(now),
                        series::last_modification.eq(now),
                    ))
                    .returning(series::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    /// Writes the chapter's cbz with these pages, in this order in the archive.
    async fn add_chapter(&self, serie_id: i64, number: i64, pages: &[(&str, Vec<u8>)]) -> i64 {
        let folder = self.save_point.join(serie_id.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(folder.join(format!("{number}.cbz"))).unwrap());
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in pages {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();

        let pages = pages.len() as i64;
        self.db
            .run(move |c| {
                let now = chrono::Utc::now();
                diesel::insert_into(chapters::table)
                    .values((
                        chapters::serie_id.eq(serie_id),
                        chapters::number.eq(number),
                        chapters::number_of_pages.eq(pages),
                        chapters::creation.eq(now),
                        chapters::last_modification.eq(now),
                    ))
                    .returning(chapters::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

fn settings_of(config: &Config) -> Settings {
    Settings::load(&config.data_dir).unwrap()
}

/// Age rating, persons, volumes, user categories, banners and source plugins on, the rest off.
fn features_of(config: &Config) -> Features {
    let features = Features::load(&config.data_dir).unwrap();
    let on = [
        FeatureType::AgeRating,
        FeatureType::Persons,
        FeatureType::Volumes,
        FeatureType::UserCategories,
        FeatureType::Banners,
        FeatureType::SourcePlugins,
    ];
    features.set(&on.map(|key| Feature { key, value: true })).unwrap();
    features
}

/// The start of a PNG: enough for its size to be read.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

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
    async fn post_json(&self, uri: &str, token: Option<&str>, body: Value) -> Answer {
        self.call(Method::POST, uri, token, Some(body)).await
    }

    async fn refresh(&self, uri: &str, refresh_token: &str) -> Answer {
        self.post_json(uri, None, json!({ "refreshToken": refresh_token }))
            .await
    }

    async fn change_password(&self, token: &str, current: &str, new: &str) -> Answer {
        let body = json!({ "currentPassword": current, "newPassword": new });
        self.call(Method::PUT, "/api/me/password", Some(token), Some(body))
            .await
    }

    async fn series_status(&self, token: &str) -> StatusCode {
        self.call(Method::GET, "/api/series", Some(token), None).await.status
    }

    async fn attempt_kinds(&self) -> Vec<(String, bool)> {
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
    server.sign_in("owner", PASSWORD).await;
    let now = chrono::Utc::now();
    let kept = server
        .db
        .run(move |c| {
            let old = diesel::update(login_attempts::table)
                .set(login_attempts::timestamp.eq(now - lockout::HISTORY - chrono::TimeDelta::seconds(1)))
                .execute(c)?;
            assert!(old > 0);
            lockout::record(c, AttemptKind::Logout, "owner", "127.0.0.1", true)?;
            assert_eq!(lockout::sweep(c, now)?, old);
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

#[tokio::test]
async fn chapters_serve_their_pages_in_natural_order() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let serie = server.add_serie("Serie", None).await;
    let second = server.add_chapter(serie, 2, &[("0.png", png(1, 1))]).await;
    let first = server
        .add_chapter(
            serie,
            1,
            &[("10.png", png(30, 40)), ("2.png", png(10, 20)), ("1.png", png(5, 6))],
        )
        .await;

    let ids: Vec<i64> = server
        .call(Method::GET, &format!("/api/series/{serie}/chapters"), token, None)
        .await
        .json();
    assert_eq!(ids, [first, second]);
    let all: Vec<i64> = server.call(Method::GET, "/api/chapters", token, None).await.json();
    assert_eq!(all, [second, first]);
    let chapters: Vec<ChapterDto> = server
        .call(
            Method::POST,
            "/api/chapters/lookup",
            token,
            Some(json!([second, first])),
        )
        .await
        .json();
    assert_eq!(chapters.len(), 2);

    let sizes: Vec<PageSizeDto> = server
        .call(Method::GET, &format!("/api/chapters/{first}/page-sizes"), token, None)
        .await
        .json();
    let sizes: Vec<(u32, u32)> = sizes.iter().map(|size| (size.width, size.height)).collect();
    assert_eq!(sizes, [(5, 6), (10, 20), (30, 40)]);

    let page = server
        .call(Method::GET, &format!("/api/chapters/{first}/pages/2"), token, None)
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(page.body.as_ref(), png(30, 40).as_slice());
    server
        .call(Method::GET, &format!("/api/chapters/{first}/pages/3"), token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PageDoesNotExist);

    // Revalidated against the chapter file: unchanged, 304.
    let etag = page.headers[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(page.headers[header::CACHE_CONTROL], "private, no-cache");
    let current = server
        .call_with(
            Method::GET,
            &format!("/api/chapters/{first}/pages/2"),
            token,
            None,
            headers(&[(header::IF_NONE_MATCH, &etag)]),
        )
        .await;
    assert_eq!(current.status, StatusCode::NOT_MODIFIED);
    assert!(current.body.is_empty());

    std::fs::remove_file(server.save_point.join(serie.to_string()).join("2.cbz")).unwrap();
    server
        .call(Method::GET, &format!("/api/chapters/{second}/page-sizes"), token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterFileDoesNotExist);
}

fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
    pairs
        .iter()
        .map(|(name, value)| (name.clone(), value.parse().unwrap()))
        .collect()
}

#[tokio::test]
async fn chapter_archives_are_served_with_ranges_and_revalidation() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    let file = server.save_point.join(serie.to_string()).join("1.cbz");
    let bytes = std::fs::read(&file).unwrap();
    let length = bytes.len();
    let uri = format!("/api/chapters/{chapter}/archive");
    let get = async |pairs: &[(header::HeaderName, &str)]| {
        server.call_with(Method::GET, &uri, token, None, headers(pairs)).await
    };

    let whole = get(&[]).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body.as_ref(), bytes.as_slice());
    assert_eq!(whole.headers[header::CONTENT_TYPE], "application/x-cbz");
    assert_eq!(whole.headers[header::CONTENT_LENGTH], length.to_string().as_str());
    assert_eq!(whole.headers[header::ACCEPT_RANGES], "bytes");
    let etag = whole.headers[header::ETAG].to_str().unwrap().to_owned();
    let modified = whole.headers[header::LAST_MODIFIED].to_str().unwrap().to_owned();

    let part = get(&[(header::RANGE, "bytes=4-9")]).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body.as_ref(), &bytes[4..10]);
    assert_eq!(part.headers[header::CONTENT_LENGTH], "6");
    assert_eq!(
        part.headers[header::CONTENT_RANGE],
        format!("bytes 4-9/{length}").as_str()
    );
    let resumed = get(&[(header::RANGE, "bytes=10-"), (header::IF_RANGE, &etag)]).await;
    assert_eq!(resumed.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(resumed.body.as_ref(), &bytes[10..]);
    // The part the client has is of another file: all of this one.
    let replaced = get(&[(header::RANGE, "bytes=10-"), (header::IF_RANGE, "\"other\"")]).await;
    assert_eq!(replaced.status, StatusCode::OK);
    assert_eq!(replaced.body.len(), length);

    let past = get(&[(header::RANGE, &format!("bytes={length}-"))]).await;
    past.assert_refused(StatusCode::RANGE_NOT_SATISFIABLE, ErrorCode::InvalidRequest);
    assert_eq!(
        past.headers[header::CONTENT_RANGE],
        format!("bytes */{length}").as_str()
    );

    for pairs in [
        [(header::IF_NONE_MATCH, etag.as_str())],
        [(header::IF_MODIFIED_SINCE, modified.as_str())],
    ] {
        let current = get(&pairs).await;
        assert_eq!(current.status, StatusCode::NOT_MODIFIED);
        assert!(current.body.is_empty());
    }
    assert_eq!(
        get(&[(header::IF_NONE_MATCH, "\"other\"")]).await.status,
        StatusCode::OK
    );

    std::fs::remove_file(&file).unwrap();
    get(&[])
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterFileDoesNotExist);
}

#[tokio::test]
async fn chapters_are_deleted_with_their_file() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let reader_id = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    let file = server.save_point.join(serie.to_string()).join("1.cbz");
    let uri = format!("/api/chapters/{chapter}");
    let address = server.listen().await;
    let mut socket = connect(address, &reader.access_token).await;

    server
        .call(Method::DELETE, &uri, Some(&reader.access_token), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    let held = server.folders.hold(serie).await.unwrap();
    server
        .call(Method::DELETE, &uri, token, None)
        .await
        .assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
    drop(held);
    assert!(file.exists());

    let deleted = server.call(Method::DELETE, &uri, token, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(!file.exists());
    server
        .call(Method::GET, &uri, token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    server
        .call(Method::DELETE, &uri, token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);

    server
        .hub
        .notify(Audience::User(reader_id), Notification::PersonDeleted(0));
    // The reader cannot read series: no `SerieUpdated` for it.
    assert_eq!(
        events(&mut socket).await,
        [serde_json::to_value(Notification::ChapterRemoved(chapter)).unwrap()]
    );
}

#[tokio::test]
async fn posters_are_revalidated_with_their_etag() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let with_poster = server.add_serie("With", None).await;
    let without = server.add_serie("Without", None).await;
    let folder = server.save_point.join(with_poster.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("poster"), png(20, 30)).unwrap();

    let poster = server
        .call(Method::GET, &format!("/api/series/{with_poster}/poster"), token, None)
        .await;
    assert_eq!(poster.status, StatusCode::OK);
    assert_eq!(poster.headers[header::CONTENT_TYPE], "image/png");
    let etag = poster.headers[header::ETAG].clone();

    let mut headers = HeaderMap::new();
    headers.insert(header::IF_NONE_MATCH, etag);
    let again = server
        .call_with(
            Method::GET,
            &format!("/api/series/{with_poster}/poster"),
            token,
            None,
            headers,
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert!(again.body.is_empty());

    server
        .call(Method::GET, &format!("/api/series/{without}/poster"), token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieHasNoPoster);
}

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

fn raw(method: Method, uri: &str, content_type: Option<&str>, body: impl Into<Body>) -> Request<Body> {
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

fn forwarded_for(address: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", address.parse().unwrap());
    headers
}

/// The login lockout counts per address: the address it saw is the one the failures are stored under.
async fn failed_login_origins(server: &Server) -> Vec<String> {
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

/// A client of the push channel.
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Server {
    /// Serves the router on a loopback port, for the clients that need a real connection.
    async fn listen(&self) -> SocketAddr {
        self.listen_with(Limits::default()).await
    }

    async fn listen_with(&self, limits: Limits) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = server::serve(listener, self.app.clone(), limits, Vec::new(), std::future::pending());
        tokio::spawn(serving);
        address
    }

    async fn add_library(&self, rating: &str) -> i64 {
        let rating = self.rating(rating).await;
        self.db
            .run(move |c| {
                diesel::insert_into(libraries::table)
                    .values((
                        libraries::name.eq("Library"),
                        libraries::creation.eq(chrono::Utc::now()),
                        libraries::age_rating_id.eq(rating),
                    ))
                    .returning(libraries::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

async fn connect(address: SocketAddr, token: &str) -> Socket {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}{}", notification::PATH)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(
        next(&mut socket).await.map(|n| n.kind()),
        Some(NotificationType::Connected)
    );
    socket
}

/// The next event, `None` once the server closed the connection.
async fn next(socket: &mut Socket) -> Option<Notification> {
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("no message within 5 s");
        match message {
            Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

/// The events up to `PersonDeleted(0)`, the marker each test ends with, as JSON for comparing.
async fn events(socket: &mut Socket) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = next(socket).await.expect("closed before the marker");
        if matches!(event, Notification::PersonDeleted(0)) {
            return events;
        }
        events.push(serde_json::to_value(event).unwrap());
    }
}

#[tokio::test]
async fn events_reach_exactly_the_readers_allowed_to_see_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let adult_library = server.add_library("Adult").await;
    let unrated = server.add_serie("Unrated", None).await;
    let teen = server.add_serie("Teen", Some("Teen")).await;
    let teen_chapter = server.add_chapter(teen, 1, &[("0.png", png(1, 1))]).await;
    server
        .db
        .run(move |c| {
            diesel::update(series::table.find(unrated))
                .set(series::library_id.eq(adult_library))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let everyone = [
        Permission::ReadSeries,
        Permission::ReadChapters,
        Permission::ReadPersons,
    ];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &everyone).await;
    let adult_id = server
        .add_user(
            "adult",
            PASSWORD,
            "Adult",
            &[everyone.as_slice(), &[Permission::ReadUsers]].concat(),
        )
        .await;
    let other_id = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;
    let mut other = connect(address, &server.sign_in("other", PASSWORD).await.access_token).await;

    server.hub.notify(
        Audience::Permission(Permission::ReadUsers),
        Notification::UserDeleted(99),
    );
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadSeries,
            content: Rated::Serie(teen),
            hidden: None,
        },
        Notification::PosterUpdated(teen),
    );
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadChapters,
            content: Rated::Chapter(teen_chapter),
            hidden: None,
        },
        Notification::ChapterRemoved(teen_chapter),
    );
    // Gone: nothing goes out.
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadSeries,
            content: Rated::Serie(9999),
            hidden: None,
        },
        Notification::BannerUpdated(9999),
    );
    server.hub.series_updated(vec![teen, unrated]);
    server.hub.notify(Audience::User(kid_id), Notification::ReadDeleted(1));
    for user in [kid_id, adult_id, other_id] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    // The series of one update go out in id order.
    let kid_events = events(&mut kid).await;
    let adult_events = events(&mut adult).await;
    let types = |events: &[Value]| events.iter().map(|e| e["type"].clone()).collect::<Vec<_>>();
    assert_eq!(types(&kid_events), ["SerieUpdated", "SerieDeleted", "ReadDeleted"]);
    assert_eq!(kid_events[0]["payload"]["id"], json!(unrated));
    assert_eq!(kid_events[0]["payload"]["libraryId"], json!(null));
    assert_eq!(kid_events[1]["payload"], json!(teen));
    assert_eq!(
        types(&adult_events),
        [
            "UserDeleted",
            "PosterUpdated",
            "ChapterRemoved",
            "SerieUpdated",
            "SerieUpdated"
        ]
    );
    assert_eq!(adult_events[3]["payload"]["id"], json!(unrated));
    assert_eq!(adult_events[3]["payload"]["libraryId"], json!(adult_library));
    assert_eq!(adult_events[4]["payload"]["id"], json!(teen));
    assert!(events(&mut other).await.is_empty());
}

#[tokio::test]
async fn signing_out_closes_the_push_connections_of_the_session() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let first = server.sign_in("reader", PASSWORD).await;
    let second = server.sign_in("reader", PASSWORD).await;
    let mut first_socket = connect(address, &first.access_token).await;
    let mut second_socket = connect(address, &second.access_token).await;

    let answer = server
        .call(Method::POST, "/api/auth/logout", Some(&first.access_token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(next(&mut first_socket).await.is_none());

    server
        .hub
        .notify(Audience::User(first.user.id), Notification::PersonDeleted(0));
    assert!(events(&mut second_socket).await.is_empty());
}

#[tokio::test]
async fn the_push_channel_needs_a_valid_token() {
    let server = Server::start().await;
    let address = server.listen().await;
    let request = format!("ws://{address}{}", notification::PATH);
    let error = tokio_tungstenite::connect_async(request).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("{error}")
    };
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_user_has_a_bounded_number_of_push_connections() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let address = server.listen().await;
    let mut sockets = Vec::new();
    for _ in 0..MAX_CONNECTIONS_PER_USER {
        sockets.push(connect(address, &owner.access_token).await);
    }
    let mut request = format!("ws://{address}{}", notification::PATH)
        .into_client_request()
        .unwrap();
    let bearer = format!("Bearer {}", owner.access_token).parse().unwrap();
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    let error = tokio_tungstenite::connect_async(request.clone()).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("{error}")
    };
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // A closed one frees its place.
    sockets.pop().unwrap().close(None).await.unwrap();
    let reconnected = async {
        loop {
            if tokio_tungstenite::connect_async(request.clone()).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), reconnected).await.unwrap();
}

#[tokio::test]
async fn a_push_connection_sending_a_large_message_is_closed() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let address = server.listen().await;
    let mut socket = connect(address, &owner.access_token).await;
    socket.send(Message::text("a".repeat(8 * 1024))).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), next(&mut socket))
        .await
        .unwrap();
    assert!(closed.is_none());
}

/// A client sending its headers slowly, or leaving its connection idle, does not keep it open.
#[tokio::test]
async fn connections_close_when_headers_are_late() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = Server::start().await;
    let limits = Limits {
        header_read_timeout: Duration::from_millis(300),
        ..Limits::default()
    };
    let address = server.listen_with(limits).await;
    let closed = |mut stream: tokio::net::TcpStream| async move {
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest))
            .await
            .expect("closed by the server")
            .ok();
        rest
    };

    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /api/auth/claim HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    closed(stream).await;

    // Kept alive after an answer, then idle.
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /api/auth/claim HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let answer = closed(stream).await;
    assert!(
        answer.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
}

#[tokio::test]
async fn features_are_listed_and_set() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadFeatures])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let address = server.listen().await;
    let mut socket = connect(address, &reader.access_token).await;

    let features: Vec<Feature> = server
        .call(Method::GET, "/api/features", Some(&reader.access_token), None)
        .await
        .json();
    assert_eq!(
        features.iter().map(|f| (f.key as i32, f.value)).collect::<Vec<_>>(),
        [
            (0, false),
            (1, false),
            (2, false),
            (3, true),
            (4, false),
            (5, true),
            (6, true),
            (7, true),
            (8, true),
            (9, true)
        ]
    );
    server
        .call(
            Method::PUT,
            "/api/features/0",
            Some(&reader.access_token),
            Some(json!(true)),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);

    let answer = server
        .call(
            Method::PUT,
            "/api/features/0",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .call(
            Method::PUT,
            "/api/features/RelatedSeries",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .call(
            Method::PUT,
            "/api/features",
            Some(&owner.access_token),
            Some(json!([{"key": 0, "value": true}, {"key": 2, "value": true}])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(
            Method::PUT,
            "/api/features/10",
            Some(&owner.access_token),
            Some(json!(true)),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidFeatureData);
    server
        .call(
            Method::PUT,
            "/api/features",
            Some(&owner.access_token),
            Some(json!([{"key": 1, "value": true}, {"key": 10, "value": true}])),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidFeatureData);

    let features: Vec<Feature> = server
        .call(Method::GET, "/api/features", Some(&owner.access_token), None)
        .await
        .json();
    assert_eq!(
        features.iter().map(|f| (f.key as i32, f.value)).collect::<Vec<_>>(),
        [
            (0, true),
            (1, false),
            (2, true),
            (3, true),
            (4, true),
            (5, true),
            (6, true),
            (7, true),
            (8, true),
            (9, true)
        ]
    );
    let stored = Features::load(server.dir.path()).unwrap();
    assert!(stored.is_enabled(FeatureType::Ranks) && !stored.is_enabled(FeatureType::AutomaticIssues));

    // Only the changes go out: Ranks was on already in the list.
    server
        .hub
        .notify(Audience::User(reader.user.id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            json!({"type": "FeatureModified", "payload": {"key": 0, "value": true}}),
            json!({"type": "FeatureModified", "payload": {"key": 4, "value": true}}),
            json!({"type": "FeatureModified", "payload": {"key": 2, "value": true}}),
        ]
    );
}

#[tokio::test]
async fn turning_off_age_rating_shows_every_serie() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let unrated = server.add_serie("Unrated", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadSeries])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let seen: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&kid.access_token), None)
        .await
        .json();
    assert_eq!(seen, [unrated]);

    let answer = server
        .call(
            Method::PUT,
            "/api/features/3",
            Some(&owner.access_token),
            Some(json!(false)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let seen: Vec<i64> = server
        .call(Method::GET, "/api/series", Some(&kid.access_token), None)
        .await
        .json();
    assert_eq!(seen, [unrated, adult]);
    let serie: SerieDto = server
        .call(
            Method::GET,
            &format!("/api/series/{adult}"),
            Some(&kid.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(serie.id, adult);
}

impl Server {
    async fn set_role(&self, user: i64, role: UserRole) {
        self.db
            .run(move |c| {
                diesel::update(users::table.find(user))
                    .set(users::role.eq(role as i32))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    async fn create_user(&self, token: &str, username: &str, role: UserRole, rating: i64) -> Answer {
        let body = json!({ "username": username, "password": PASSWORD, "role": role, "ageRatingId": rating });
        self.post_json("/api/users", Some(token), body).await
    }

    async fn update_user(&self, token: &str, id: i64, body: Value) -> Answer {
        self.call(Method::PUT, &format!("/api/users/{id}"), Some(token), Some(body))
            .await
    }
}

#[tokio::test]
async fn users_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    let created = server.create_user(token, "ann", UserRole::Admin, teen).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let ann: i64 = created.json();
    assert_eq!(created.headers[header::LOCATION], format!("/api/users/{ann}").as_str());

    let ids: Vec<i64> = server.call(Method::GET, "/api/users", Some(token), None).await.json();
    assert_eq!(ids, [owner.user.id, ann]);
    let user: UserDto = server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        (user.username.as_str(), user.role, user.age_rating_id),
        ("ann", UserRole::Admin, teen)
    );
    let permissions: Vec<Permission> = server
        .call(Method::GET, &format!("/api/users/{ann}/permissions"), Some(token), None)
        .await
        .json();
    assert!(permissions.contains(&Permission::ReadUsers) && !permissions.contains(&Permission::WriteUsers));
    assert_eq!(permissions.len(), 28);
    server.sign_in("ann", PASSWORD).await;

    server
        .create_user(token, "ann", UserRole::User, teen)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserAlreadyExists);
    server
        .create_user(token, "boss", UserRole::Owner, teen)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    server
        .create_user(token, "lost", UserRole::User, 9999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::AgeRatingDoesNotExist);
    server
        .post_json(
            "/api/users",
            Some(token),
            json!({ "username": "weak", "password": "weak", "role": 1, "ageRatingId": teen }),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);

    let answer = server
        .update_user(token, ann, json!({ "username": "anne", "role": 1 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let user: UserDto = server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        (user.username.as_str(), user.role, user.age_rating_id),
        ("anne", UserRole::User, teen)
    );
    server
        .update_user(token, ann, json!({ "username": "owner", "role": 1 }))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserAlreadyExists);
    server
        .update_user(token, owner.user.id, json!({ "username": "owner", "role": 3 }))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    server
        .update_user(token, 9999, json!({ "username": "nobody", "role": 1 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);

    server
        .call(
            Method::DELETE,
            &format!("/api/users/{}", owner.user.id),
            Some(token),
            None,
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotDeleteSelf);
    let answer = server
        .call(Method::DELETE, &format!("/api/users/{ann}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);
    server
        .login("anne", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
}

#[tokio::test]
async fn users_are_managed_only_below_the_callers_role() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let admin = server
        .add_user(
            "admin",
            PASSWORD,
            "Adult",
            &[
                Permission::ReadUsers,
                Permission::WriteUsers,
                Permission::DeleteUsers,
                Permission::ResetPasswords,
                Permission::WritePermissions,
            ],
        )
        .await;
    server.set_role(admin, UserRole::Admin).await;
    let peer = server.add_user("peer", PASSWORD, "Adult", &[]).await;
    server.set_role(peer, UserRole::Admin).await;
    let user = server.add_user("user", PASSWORD, "Adult", &[]).await;
    let token = server.sign_in("admin", PASSWORD).await.access_token;
    let adult = server.rating("Adult").await;

    let refused = |answer: Answer| answer.assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    refused(server.create_user(&token, "new", UserRole::Admin, adult).await);
    refused(
        server
            .update_user(&token, admin, json!({ "username": "admin", "role": 1 }))
            .await,
    );
    refused(
        server
            .update_user(&token, peer, json!({ "username": "peer", "role": 1 }))
            .await,
    );
    refused(
        server
            .update_user(&token, user, json!({ "username": "user", "role": 2 }))
            .await,
    );
    refused(
        server
            .call(
                Method::DELETE,
                &format!("/api/users/{}", owner.user.id),
                Some(&token),
                None,
            )
            .await,
    );
    refused(
        server
            .call(
                Method::POST,
                &format!("/api/users/{peer}/password-reset"),
                Some(&token),
                None,
            )
            .await,
    );
    let set_permissions = |token: &str, id: i64| {
        let (token, uri) = (token.to_owned(), format!("/api/users/{id}/permissions"));
        let server = &server;
        async move { server.call(Method::PUT, &uri, Some(&token), Some(json!([21]))).await }
    };
    for target in [owner.user.id, admin, peer] {
        refused(set_permissions(&token, target).await);
    }
    // Not even the owner edits their own: they would lose `WritePermissions` for good.
    refused(set_permissions(&owner.access_token, owner.user.id).await);
    assert_eq!(set_permissions(&token, user).await.status, StatusCode::OK);

    assert_eq!(
        server.create_user(&token, "new", UserRole::User, adult).await.status,
        StatusCode::CREATED
    );
    let answer = server
        .update_user(&token, user, json!({ "username": "renamed", "role": 1 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn a_password_reset_answers_a_new_password_and_ends_the_sessions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;

    let answer = server
        .call(
            Method::POST,
            &format!("/api/users/{reader}/password-reset"),
            Some(&owner.access_token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
        answer.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let generated = String::from_utf8(answer.body.to_vec()).unwrap();
    assert!(password::is_valid(&generated), "{generated}");

    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .refresh("/api/auth/refresh", &session.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .login("reader", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server.sign_in("reader", &generated).await;
}

#[tokio::test]
async fn a_permission_change_revokes_the_access_tokens_of_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);
    let mine: Vec<Permission> = server
        .call(Method::GET, "/api/me/permissions", Some(&session.access_token), None)
        .await
        .json();
    assert_eq!(mine, [Permission::ReadSeries]);

    let uri = format!("/api/users/{reader}/permissions");
    server
        .call(Method::PUT, &uri, Some(&owner.access_token), Some(json!([21, 9999])))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPermissionData);
    server
        .call(
            Method::PUT,
            "/api/users/9999/permissions",
            Some(&owner.access_token),
            Some(json!([21])),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);
    server
        .call(Method::PUT, &uri, Some(&session.access_token), Some(json!([21])))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);

    let answer = server
        .call(
            Method::PUT,
            &uri,
            Some(&owner.access_token),
            Some(json!([21, 2, 21, 81, 82])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    let stored: Vec<Permission> = server
        .call(Method::GET, &uri, Some(&owner.access_token), None)
        .await
        .json();
    assert_eq!(stored, [Permission::ReadChapters]);

    let renewed: UserLoginResultDto = server.refresh("/api/auth/refresh", &session.refresh_token).await.json();
    server
        .call(Method::GET, "/api/series", Some(&renewed.access_token), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}

#[tokio::test]
async fn an_age_rating_change_revokes_the_access_tokens_of_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;
    let adult = server.rating("Adult").await;
    let teen = server.rating("Teen").await;

    let same = json!({ "username": "reader", "role": 1, "ageRatingId": adult });
    assert_eq!(
        server.update_user(&owner.access_token, reader, same).await.status,
        StatusCode::OK
    );
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);

    let lower = json!({ "username": "reader", "role": 1, "ageRatingId": teen });
    assert_eq!(
        server.update_user(&owner.access_token, reader, lower).await.status,
        StatusCode::OK
    );
    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    let user: UserDto = server
        .call(
            Method::GET,
            &format!("/api/users/{reader}"),
            Some(&owner.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(user.age_rating_id, teen);
}

#[tokio::test]
async fn user_events_reach_the_user_readers_and_permission_changes_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut owner_socket = connect(address, &owner.access_token).await;
    let reader_session = server.sign_in("reader", PASSWORD).await;
    let mut reader_socket = connect(address, &reader_session.access_token).await;
    let teen = server.rating("Teen").await;

    let ann: i64 = server
        .create_user(&owner.access_token, "ann", UserRole::User, teen)
        .await
        .json();
    server
        .update_user(&owner.access_token, ann, json!({ "username": "anne", "role": 1 }))
        .await;
    server
        .call(
            Method::PUT,
            &format!("/api/users/{reader}/permissions"),
            Some(&owner.access_token),
            Some(json!([11, 2])),
        )
        .await;
    server
        .call(
            Method::DELETE,
            &format!("/api/users/{ann}"),
            Some(&owner.access_token),
            None,
        )
        .await;
    for user in [owner.user.id, reader] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    let owner_events = events(&mut owner_socket).await;
    let types: Vec<_> = owner_events.iter().map(|event| event["type"].clone()).collect();
    assert_eq!(
        types,
        [json!("UserCreated"), json!("UserUpdated"), json!("UserDeleted")]
    );
    assert_eq!(owner_events[1]["payload"]["username"], json!("anne"));
    assert_eq!(owner_events[2]["payload"], json!(ann));
    assert_eq!(
        events(&mut reader_socket).await,
        [json!({ "type": "PermissionModified", "payload": [11] })]
    );
}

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

impl Server {
    async fn set_feature(&self, token: &str, feature: FeatureType, on: bool) {
        let answer = self
            .call(
                Method::PUT,
                &format!("/api/features/{}", feature as i32),
                Some(token),
                Some(json!(on)),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    async fn serie(&self, token: &str, id: i64) -> SerieDto {
        self.call(Method::GET, &format!("/api/series/{id}"), Some(token), None)
            .await
            .json()
    }

    async fn search(&self, token: &str, search: Value) -> Vec<i64> {
        self.call(Method::POST, "/api/series/search", Some(token), Some(search))
            .await
            .json()
    }

    async fn add_read(&self, chapter_id: i64, user_id: i64, page: i64) {
        self.db
            .run(move |c| {
                diesel::insert_into(reads::table)
                    .values((
                        reads::chapter_id.eq(chapter_id),
                        reads::user_id.eq(user_id),
                        reads::page.eq(page),
                        reads::date.eq(chrono::Utc::now()),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

/// A `SerieUpdateDto` with only a title and status, the rest left to the caller.
fn serie_update(title: &str) -> Value {
    json!({ "title": title, "status": 0, "tagIds": [], "persons": [] })
}

#[tokio::test]
async fn series_are_created_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    server
        .call(Method::POST, "/api/series", Some(token), Some(json!({ "title": "  " })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);
    let answer = server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "One" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let id: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/series/{id}"));
    let folder = server.save_point.join(id.to_string());
    assert!(folder.is_dir());
    let created = server.serie(token, id).await;
    assert_eq!(created.title, "One");
    assert_eq!(created.chapter_count, 0);

    let mut update = serie_update("One, edited");
    update["description"] = json!("About one");
    update["status"] = json!(2);
    update["isAgeRatingManual"] = json!(true);
    update["ageRatingId"] = json!(teen);
    update["libraryId"] = json!(9999);
    update["alternativeTitles"] = json!([
        { "name": " Uno ", "language": " es " },
        { "name": "  ", "language": "fr" }
    ]);
    update["creation"] = json!("2020-01-02T03:04:05Z");
    let answer = server
        .call(Method::PUT, &format!("/api/series/{id}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.serie(token, id).await;
    assert_eq!(updated.title, "One, edited");
    assert_eq!(updated.description, "About one");
    assert_eq!(updated.status as i32, 2);
    assert_eq!(updated.library_id, None);
    assert_eq!(updated.age_rating_id, Some(teen));
    assert!(updated.is_age_rating_manual);
    assert_eq!(updated.creation.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    assert_eq!(
        updated
            .alternative_titles
            .iter()
            .map(|t| (t.name.as_str(), t.language.as_str()))
            .collect::<Vec<_>>(),
        [("Uno", "es")]
    );

    server
        .call(
            Method::PUT,
            &format!("/api/series/{id}"),
            Some(token),
            Some(serie_update(" ")),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);
    server
        .call(Method::PUT, "/api/series/9999", Some(token), Some(serie_update("x")))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    std::fs::write(folder.join("poster"), png(2, 2)).unwrap();
    let answer = server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(!folder.exists());
    server
        .call(Method::GET, &format!("/api/series/{id}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    server
        .db
        .run(|c| diesel::delete(save_points::table).execute(c).map_err(DbError::from))
        .await
        .unwrap();
    server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "Two" })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NoSavePointAvailable);
}

#[tokio::test]
async fn a_held_serie_folder_answers_busy() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Busy", None).await;
    let _held = server.folders.hold(serie).await.unwrap();
    server
        .call(
            Method::DELETE,
            &format!("/api/series/{serie}"),
            Some(&owner.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
}

#[tokio::test]
async fn hidden_series_are_neither_shown_nor_changed_through_links() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::RelatedSeries, true).await;
    let one = server.add_serie("One", None).await;
    let two = server.add_serie("Two", None).await;
    let three = server.add_serie("Three", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;

    let mut conflicting = serie_update("One");
    conflicting["relations"] = json!([
        { "relatedSerieId": two, "relationType": 1 },
        { "relatedSerieId": two, "relationType": 0 }
    ]);
    server
        .call(
            Method::PUT,
            &format!("/api/series/{one}"),
            Some(token),
            Some(conflicting),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);

    let mut update = serie_update("One");
    update["relations"] = json!([
        { "relatedSerieId": two, "relationType": 1 },
        { "relatedSerieId": adult, "relationType": 2 },
        { "relatedSerieId": 9999, "relationType": 2 },
        { "relatedSerieId": one, "relationType": 2 }
    ]);
    update["similarSerieIds"] = json!([three, adult, 9999, one]);
    let answer = server
        .call(Method::PUT, &format!("/api/series/{one}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let seen = server.serie(token, one).await;
    assert_eq!(
        seen.relations
            .iter()
            .map(|r| (r.related_serie_id, r.relation_type as i32))
            .collect::<Vec<_>>(),
        [(two, 1), (adult, 2)]
    );
    assert_eq!(seen.similar_serie_ids, [three, adult]);
    // Symmetric, stored once.
    assert_eq!(server.serie(token, three).await.similar_serie_ids, [one]);
    assert!(server.serie(token, two).await.relations.is_empty());

    // An editor who cannot see the adult serie neither sees nor removes its links.
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadSeries,
                Permission::WriteSeries,
                Permission::DeleteSeries,
                Permission::ReadChapters,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let kid_view = server.serie(&kid.access_token, one).await;
    assert_eq!(kid_view.relations.len(), 1);
    assert_eq!(kid_view.similar_serie_ids, [three]);
    let looked_up: Vec<SerieDto> = server
        .call(
            Method::POST,
            "/api/series/lookup",
            Some(&kid.access_token),
            Some(json!([one])),
        )
        .await
        .json();
    assert_eq!(looked_up[0].similar_serie_ids, [three]);
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{one}"),
            Some(&kid.access_token),
            Some(serie_update("One")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let after = server.serie(token, one).await;
    assert_eq!(
        after.relations.iter().map(|r| r.related_serie_id).collect::<Vec<_>>(),
        [adult]
    );
    assert_eq!(after.similar_serie_ids, [adult]);
    assert!(server.serie(token, three).await.similar_serie_ids.is_empty());
    for (method, path) in [
        (Method::GET, format!("/api/series/{adult}/chapter-numbers")),
        (Method::DELETE, format!("/api/series/{adult}")),
    ] {
        server
            .call(method, &path, Some(&kid.access_token), None)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    server
        .call(
            Method::PUT,
            &format!("/api/series/{adult}"),
            Some(&kid.access_token),
            Some(serie_update("Adult")),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // The relations alone.
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([{ "relatedSerieId": one, "relationType": 0 }])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let two_seen = server.serie(token, two).await;
    assert_eq!(two_seen.relations[0].related_serie_id, one);
    assert_eq!(two_seen.title, "Two");
    server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([
                { "relatedSerieId": one, "relationType": 0 },
                { "relatedSerieId": one, "relationType": 1 }
            ])),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSerieData);

    // Feature off: the relations endpoint is refused and an update leaves the links alone.
    server.set_feature(token, FeatureType::RelatedSeries, false).await;
    server
        .call(
            Method::PUT,
            &format!("/api/series/{two}/relations"),
            Some(token),
            Some(json!([])),
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{two}"),
            Some(token),
            Some(serie_update("Two")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie(token, two).await.relations.len(), 1);

    // Deleting a serie drops the links to it.
    server
        .call(Method::DELETE, &format!("/api/series/{adult}"), Some(token), None)
        .await;
    let after = server.serie(token, one).await;
    assert!(after.relations.is_empty() && after.similar_serie_ids.is_empty());
}

#[tokio::test]
async fn search_applies_every_filter_to_visible_series_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let owner_id = owner.user.id;
    let library = server.add_library("Everyone").await;
    let teen = server.rating("Teen").await;
    let alpha = server.add_serie("Alpha 50%", None).await;
    let beta = server.add_serie("Beta", Some("Teen")).await;
    let gamma = server.add_serie("Gamma", None).await;
    let adult = server.add_serie("Alpha adult", Some("Adult")).await;
    server
        .db
        .run(move |c| {
            diesel::update(series::table.find(alpha))
                .set((series::library_id.eq(library), series::status.eq(1)))
                .execute(c)?;
            diesel::update(series::table.find(gamma))
                .set(series::description.eq("about ALPHA"))
                .execute(c)?;
            diesel::insert_into(alternative_titles::table)
                .values((
                    alternative_titles::serie_id.eq(beta),
                    alternative_titles::name.eq("alphabet"),
                    alternative_titles::language.eq("en"),
                ))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let alpha_1 = server
        .add_chapter(alpha, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    let alpha_2 = server.add_chapter(alpha, 2, &[("0.png", png(1, 1))]).await;
    let beta_1 = server
        .add_chapter(beta, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    server.add_read(alpha_1, owner_id, 1).await;
    server.add_read(alpha_2, owner_id, 0).await;
    server.add_read(beta_1, owner_id, 0).await;

    assert_eq!(server.search(token, json!({})).await, [alpha, beta, gamma, adult]);
    assert_eq!(
        server.search(token, json!({ "query": " alpha " })).await,
        [alpha, beta, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "query": "50%" })).await, [alpha]);
    assert!(server.search(token, json!({ "query": "a_p" })).await.is_empty());
    assert_eq!(
        server.search(token, json!({ "includedLibraries": [library] })).await,
        [alpha]
    );
    assert_eq!(
        server.search(token, json!({ "excludedLibraries": [library] })).await,
        [beta, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "includedStatuses": [1] })).await, [alpha]);
    assert_eq!(server.search(token, json!({ "excludedStatuses": [0] })).await, [alpha]);
    assert_eq!(
        server.search(token, json!({ "includedAgeRatings": [teen] })).await,
        [beta]
    );
    assert_eq!(
        server.search(token, json!({ "excludedAgeRatings": [teen] })).await,
        [alpha, gamma, adult]
    );
    assert_eq!(server.search(token, json!({ "minChapters": 2 })).await, [alpha]);
    assert_eq!(server.search(token, json!({ "maxChapters": 0 })).await, [gamma, adult]);
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [2] })).await,
        [alpha]
    );
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [1] })).await,
        [beta]
    );
    assert_eq!(
        server.search(token, json!({ "includedReadStatuses": [0] })).await,
        [gamma, adult]
    );
    // Nothing ranked: the included rank matches nothing, the excluded one nothing out.
    assert!(server.search(token, json!({ "includedRanks": [1] })).await.is_empty());
    assert_eq!(server.search(token, json!({ "excludedRanks": [1] })).await.len(), 4);

    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadSeries])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    assert_eq!(
        server.search(&kid.access_token, json!({ "query": "alpha" })).await,
        [alpha, gamma]
    );
    // The reads counted are the caller's own.
    assert_eq!(
        server
            .search(&kid.access_token, json!({ "includedReadStatuses": [0] }))
            .await,
        [alpha, gamma]
    );
}

#[tokio::test]
async fn chapter_numbers_reads_and_banners() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let serie = server.add_serie("One", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let second = server.add_chapter(serie, 2, &[("0.png", png(1, 1))]).await;
    let first = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    server.add_read(second, owner.user.id, 0).await;
    server.add_read(first, owner.user.id, 0).await;
    let kid_id = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadSeries,
                Permission::ReadChapters,
                Permission::ReadChapterRead,
            ],
        )
        .await;
    server.add_read(first, kid_id, 0).await;

    let numbers: Vec<u32> = server
        .call(
            Method::GET,
            &format!("/api/series/{serie}/chapter-numbers"),
            Some(token),
            None,
        )
        .await
        .json();
    assert_eq!(numbers, [1, 2]);
    let reads: Vec<ReadDto> = server
        .call(Method::GET, &format!("/api/series/{serie}/reads"), Some(token), None)
        .await
        .json();
    assert_eq!(
        reads.iter().map(|r| (r.chapter_id, r.user_id)).collect::<Vec<_>>(),
        [(first, owner.user.id), (second, owner.user.id)]
    );

    server
        .call(Method::GET, &format!("/api/series/{serie}/banner"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieHasNoBanner);
    std::fs::write(server.save_point.join(serie.to_string()).join("banner"), png(3, 1)).unwrap();
    let answer = server
        .call(Method::GET, &format!("/api/series/{serie}/banner"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), png(3, 1).as_slice());

    let kid = server.sign_in("kid", PASSWORD).await;
    for path in ["chapter-numbers", "reads", "banner"] {
        server
            .call(
                Method::GET,
                &format!("/api/series/{adult}/{path}"),
                Some(&kid.access_token),
                None,
            )
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    server
        .call(Method::GET, "/api/series/9999/reads", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
}

#[tokio::test]
async fn serie_edits_need_their_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("One", None).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    for (method, path, body) in [
        (Method::POST, "/api/series".to_owned(), Some(json!({ "title": "x" }))),
        (Method::PUT, format!("/api/series/{serie}"), Some(serie_update("x"))),
        (Method::PUT, format!("/api/series/{serie}/relations"), Some(json!([]))),
        (Method::DELETE, format!("/api/series/{serie}"), None),
        (Method::GET, format!("/api/series/{serie}/reads"), None),
        (Method::GET, format!("/api/series/{serie}/chapter-numbers"), None),
    ] {
        server
            .call(method, &path, Some(&reader.access_token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn serie_events_name_the_series_changed() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.set_feature(token, FeatureType::RelatedSeries, true).await;
    let other = server.add_serie("Other", None).await;
    let reader_id = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let address = server.listen().await;
    let mut socket = connect(address, &server.sign_in("reader", PASSWORD).await.access_token).await;

    let id: i64 = server
        .call(
            Method::POST,
            "/api/series",
            Some(token),
            Some(json!({ "title": "New" })),
        )
        .await
        .json();
    match next(&mut socket).await {
        Some(Notification::SerieCreated(serie)) => assert_eq!(serie.id, id),
        event => panic!("{event:?}"),
    }
    let mut update = serie_update("New");
    update["similarSerieIds"] = json!([other]);
    server
        .call(Method::PUT, &format!("/api/series/{id}"), Some(token), Some(update))
        .await;
    // The series of one update go out in id order.
    for expected in [other, id] {
        match next(&mut socket).await {
            Some(Notification::SerieUpdated(serie)) => assert_eq!(serie.id, expected),
            event => panic!("{event:?}"),
        }
    }
    server
        .call(Method::DELETE, &format!("/api/series/{id}"), Some(token), None)
        .await;
    server
        .hub
        .notify(Audience::User(reader_id), Notification::PersonDeleted(0));
    let rest = events(&mut socket).await;
    assert_eq!(rest, [json!({ "type": "SerieDeleted", "payload": id })]);
}

impl Server {
    async fn library(&self, token: &str, id: i64) -> LibraryDto {
        let answer = self
            .call(Method::GET, &format!("/api/libraries/{id}"), Some(token), None)
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    async fn library_ids(&self, token: &str) -> Vec<i64> {
        let answer = self.call(Method::GET, "/api/libraries", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    async fn library_of(&self, serie: i64) -> Option<i64> {
        self.db
            .run(move |c| {
                series::table
                    .find(serie)
                    .select(series::library_id)
                    .first(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    async fn put_in_library(&self, serie: i64, library: i64) {
        self.db
            .run(move |c| {
                diesel::update(series::table.find(serie))
                    .set(series::library_id.eq(library))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn libraries_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": " " })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidLibraryData);
    let answer = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Manga", "ageRatingId": teen })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let manga: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/libraries/{manga}"));
    let created = server.library(token, manga).await;
    assert_eq!(created.name, "Manga");
    assert_eq!(created.age_rating_id, Some(teen));
    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Manga" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    // An unknown age rating leaves it unrated.
    let comics: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Comics", "ageRatingId": 9999 })),
        )
        .await
        .json();
    assert_eq!(server.library(token, comics).await.age_rating_id, None);
    assert_eq!(server.library_ids(token).await, [manga, comics]);

    let path = format!("/api/libraries/{comics}");
    let answer = server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Bandes dessinées", "ageRatingId": teen })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.library(token, comics).await;
    assert_eq!(updated.name, "Bandes dessinées");
    assert_eq!(updated.age_rating_id, Some(teen));
    assert_eq!(updated.creation, server.library(token, comics).await.creation);
    // Its own name is no conflict.
    let answer = server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "name": "Bandes dessinées" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.library(token, comics).await.age_rating_id, None);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "Manga" })))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "" })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidLibraryData);
    server
        .call(
            Method::PUT,
            "/api/libraries/9999",
            Some(token),
            Some(json!({ "name": "x" })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);

    let serie = server.add_serie("In comics", None).await;
    server.put_in_library(serie, comics).await;
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        server.library_of(serie).await,
        None,
        "the serie is kept, without a library"
    );
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    assert_eq!(server.library_ids(token).await, [manga]);
}

#[tokio::test]
async fn hidden_libraries_are_not_found_but_keep_their_name() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let adult = server.add_library("Adult").await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadLibraries,
                Permission::WriteLibraries,
                Permission::DeleteLibraries,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let token = kid.access_token.as_str();
    let path = format!("/api/libraries/{adult}");

    assert!(server.library_ids(token).await.is_empty());
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "Mine" })))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);
    server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Library" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    let mine: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Mine" })),
        )
        .await
        .json();
    server
        .call(
            Method::PUT,
            &format!("/api/libraries/{mine}"),
            Some(token),
            Some(json!({ "name": "Library" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::LibraryAlreadyExists);
    assert_eq!(server.library_ids(token).await, [mine]);
}

#[tokio::test]
async fn libraries_need_their_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let library = server.add_library("Everyone").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadLibraries])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let path = format!("/api/libraries/{library}");

    for (method, uri) in [(Method::GET, "/api/libraries"), (Method::GET, path.as_str())] {
        server
            .call(method, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    assert_eq!(server.library_ids(&reader).await, [library]);
    let body = json!({ "name": "Other" });
    server
        .call(Method::POST, "/api/libraries", Some(&reader), Some(body.clone()))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::PUT, &path, Some(&reader), Some(body))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::DELETE, &path, Some(&reader), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}

#[tokio::test]
async fn library_events_follow_its_age_rating() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let readers = [Permission::ReadLibraries, Permission::ReadSeries];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &readers).await;
    let adult_id = server.add_user("adult", PASSWORD, "Adult", &readers).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap().to_owned();
                let detail = match kind.as_str() {
                    "SerieUpdated" => event["payload"]["libraryId"].clone(),
                    "LibraryDeleted" | "SerieDeleted" => event["payload"].clone(),
                    _ => event["payload"]["name"].clone(),
                };
                format!("{kind} {detail}")
            })
            .collect::<Vec<_>>()
    };
    // The events of each step, read before the next: the hub reads the rating as each event goes out.
    let step = async |kid: &mut Socket, adult: &mut Socket| {
        for user in [kid_id, adult_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (summary(events(kid).await), summary(events(adult).await))
    };

    let library: i64 = server
        .call(
            Method::POST,
            "/api/libraries",
            Some(token),
            Some(json!({ "name": "Library", "ageRatingId": adult_rating })),
        )
        .await
        .json();
    let (kid_events, adult_events) = step(&mut kid, &mut adult).await;
    assert!(kid_events.is_empty());
    assert_eq!(adult_events, ["LibraryCreated \"Library\""]);
    server.put_in_library(serie, library).await;
    let path = format!("/api/libraries/{library}");
    let put = async |name: &str, rating: Value| {
        let answer = server
            .call(
                Method::PUT,
                &path,
                Some(token),
                Some(json!({ "name": name, "ageRatingId": rating })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    };

    put("Library", Value::Null).await;
    let shown = [
        "LibraryUpdated \"Library\"".to_owned(),
        format!("SerieUpdated {library}"),
    ];
    assert_eq!(step(&mut kid, &mut adult).await, (shown.to_vec(), shown.to_vec()));
    put("Library", json!(adult_rating)).await;
    // The serie, not rated by hand, is rated from its library: hidden from the kid along.
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("LibraryDeleted {library}"), format!("SerieDeleted {serie}")],
            shown.to_vec()
        )
    );
    // Same rating: the series are not sent again.
    put("Renamed", json!(adult_rating)).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("LibraryDeleted {library}")],
            vec!["LibraryUpdated \"Renamed\"".to_owned()]
        )
    );
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    // Without a library, the serie is unrated again: shown to the kid.
    let deleted = vec![format!("LibraryDeleted {library}"), "SerieUpdated null".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (deleted.clone(), deleted));
}

impl Server {
    async fn age_ratings(&self, token: &str) -> Vec<AgeRatingDto> {
        self.call(Method::GET, "/api/age-ratings", Some(token), None)
            .await
            .json()
    }

    async fn create_age_rating(&self, token: &str, name: &str, value: i32) -> i64 {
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
    async fn serie_rating(&self, serie: i64) -> (Option<i64>, bool) {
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

    async fn rate_by_hand(&self, serie: i64, rating: Option<i64>) {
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
    // An editor who cannot see the Adult library or series still rerates them.
    server
        .add_user("editor", PASSWORD, "Teen", &[Permission::WriteAgeRatings])
        .await;
    let editor = server.sign_in("editor", PASSWORD).await.access_token;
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
            Some(&editor),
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

impl Server {
    async fn create_tag(&self, token: &str, name: &str) -> i64 {
        let answer = self
            .call(
                Method::POST,
                "/api/tags",
                Some(token),
                Some(json!({ "name": name, "colorArgb": -65536 })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        answer.json()
    }

    async fn update_tag(&self, token: &str, id: i64, name: &str, rating: Option<i64>) -> Answer {
        self.call(
            Method::PUT,
            &format!("/api/tags/{id}"),
            Some(token),
            Some(json!({ "id": id, "name": name, "colorArgb": 255, "ageRatingId": rating })),
        )
        .await
    }

    async fn tag(&self, token: &str, id: i64) -> TagDto {
        let answer = self
            .call(Method::GET, &format!("/api/tags/{id}"), Some(token), None)
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    async fn tag_series(&self, serie: i64, tags: &[i64]) {
        let tags = tags.to_vec();
        self.db
            .run(move |c| {
                for tag in tags {
                    diesel::insert_into(serie_tags::table)
                        .values((serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(tag)))
                        .execute(c)?;
                }
                Ok::<_, DbError>(())
            })
            .await
            .unwrap();
    }

    async fn tags_of(&self, serie: i64) -> Vec<i64> {
        self.db
            .run(move |c| {
                serie_tags::table
                    .filter(serie_tags::serie_id.eq(serie))
                    .order(serie_tags::tag_id)
                    .select(serie_tags::tag_id)
                    .load(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn tags_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;
    let serie = server.add_serie("Serie", None).await;

    server
        .call(
            Method::POST,
            "/api/tags",
            Some(token),
            Some(json!({ "name": " ", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidTagData);
    let action = server.create_tag(token, "Action").await;
    let drama = server.create_tag(token, "Drama").await;
    server
        .call(
            Method::POST,
            "/api/tags",
            Some(token),
            Some(json!({ "name": "Action", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);
    let ids: Vec<i64> = server.call(Method::GET, "/api/tags", Some(token), None).await.json();
    assert_eq!(ids, [action, drama]);
    assert_eq!(
        server.tag(token, action).await,
        TagDto {
            id: action,
            name: "Action".into(),
            color_argb: -65536,
            age_rating_id: None,
            serie_ids: Vec::new(),
        }
    );

    // A serie's tags are replaced by its update; unknown ones are dropped.
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([action, drama, 999]);
    let answer = server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie(token, serie).await.tag_ids, [action, drama]);
    assert_eq!(server.tag(token, action).await.serie_ids, [serie]);
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([drama]);
    server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
        .await;
    assert_eq!(server.serie(token, serie).await.tag_ids, [drama]);

    server
        .update_tag(token, action, " ", None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidTagData);
    server
        .update_tag(token, action, "Drama", None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);
    server
        .update_tag(token, 999, "Other", None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    assert_eq!(
        server.update_tag(token, action, "Fight", Some(teen)).await.status,
        StatusCode::OK
    );
    let updated = server.tag(token, action).await;
    assert_eq!(
        (updated.name.as_str(), updated.color_argb, updated.age_rating_id),
        ("Fight", 255, Some(teen))
    );
    // An unknown rating leaves it unrated.
    server.update_tag(token, action, "Fight", Some(999)).await;
    assert_eq!(server.tag(token, action).await.age_rating_id, None);

    let path = format!("/api/tags/{drama}");
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.serie(token, serie).await.tag_ids.is_empty());
    server
        .call(Method::GET, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
}

#[tokio::test]
async fn hidden_tags_are_left_out_and_kept() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult = server.rating("Adult").await;
    let open = server.create_tag(token, "Open").await;
    let hidden = server.create_tag(token, "Hidden").await;
    server.update_tag(token, hidden, "Hidden", Some(adult)).await;
    // Rated by hand, so the hidden tag does not hide the serie.
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.tag_series(serie, &[open, hidden]).await;
    server.tag_series(adult_serie, &[open]).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadTags,
                Permission::WriteTags,
                Permission::DeleteTags,
                Permission::ReadSeries,
                Permission::WriteSeries,
            ],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let kid = kid.as_str();

    let ids: Vec<i64> = server.call(Method::GET, "/api/tags", Some(kid), None).await.json();
    assert_eq!(ids, [open]);
    // Its hidden series are left out.
    assert_eq!(server.tag(kid, open).await.serie_ids, [serie]);
    assert_eq!(server.tag(token, open).await.serie_ids, [serie, adult_serie]);
    let path = format!("/api/tags/{hidden}");
    server
        .call(Method::GET, &path, Some(kid), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .update_tag(kid, hidden, "Renamed", None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    server
        .call(Method::DELETE, &path, Some(kid), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::TagDoesNotExist);
    // Its name stays taken.
    server
        .call(
            Method::POST,
            "/api/tags",
            Some(kid),
            Some(json!({ "name": "Hidden", "colorArgb": 0 })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::TagAlreadyExists);

    assert_eq!(server.serie(kid, serie).await.tag_ids, [open]);
    assert_eq!(
        server.search(kid, json!({ "includedTags": [hidden] })).await,
        Vec::<i64>::new()
    );
    assert_eq!(server.search(kid, json!({ "excludedTags": [hidden] })).await, [serie]);
    // An edit leaves the hidden tag on the serie, and cannot add it.
    let mut update = serie_update("Serie");
    update["tagIds"] = json!([]);
    server
        .call(Method::PUT, &format!("/api/series/{serie}"), Some(kid), Some(update))
        .await;
    assert_eq!(server.tags_of(serie).await, [hidden]);
    let other = server.add_serie("Other", None).await;
    let mut update = serie_update("Other");
    update["tagIds"] = json!([hidden, open]);
    server
        .call(Method::PUT, &format!("/api/series/{other}"), Some(kid), Some(update))
        .await;
    assert_eq!(server.tags_of(other).await, [open]);

    // Deleting a tag removes it from the series hidden from the deleter too.
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{open}"), Some(kid), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.tags_of(adult_serie).await.is_empty());
}

#[tokio::test]
async fn search_filters_by_tags() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let action = server.create_tag(token, "Action").await;
    let drama = server.create_tag(token, "Drama").await;
    let both = server.add_serie("Both", None).await;
    let action_only = server.add_serie("Action only", None).await;
    let none = server.add_serie("None", None).await;
    server.tag_series(both, &[action, drama]).await;
    server.tag_series(action_only, &[action]).await;

    assert_eq!(server.search(token, json!({ "includedTags": [drama] })).await, [both]);
    assert_eq!(
        server.search(token, json!({ "includedTags": [action, drama] })).await,
        [both, action_only]
    );
    assert_eq!(
        server.search(token, json!({ "excludedTags": [drama] })).await,
        [action_only, none]
    );
    assert_eq!(
        server
            .search(token, json!({ "includedTags": [action], "excludedTags": [drama] }))
            .await,
        [action_only]
    );
}

#[tokio::test]
async fn rating_a_tag_rerates_its_series() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let (everyone, teen, adult) = (
        server.rating("Everyone").await,
        server.rating("Teen").await,
        server.rating("Adult").await,
    );
    let library = server.add_library("Teen").await;
    let automatic = server.add_serie("Automatic", None).await;
    let manual = server.add_serie("Manual", None).await;
    server.rate_by_hand(manual, Some(everyone)).await;
    let tag = server.create_tag(token, "Tag").await;
    for serie in [automatic, manual] {
        server.put_in_library(serie, library).await;
        server.tag_series(serie, &[tag]).await;
    }
    // An editor who cannot see the tag once it is Adult, nor its series, still rerates them.
    server
        .add_user(
            "editor",
            PASSWORD,
            "Teen",
            &[Permission::WriteTags, Permission::WriteAgeRatings],
        )
        .await;
    let editor = server.sign_in("editor", PASSWORD).await.access_token;

    // The highest of the tags and library.
    assert_eq!(
        server.update_tag(token, tag, "Tag", Some(adult)).await.status,
        StatusCode::OK
    );
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));
    assert_eq!(server.serie_rating(manual).await, (Some(everyone), true));
    server.update_tag(token, tag, "Tag", Some(everyone)).await;
    assert_eq!(server.serie_rating(automatic).await, (Some(teen), false));
    server.update_tag(token, tag, "Tag", Some(adult)).await;

    // A new value of a rating can make another one the highest.
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/age-ratings/{teen}"),
            Some(&editor),
            Some(json!({ "name": "Teen", "value": 30 })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.serie_rating(automatic).await, (Some(teen), false));
    server
        .call(
            Method::PUT,
            &format!("/api/age-ratings/{teen}"),
            Some(token),
            Some(json!({ "name": "Teen", "value": 12 })),
        )
        .await;
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));

    // A rating a tag has cannot be deleted.
    server.rate_by_hand(manual, None).await;
    server.put_in_library(automatic, library).await;
    let answer = server
        .call(Method::DELETE, &format!("/api/libraries/{library}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie_rating(automatic).await, (Some(adult), false));
    server
        .call(Method::DELETE, &format!("/api/age-ratings/{adult}"), Some(token), None)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::AgeRatingInUse);

    // Deleting the tag rerates its series.
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{tag}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie_rating(automatic).await, (None, false));
}

#[tokio::test]
async fn tags_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let tag = server.create_tag(&owner.access_token, "Tag").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadTags])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let path = format!("/api/tags/{tag}");
    let body = json!({ "id": tag, "name": "Tag", "colorArgb": 0 });

    for uri in ["/api/tags", path.as_str()] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    for (method, uri, body) in [
        (Method::POST, "/api/tags", Some(body.clone())),
        (Method::PUT, path.as_str(), Some(body)),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn tag_events_follow_its_age_rating() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let readers = [Permission::ReadTags, Permission::ReadSeries];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &readers).await;
    let adult_id = server.add_user("adult", PASSWORD, "Adult", &readers).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap().to_owned();
                let detail = match kind.as_str() {
                    "SerieUpdated" => format!("{} {}", event["payload"]["id"], event["payload"]["tagIds"]),
                    "TagUpdated" | "TagCreated" => {
                        format!("{} {}", event["payload"]["name"], event["payload"]["serieIds"])
                    }
                    _ => event["payload"].to_string(),
                };
                format!("{kind} {detail}")
            })
            .collect::<Vec<_>>()
    };
    let step = async |kid: &mut Socket, adult: &mut Socket| {
        for user in [kid_id, adult_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (summary(events(kid).await), summary(events(adult).await))
    };

    let tag = server.create_tag(token, "Tag").await;
    let created = vec!["TagCreated \"Tag\" []".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (created.clone(), created));
    server.tag_series(serie, &[tag]).await;
    server.tag_series(adult_serie, &[tag]).await;

    // Its series are cut per reader.
    server.update_tag(token, tag, "Renamed", None).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("TagUpdated \"Renamed\" [{serie}]")],
            vec![format!("TagUpdated \"Renamed\" [{serie},{adult_serie}]")]
        )
    );
    // Hidden from the kid: gone for them, and out of the series they get. Both series are sent, rerated or not; the
    // hidden one is gone for the kid.
    server.update_tag(token, tag, "Renamed", Some(adult_rating)).await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieDeleted {adult_serie}"),
            ],
            vec![
                format!("TagUpdated \"Renamed\" [{serie},{adult_serie}]"),
                format!("SerieUpdated {serie} [{tag}]"),
                format!("SerieUpdated {adult_serie} [{tag}]"),
            ]
        )
    );
    let answer = server
        .call(Method::DELETE, &format!("/api/tags/{tag}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieDeleted {adult_serie}"),
            ],
            vec![
                format!("TagDeleted {tag}"),
                format!("SerieUpdated {serie} []"),
                format!("SerieUpdated {adult_serie} []"),
            ]
        )
    );
}

impl Server {
    async fn create_person(&self, token: &str, pseudonym: &str) -> i64 {
        let answer = self
            .call(
                Method::POST,
                "/api/persons",
                Some(token),
                Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": pseudonym })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED);
        answer.json()
    }

    async fn persons(&self, token: &str) -> Vec<PersonDto> {
        let answer = self.call(Method::GET, "/api/persons", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    async fn person_roles(&self, token: &str) -> Vec<PersonRoleDto> {
        let answer = self.call(Method::GET, "/api/person-roles", Some(token), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    }

    async fn role(&self, token: &str, name: &str) -> i64 {
        self.person_roles(token)
            .await
            .into_iter()
            .find(|role| role.name == name)
            .unwrap()
            .id
    }

    /// Stored as is, so the serie keeps its rating.
    async fn credit(&self, serie: i64, person: i64, role: i64) {
        self.db
            .run(move |c| {
                diesel::insert_into(serie_persons::table)
                    .values((
                        serie_persons::serie_id.eq(serie),
                        serie_persons::person_id.eq(person),
                        serie_persons::person_role_id.eq(role),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    async fn set_credits(&self, token: &str, serie: i64, credits: Value) -> Answer {
        let mut update = serie_update("Serie");
        update["persons"] = credits;
        self.call(Method::PUT, &format!("/api/series/{serie}"), Some(token), Some(update))
            .await
    }
}

fn credit(person_id: i64, person_role_id: i64) -> SeriePersonDto {
    SeriePersonDto {
        person_id,
        person_role_id,
    }
}

#[tokio::test]
async fn persons_are_created_listed_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let artist = server.role(token, "artist").await;
    let serie = server.add_serie("Serie", None).await;

    server
        .call(
            Method::POST,
            "/api/persons",
            Some(token),
            Some(json!({ "firstName": " ", "lastName": "", "pseudonym": "\t", "description": "x" })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonData);
    let one = server.create_person(token, "One").await;
    let two = server.create_person(token, "Two").await;
    server
        .call(
            Method::POST,
            "/api/persons",
            Some(token),
            Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": "One" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonAlreadyExists);
    assert_eq!(
        server.persons(token).await,
        [
            PersonDto {
                id: one,
                first_name: "First".into(),
                last_name: "Last".into(),
                pseudonym: "One".into(),
                description: String::new(),
                serie_ids: Vec::new(),
                series: Vec::new(),
            },
            PersonDto {
                id: two,
                first_name: "First".into(),
                last_name: "Last".into(),
                pseudonym: "Two".into(),
                description: String::new(),
                serie_ids: Vec::new(),
                series: Vec::new(),
            },
        ]
    );

    // A serie's credits are replaced by its update; those naming an unknown person or role are dropped.
    let answer = server
        .set_credits(
            token,
            serie,
            json!([
                { "personId": one, "personRoleId": author },
                { "personId": one, "personRoleId": artist },
                { "personId": one, "personRoleId": author },
                { "personId": two, "personRoleId": 999 },
                { "personId": 999, "personRoleId": author },
            ]),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let mut credits = vec![credit(one, author), credit(one, artist)];
    credits.sort_by_key(|credit| credit.person_role_id);
    assert_eq!(server.serie(token, serie).await.persons, credits);
    let persons = server.persons(token).await;
    assert_eq!(persons[0].serie_ids, [serie]);
    assert_eq!(persons[0].series.len(), 2);
    assert!(persons[0].series.contains(&PersonSerieDto {
        serie_id: serie,
        person_role_id: artist,
    }));
    assert!(persons[1].series.is_empty());
    server
        .set_credits(token, serie, json!([{ "personId": two, "personRoleId": artist }]))
        .await;
    assert_eq!(server.serie(token, serie).await.persons, [credit(two, artist)]);

    let path = format!("/api/persons/{one}");
    let update =
        |pseudonym: &str| json!({ "firstName": "", "lastName": "", "pseudonym": pseudonym, "description": "d" });
    server
        .call(Method::PUT, "/api/persons/999", Some(token), Some(update("Other")))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(update(" ")))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonData);
    server
        .call(
            Method::PUT,
            &path,
            Some(token),
            Some(json!({ "firstName": "First", "lastName": "Last", "pseudonym": "Two" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonAlreadyExists);
    let answer = server.call(Method::PUT, &path, Some(token), Some(update("Uno"))).await;
    assert_eq!(answer.status, StatusCode::OK);
    let updated = server.persons(token).await.remove(0);
    assert_eq!(
        (
            updated.first_name.as_str(),
            updated.pseudonym.as_str(),
            updated.description.as_str()
        ),
        ("", "Uno", "d")
    );

    // The poster is read from the data folder.
    let poster = format!("/api/persons/{two}/poster");
    server
        .call(Method::GET, &poster, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonHasNoPoster);
    server
        .call(Method::GET, "/api/persons/999/poster", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
    let file = server.dir.path().join("persons").join(two.to_string());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, png(2, 3)).unwrap();
    let answer = server.call(Method::GET, &poster, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), png(2, 3).as_slice());

    // Deleting takes them off every serie, with their poster.
    let path = format!("/api/persons/{two}");
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(server.serie(token, serie).await.persons.is_empty());
    assert!(!file.exists());
    assert_eq!(server.persons(token).await.len(), 1);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);
}

#[tokio::test]
async fn person_roles_are_created_listed_renamed_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let names: Vec<String> = server
        .person_roles(token)
        .await
        .into_iter()
        .map(|role| role.name)
        .collect();
    assert_eq!(names, ["author", "writer", "artist"]);

    server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": " " })),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonRoleData);
    server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "author" })),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonRoleAlreadyExists);
    let answer = server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "colorist" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let colorist: i64 = answer.json();
    assert_eq!(
        server.person_roles(token).await.last(),
        Some(&PersonRoleDto {
            id: colorist,
            name: "colorist".into(),
        })
    );

    let path = format!("/api/person-roles/{colorist}");
    server
        .call(
            Method::PUT,
            "/api/person-roles/999",
            Some(token),
            Some(json!({ "name": "inker" })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonRoleDoesNotExist);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "" })))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPersonRoleData);
    server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "artist" })))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::PersonRoleAlreadyExists);
    let answer = server
        .call(Method::PUT, &path, Some(token), Some(json!({ "name": "inker" })))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.person_roles(token).await.last().unwrap().name, "inker");

    // Deleting takes its credits off every serie.
    let serie = server.add_serie("Serie", None).await;
    let person = server.create_person(token, "One").await;
    let author = server.role(token, "author").await;
    server.credit(serie, person, colorist).await;
    server.credit(serie, person, author).await;
    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.serie(token, serie).await.persons, [credit(person, author)]);
    assert_eq!(server.person_roles(token).await.len(), 3);
    server
        .call(Method::DELETE, &path, Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonRoleDoesNotExist);
}

#[tokio::test]
async fn persons_show_credits_on_visible_series_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let person = server.create_person(token, "One").await;
    let author = server.role(token, "author").await;
    server.credit(serie, person, author).await;
    server.credit(adult_serie, person, author).await;
    server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadPersons, Permission::ReadSeries],
        )
        .await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;

    let seen = server.persons(&kid).await.remove(0);
    assert_eq!(seen.serie_ids, [serie]);
    assert_eq!(
        seen.series,
        [PersonSerieDto {
            serie_id: serie,
            person_role_id: author,
        }]
    );
    assert_eq!(server.persons(token).await[0].serie_ids, [serie, adult_serie]);
    // Searching by a person finds none of the hidden series.
    assert_eq!(
        server.search(&kid, json!({ "includedPersons": [person] })).await,
        [serie]
    );
}

#[tokio::test]
async fn search_filters_by_persons() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let artist = server.role(token, "artist").await;
    let one = server.create_person(token, "One").await;
    let two = server.create_person(token, "Two").await;
    let both = server.add_serie("Both", None).await;
    let one_only = server.add_serie("One only", None).await;
    let none = server.add_serie("None", None).await;
    server.credit(both, one, author).await;
    server.credit(both, two, artist).await;
    server.credit(one_only, one, artist).await;

    assert_eq!(server.search(token, json!({ "includedPersons": [two] })).await, [both]);
    assert_eq!(
        server.search(token, json!({ "includedPersons": [one, two] })).await,
        [both, one_only]
    );
    assert_eq!(
        server.search(token, json!({ "excludedPersons": [two] })).await,
        [one_only, none]
    );
    assert_eq!(
        server
            .search(token, json!({ "includedPersons": [one], "excludedPersons": [two] }))
            .await,
        [one_only]
    );
}

#[tokio::test]
async fn persons_and_roles_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let person = server.create_person(&owner.access_token, "One").await;
    let role = server.role(&owner.access_token, "author").await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadPersons])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let person_path = format!("/api/persons/{person}");
    let poster = format!("/api/persons/{person}/poster");
    let role_path = format!("/api/person-roles/{role}");
    let person_body = json!({ "pseudonym": "Other" });
    let role_body = json!({ "name": "other" });

    for uri in ["/api/persons", "/api/person-roles"] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    server
        .call(Method::GET, &poster, Some(&nobody), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    for (method, uri, body) in [
        (Method::POST, "/api/persons", Some(person_body.clone())),
        (Method::PUT, person_path.as_str(), Some(person_body)),
        (Method::DELETE, person_path.as_str(), None),
        (Method::POST, "/api/person-roles", Some(role_body.clone())),
        (Method::PUT, role_path.as_str(), Some(role_body)),
        (Method::DELETE, role_path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

#[tokio::test]
async fn person_events_cut_credits_per_reader() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let author = server.role(token, "author").await;
    let readers = [Permission::ReadPersons];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &readers).await;
    let adult_id = server.add_user("adult", PASSWORD, "Adult", &readers).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let kind = event["type"].as_str().unwrap().to_owned();
                let detail = match kind.as_str() {
                    "PersonCreated" | "PersonUpdated" => {
                        format!("{} {}", event["payload"]["pseudonym"], event["payload"]["serieIds"])
                    }
                    "PersonRoleCreated" | "PersonRoleUpdated" => event["payload"]["name"].to_string(),
                    _ => event["payload"].to_string(),
                };
                format!("{kind} {detail}")
            })
            .collect::<Vec<_>>()
    };
    let step = async |kid: &mut Socket, adult: &mut Socket| {
        for user in [kid_id, adult_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (summary(events(kid).await), summary(events(adult).await))
    };

    let person = server.create_person(token, "One").await;
    let created = vec!["PersonCreated \"One\" []".to_owned()];
    assert_eq!(step(&mut kid, &mut adult).await, (created.clone(), created));
    server.credit(adult_serie, person, author).await;

    // Crediting them on a serie updates them, their credits cut per reader.
    server
        .set_credits(token, serie, json!([{ "personId": person, "personRoleId": author }]))
        .await;
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("PersonUpdated \"One\" [{serie}]")],
            vec![format!("PersonUpdated \"One\" [{serie},{adult_serie}]")]
        )
    );
    // An unchanged credit list sends nothing about them.
    server
        .set_credits(token, serie, json!([{ "personId": person, "personRoleId": author }]))
        .await;
    assert_eq!(step(&mut kid, &mut adult).await, (Vec::new(), Vec::new()));
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/persons/{person}"),
            Some(token),
            Some(json!({ "pseudonym": "Uno" })),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        step(&mut kid, &mut adult).await,
        (
            vec![format!("PersonUpdated \"Uno\" [{serie}]")],
            vec![format!("PersonUpdated \"Uno\" [{serie},{adult_serie}]")]
        )
    );

    let answer = server
        .call(
            Method::POST,
            "/api/person-roles",
            Some(token),
            Some(json!({ "name": "inker" })),
        )
        .await;
    let inker: i64 = answer.json();
    server
        .call(
            Method::PUT,
            &format!("/api/person-roles/{inker}"),
            Some(token),
            Some(json!({ "name": "colorist" })),
        )
        .await;
    server
        .call(Method::DELETE, &format!("/api/person-roles/{inker}"), Some(token), None)
        .await;
    let roles = vec![
        "PersonRoleCreated \"inker\"".to_owned(),
        "PersonRoleUpdated \"colorist\"".to_owned(),
        format!("PersonRoleDeleted {inker}"),
    ];
    assert_eq!(step(&mut kid, &mut adult).await, (roles.clone(), roles));

    let answer = server
        .call(Method::DELETE, &format!("/api/persons/{person}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let deleted = vec![format!("PersonDeleted {person}")];
    assert_eq!(step(&mut kid, &mut adult).await, (deleted.clone(), deleted));
}

impl Server {
    /// A chapter of `pages` pages.
    async fn add_pages(&self, serie_id: i64, number: i64, pages: usize) -> i64 {
        let names: Vec<String> = (0..pages).map(|page| format!("{page:03}.png")).collect();
        let pages: Vec<(&str, Vec<u8>)> = names.iter().map(|name| (name.as_str(), png(1, 1))).collect();
        self.add_chapter(serie_id, number, &pages).await
    }

    async fn add_read_at(&self, chapter_id: i64, user_id: i64, page: i64, date: &str) {
        let date = chrono::DateTime::parse_from_rfc3339(date).unwrap().to_utc();
        self.db
            .run(move |c| {
                diesel::insert_into(reads::table)
                    .values((
                        reads::chapter_id.eq(chapter_id),
                        reads::user_id.eq(user_id),
                        reads::page.eq(page),
                        reads::date.eq(date),
                    ))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    async fn stored_read(&self, chapter_id: i64, user_id: i64) -> Option<(i64, chrono::DateTime<chrono::Utc>)> {
        self.db
            .run(move |c| {
                reads::table
                    .find((chapter_id, user_id))
                    .select((reads::page, reads::date))
                    .first(c)
                    .optional()
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    async fn mark_read(&self, token: &str, body: Value) -> Answer {
        self.call(Method::POST, "/api/me/reads", Some(token), Some(body)).await
    }

    /// The chapter ids and pages read of `continue-reading`.
    async fn continue_reading(&self, token: &str, count: &str) -> Vec<(i64, Option<u32>)> {
        let answer = self
            .call(
                Method::GET,
                &format!("/api/me/continue-reading{count}"),
                Some(token),
                None,
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer
            .json::<Vec<Value>>()
            .into_iter()
            .map(|item| {
                (
                    item["chapter"]["id"].as_i64().unwrap(),
                    item["read"]["page"].as_u64().map(|page| page as u32),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn reads_record_the_page_reached_and_a_finished_chapter_stays_finished() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let serie = server.add_serie("One", None).await;
    let chapter = server.add_pages(serie, 1, 5).await;
    let other = server.add_pages(serie, 2, 3).await;

    let answer = server
        .mark_read(token, json!({ "chapterId": chapter, "page": 0 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(server.stored_read(chapter, me).await.unwrap().0, 0);
    server
        .mark_read(token, json!({ "chapterId": chapter, "page": 2 }))
        .await;
    assert_eq!(server.stored_read(chapter, me).await.unwrap().0, 2);

    // Past the last page is the last page; finished, it is kept with its date.
    server
        .mark_read(token, json!({ "chapterId": chapter, "page": 99 }))
        .await;
    let finished = server.stored_read(chapter, me).await.unwrap();
    assert_eq!(finished.0, 4);
    server
        .mark_read(
            token,
            json!({ "chapterId": chapter, "page": 1, "date": "2020-01-01T00:00:00Z" }),
        )
        .await;
    assert_eq!(server.stored_read(chapter, me).await.unwrap(), finished);

    // A past date is taken, a future one is now.
    server
        .mark_read(
            token,
            json!({ "chapterId": other, "page": 0, "date": "2020-01-02T03:04:05" }),
        )
        .await;
    assert_eq!(
        server.stored_read(other, me).await.unwrap().1,
        chrono::DateTime::parse_from_rfc3339("2020-01-02T03:04:05Z").unwrap()
    );
    let before = chrono::Utc::now();
    server
        .mark_read(
            token,
            json!({ "chapterId": other, "page": 1, "date": "2999-01-01T00:00:00Z" }),
        )
        .await;
    let (page, date) = server.stored_read(other, me).await.unwrap();
    assert_eq!(page, 1);
    assert!(date >= before && date <= chrono::Utc::now());

    // Other users' reads are their own.
    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::WriteChapterRead, Permission::ReadChapterRead],
        )
        .await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    server
        .mark_read(&kid_session.access_token, json!({ "chapterId": chapter, "page": 1 }))
        .await;
    assert_eq!(server.stored_read(chapter, kid).await.unwrap().0, 1);
    assert_eq!(server.stored_read(chapter, me).await.unwrap(), finished);

    server
        .mark_read(token, json!({ "chapterId": 9999, "page": 0 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden = server.add_pages(adult, 1, 2).await;
    server
        .mark_read(&kid_session.access_token, json!({ "chapterId": hidden, "page": 0 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    assert_eq!(server.stored_read(hidden, kid).await, None);
}

#[tokio::test]
async fn reading_before_a_chapter_finishes_the_earlier_ones_and_unread_forgets_one() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 3).await;
    let second = server.add_pages(serie, 2, 4).await;
    let third = server.add_pages(serie, 3, 2).await;
    let fourth = server.add_pages(serie, 4, 2).await;
    let elsewhere = server.add_pages(server.add_serie("Two", None).await, 1, 2).await;
    server.add_read_at(first, me, 2, "2020-01-01T00:00:00Z").await;
    server.add_read_at(second, me, 1, "2020-01-01T00:00:00Z").await;

    let before = chrono::Utc::now();
    let answer = server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{fourth}"),
            Some(token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let finished_first = server.stored_read(first, me).await.unwrap();
    assert_eq!(finished_first.0, 2);
    assert_eq!(
        finished_first.1,
        chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap()
    );
    let (page, date) = server.stored_read(second, me).await.unwrap();
    assert_eq!(page, 3);
    assert!(date >= before);
    assert_eq!(server.stored_read(third, me).await.unwrap().0, 1);
    assert_eq!(server.stored_read(fourth, me).await, None);
    assert_eq!(server.stored_read(elsewhere, me).await, None);
    server
        .call(Method::POST, "/api/me/reads/before/9999", Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);

    let answer = server
        .call(Method::DELETE, &format!("/api/me/reads/{second}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.stored_read(second, me).await, None);
    let answer = server
        .call(Method::DELETE, &format!("/api/me/reads/{second}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);

    // A read of a chapter hidden from the caller is left alone.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden = server.add_pages(adult, 1, 2).await;
    let kid = server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::WriteChapterRead])
        .await;
    server.add_read(hidden, kid, 0).await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    let answer = server
        .call(
            Method::DELETE,
            &format!("/api/me/reads/{hidden}"),
            Some(&kid_session.access_token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.stored_read(hidden, kid).await.unwrap().0, 0);
    server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{hidden}"),
            Some(&kid_session.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
}

#[tokio::test]
async fn read_events_reach_the_reader_only() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let other = server
        .add_user("other", PASSWORD, "Adult", &[Permission::ReadChapterRead])
        .await;
    let address = server.listen().await;
    let mut socket = connect(address, token).await;
    let other_session = server.sign_in("other", PASSWORD).await;
    let mut other_socket = connect(address, &other_session.access_token).await;
    let serie = server.add_serie("One", None).await;
    let first = server.add_pages(serie, 1, 3).await;
    let second = server.add_pages(serie, 2, 3).await;
    let third = server.add_pages(serie, 3, 3).await;

    server
        .mark_read(
            token,
            json!({ "chapterId": first, "page": 1, "date": "2020-01-01T00:00:00Z" }),
        )
        .await;
    server
        .call(
            Method::POST,
            &format!("/api/me/reads/before/{third}"),
            Some(token),
            None,
        )
        .await;
    server
        .call(Method::DELETE, &format!("/api/me/reads/{first}"), Some(token), None)
        .await;
    server
        .call(Method::DELETE, &format!("/api/me/reads/{first}"), Some(token), None)
        .await;
    for user in [me, other] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    let received = events(&mut socket).await;
    let summary: Vec<(Value, Value)> = received
        .iter()
        .map(|event| {
            let payload = &event["payload"];
            let target = if payload.is_object() {
                json!([payload["chapterId"], payload["page"], payload["userId"]])
            } else {
                payload.clone()
            };
            (event["type"].clone(), target)
        })
        .collect();
    assert_eq!(
        summary,
        [
            (json!("ReadCreated"), json!([first, 1, me])),
            (json!("ReadCreated"), json!([first, 2, me])),
            (json!("ReadCreated"), json!([second, 2, me])),
            (json!("ReadDeleted"), json!(first)),
        ]
    );
    assert_eq!(received[0]["payload"]["date"], json!("2020-01-01T00:00:00Z"));
    assert_eq!(events(&mut other_socket).await, Vec::<Value>::new());
}

#[tokio::test]
async fn continue_reading_lists_series_in_progress_with_their_next_chapter() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    assert_eq!(server.continue_reading(token, "").await, []);

    // Partly read: continued where the user stopped.
    let partly = server.add_serie("Partly", None).await;
    let partly_one = server.add_pages(partly, 1, 5).await;
    server.add_read_at(partly_one, me, 2, "2020-01-01T00:00:00Z").await;
    // Finished chapter: the next one, never opened.
    let next = server.add_serie("Next", None).await;
    let next_one = server.add_pages(next, 1, 2).await;
    let next_two = server.add_pages(next, 2, 2).await;
    server.add_read_at(next_one, me, 1, "2020-01-02T00:00:00Z").await;
    // Finished serie: not in progress.
    let done = server.add_serie("Done", None).await;
    let done_one = server.add_pages(done, 1, 2).await;
    server.add_read_at(done_one, me, 1, "2020-01-05T00:00:00Z").await;
    // An earlier chapter read again is where the user is; finished chapters after it are skipped.
    let again = server.add_serie("Again", None).await;
    let again_one = server.add_pages(again, 1, 2).await;
    let again_two = server.add_pages(again, 2, 2).await;
    let again_three = server.add_pages(again, 3, 2).await;
    let again_four = server.add_pages(again, 4, 2).await;
    server.add_read_at(again_three, me, 1, "2020-01-03T00:00:00Z").await;
    server.add_read_at(again_four, me, 0, "2020-01-03T00:00:00Z").await;
    server.add_read_at(again_one, me, 0, "2020-01-04T00:00:00Z").await;
    server.add_read_at(again_two, me, 1, "2020-01-01T00:00:00Z").await;
    // Of chapters read together, the furthest is where the user is.
    let together = server.add_serie("Together", None).await;
    let together_one = server.add_pages(together, 1, 2).await;
    let together_two = server.add_pages(together, 2, 2).await;
    let together_three = server.add_pages(together, 3, 2).await;
    server.add_read_at(together_one, me, 1, "2019-06-01T00:00:00Z").await;
    server.add_read_at(together_two, me, 1, "2019-06-01T00:00:00Z").await;
    // Another user's reads are ignored.
    let theirs = server.add_serie("Theirs", None).await;
    let theirs_one = server.add_pages(theirs, 1, 2).await;
    let other = server.add_user("other", PASSWORD, "Adult", &[]).await;
    server.add_read_at(theirs_one, other, 0, "2021-01-01T00:00:00Z").await;
    // Hidden from a kid.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_one = server.add_pages(adult, 1, 2).await;

    assert_eq!(
        server.continue_reading(token, "").await,
        [
            (again_one, Some(0)),
            (next_two, None),
            (partly_one, Some(2)),
            (together_three, None),
        ]
    );
    assert_eq!(
        server.continue_reading(token, "?count=2").await,
        [(again_one, Some(0)), (next_two, None)]
    );
    for count in ["?count=0", "?count=-5"] {
        assert_eq!(server.continue_reading(token, count).await, [(again_one, Some(0))]);
    }
    server
        .call(Method::GET, "/api/me/continue-reading?count=many", Some(token), None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);

    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadChapterRead, Permission::ReadChapters],
        )
        .await;
    server.add_read_at(adult_one, kid, 0, "2020-01-01T00:00:00Z").await;
    server.add_read_at(partly_one, kid, 0, "2019-01-01T00:00:00Z").await;
    let kid_session = server.sign_in("kid", PASSWORD).await;
    assert_eq!(
        server.continue_reading(&kid_session.access_token, "").await,
        [(partly_one, Some(0))]
    );
}

#[tokio::test]
async fn progress_counts_the_finished_chapters_of_each_serie_started() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = &owner.access_token;
    let me = owner.user.id;
    let progress = |token: String| {
        let server = &server;
        async move {
            let answer = server.call(Method::GET, "/api/me/progress", Some(&token), None).await;
            assert_eq!(answer.status, StatusCode::OK);
            answer
                .json::<Vec<Value>>()
                .into_iter()
                .map(|item| {
                    (
                        item["serieId"].as_i64().unwrap(),
                        item["chapters"].as_u64().unwrap(),
                        item["finished"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(progress(token.clone()).await, []);

    // Three chapters: one finished, one started.
    let started = server.add_serie("Started", None).await;
    let started_one = server.add_pages(started, 1, 2).await;
    let started_two = server.add_pages(started, 2, 3).await;
    server.add_pages(started, 3, 2).await;
    server.add_read_at(started_one, me, 1, "2020-01-01T00:00:00Z").await;
    server.add_read_at(started_two, me, 0, "2020-01-01T00:00:00Z").await;
    // Never read: left out.
    let unread = server.add_serie("Unread", None).await;
    server.add_pages(unread, 1, 2).await;
    // Another user's reads are not the caller's.
    let other = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let theirs = server.add_serie("Theirs", None).await;
    let theirs_one = server.add_pages(theirs, 1, 2).await;
    server.add_read_at(theirs_one, other, 1, "2020-01-01T00:00:00Z").await;
    // Hidden from a kid.
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_one = server.add_pages(adult, 1, 2).await;
    server.add_read_at(adult_one, me, 1, "2020-01-01T00:00:00Z").await;

    assert_eq!(progress(token.clone()).await, [(started, 3, 1), (adult, 1, 1)]);

    let kid = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadChapterRead, Permission::ReadChapters],
        )
        .await;
    server.add_read_at(adult_one, kid, 1, "2020-01-01T00:00:00Z").await;
    server.add_read_at(started_one, kid, 0, "2020-01-01T00:00:00Z").await;
    let kid_token = server.sign_in("kid", PASSWORD).await.access_token;
    assert_eq!(progress(kid_token).await, [(started, 3, 0)]);
}

#[tokio::test]
async fn reading_progress_needs_its_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("One", None).await;
    let chapter = server.add_pages(serie, 1, 2).await;
    server
        .add_user(
            "reader",
            PASSWORD,
            "Adult",
            &[Permission::ReadChapterRead, Permission::ReadSeries],
        )
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/me/reads".to_owned(),
            Some(json!({ "chapterId": chapter, "page": 0 })),
        ),
        (Method::POST, format!("/api/me/reads/before/{chapter}"), None),
        (Method::DELETE, format!("/api/me/reads/{chapter}"), None),
        (Method::GET, "/api/me/continue-reading".to_owned(), None),
        (Method::GET, "/api/me/progress".to_owned(), None),
    ] {
        server
            .call(method, &uri, Some(&token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
}

impl Server {
    async fn create_volume(&self, token: &str, serie: i64, range: (u32, u32), title: &str) -> Answer {
        let body = json!({ "serieId": serie, "startIndex": range.0, "endIndex": range.1, "title": title });
        self.call(Method::POST, "/api/volumes", Some(token), Some(body)).await
    }

    async fn volumes(&self, token: &str, serie: i64) -> Vec<VolumeDto> {
        self.call(Method::GET, &format!("/api/series/{serie}/volumes"), Some(token), None)
            .await
            .json()
    }

    async fn edit_volumes(&self, token: &str, serie: i64, edit: Value) -> Answer {
        self.call(
            Method::PUT,
            &format!("/api/series/{serie}/volumes"),
            Some(token),
            Some(edit),
        )
        .await
    }
}

/// `(title, start, end)` of each volume, by first chapter.
fn volume_ranges(volumes: &[VolumeDto]) -> Vec<(&str, u32, u32)> {
    volumes
        .iter()
        .map(|volume| (volume.title.as_str(), volume.start_index, volume.end_index))
        .collect()
}

#[tokio::test]
async fn volumes_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;

    let answer = server.create_volume(token, serie, (11, 20), "Two").await;
    assert_eq!(answer.status, StatusCode::CREATED);
    let two: i64 = answer.json();
    assert_eq!(answer.headers[header::LOCATION], format!("/api/volumes/{two}"));
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    server
        .create_volume(token, serie, (10, 10), "Overlap")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::VolumesCannotOverlap);
    server
        .create_volume(token, serie, (30, 29), "Backwards")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidVolumeData);
    server
        .create_volume(token, serie + 100, (1, 1), "Nowhere")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("One", 1, 10), ("Two", 11, 20)]
    );
    let volume: VolumeDto = server
        .call(Method::GET, &format!("/api/volumes/{one}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        volume,
        VolumeDto {
            id: one,
            serie_id: serie,
            start_index: 1,
            end_index: 10,
            title: "One".into(),
        }
    );

    let path = format!("/api/volumes/{one}");
    let update = |start: u32, end: u32| json!({ "startIndex": start, "endIndex": end, "title": "First" });
    server
        .call(Method::PUT, &path, Some(token), Some(update(1, 11)))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::VolumesCannotOverlap);
    server
        .call(Method::PUT, &path, Some(token), Some(update(5, 4)))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidVolumeData);
    // Its own range does not count.
    let answer = server.call(Method::PUT, &path, Some(token), Some(update(2, 10))).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("First", 2, 10), ("Two", 11, 20)]
    );

    let answer = server.call(Method::DELETE, &path, Some(token), None).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    for (method, body) in [
        (Method::GET, None),
        (Method::PUT, Some(update(1, 1))),
        (Method::DELETE, None),
    ] {
        server
            .call(method, &path, Some(token), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
    }
    assert_eq!(volume_ranges(&server.volumes(token, serie).await), [("Two", 11, 20)]);
    server
        .call(
            Method::GET,
            &format!("/api/series/{}/volumes", serie + 100),
            Some(token),
            None,
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // Deleting the serie takes its volumes along.
    let answer = server
        .call(Method::DELETE, &format!("/api/series/{serie}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::GET, &format!("/api/volumes/{two}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
}

#[tokio::test]
async fn two_volumes_trade_ranges_in_one_save() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let two: i64 = server.create_volume(token, serie, (11, 20), "Two").await.json();
    let three: i64 = server.create_volume(token, serie, (21, 30), "Three").await.json();

    let answer = server
        .edit_volumes(
            token,
            serie,
            json!({
                "deleted": [three, three, 999],
                "updated": [
                    { "id": one, "startIndex": 11, "endIndex": 20 },
                    { "id": two, "startIndex": 1, "endIndex": 10, "title": null },
                ],
                "created": [{ "startIndex": 21, "endIndex": 25, "title": "New" }],
            }),
        )
        .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    let volumes = server.volumes(token, serie).await;
    assert_eq!(
        volume_ranges(&volumes),
        [("Two", 1, 10), ("One", 11, 20), ("New", 21, 25)]
    );
    assert_eq!(volumes[0].id, two);
    assert_eq!(volumes[1].id, one);
    // Only what is given changes.
    let answer = server
        .edit_volumes(token, serie, json!({ "updated": [{ "id": one, "title": "First" }] }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        volume_ranges(&server.volumes(token, serie).await),
        [("Two", 1, 10), ("First", 11, 20), ("New", 21, 25)]
    );
}

#[tokio::test]
async fn a_refused_volume_save_changes_nothing() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    let other = server.add_serie("Other", None).await;
    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let two: i64 = server.create_volume(token, serie, (11, 20), "Two").await.json();
    let elsewhere: i64 = server.create_volume(token, other, (1, 5), "Elsewhere").await.json();
    let before = server.volumes(token, serie).await;

    for (edit, status, code) in [
        (
            json!({
                "deleted": [two],
                "updated": [{ "id": one, "title": "Renamed", "endIndex": 12 }],
                "created": [{ "startIndex": 12, "endIndex": 15, "title": "New" }],
            }),
            StatusCode::BAD_REQUEST,
            ErrorCode::VolumesCannotOverlap,
        ),
        (
            json!({ "deleted": [two], "updated": [{ "id": one, "startIndex": 11, "endIndex": 10 }] }),
            StatusCode::BAD_REQUEST,
            ErrorCode::InvalidVolumeData,
        ),
        // Not a volume of the serie.
        (
            json!({ "deleted": [two], "updated": [{ "id": elsewhere, "title": "Moved" }] }),
            StatusCode::NOT_FOUND,
            ErrorCode::VolumeDoesNotExist,
        ),
        // Deleted in the same save.
        (
            json!({ "deleted": [two], "updated": [{ "id": two, "title": "Gone" }] }),
            StatusCode::NOT_FOUND,
            ErrorCode::VolumeDoesNotExist,
        ),
    ] {
        server
            .edit_volumes(token, serie, edit)
            .await
            .assert_refused(status, code);
        assert_eq!(server.volumes(token, serie).await, before);
    }
    server
        .edit_volumes(token, serie + 100, json!({}))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        volume_ranges(&server.volumes(token, other).await),
        [("Elsewhere", 1, 5)]
    );
}

#[tokio::test]
async fn volumes_need_their_permissions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let volume: i64 = server.create_volume(&owner, serie, (1, 10), "One").await.json();
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadVolumes])
        .await;
    server
        .add_user("writer", PASSWORD, "Adult", &[Permission::WriteVolumes])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let writer = server.sign_in("writer", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let serie_path = format!("/api/series/{serie}/volumes");
    let path = format!("/api/volumes/{volume}");

    for uri in [serie_path.as_str(), path.as_str()] {
        server
            .call(Method::GET, uri, Some(&nobody), None)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
        assert_eq!(
            server.call(Method::GET, uri, Some(&reader), None).await.status,
            StatusCode::OK
        );
    }
    let update = json!({ "startIndex": 1, "endIndex": 10, "title": "One" });
    let create = json!({ "serieId": serie, "startIndex": 20, "endIndex": 30, "title": "Two" });
    for (method, uri, body) in [
        (Method::POST, "/api/volumes", Some(create)),
        (Method::PUT, path.as_str(), Some(update)),
        (Method::PUT, serie_path.as_str(), Some(json!({}))),
        (Method::DELETE, path.as_str(), None),
    ] {
        server
            .call(method, uri, Some(&reader), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    // Deleting in a save needs DeleteVolumes too.
    server
        .edit_volumes(&writer, serie, json!({ "deleted": [volume] }))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    server
        .call(Method::DELETE, &path, Some(&writer), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    let answer = server
        .edit_volumes(
            &writer,
            serie,
            json!({ "updated": [{ "id": volume, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn volumes_of_hidden_series_are_not_found() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(serie, Some(adult_rating)).await;
    let volume: i64 = server.create_volume(&owner, serie, (1, 10), "One").await.json();
    let permissions = [
        Permission::ReadVolumes,
        Permission::WriteVolumes,
        Permission::DeleteVolumes,
    ];
    server.add_user("kid", PASSWORD, "Everyone", &permissions).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let serie_path = format!("/api/series/{serie}/volumes");
    let path = format!("/api/volumes/{volume}");

    for (method, uri, body) in [
        (Method::GET, serie_path.as_str(), None),
        (Method::PUT, serie_path.as_str(), Some(json!({ "deleted": [volume] }))),
        (
            Method::POST,
            "/api/volumes",
            Some(json!({ "serieId": serie, "startIndex": 20, "endIndex": 30, "title": "Two" })),
        ),
    ] {
        server
            .call(method, uri, Some(&kid), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    for (method, body) in [
        (Method::GET, None),
        (
            Method::PUT,
            Some(json!({ "startIndex": 1, "endIndex": 10, "title": "Kid" })),
        ),
        (Method::DELETE, None),
    ] {
        server
            .call(method, &path, Some(&kid), body)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::VolumeDoesNotExist);
    }
    assert_eq!(volume_ranges(&server.volumes(&owner, serie).await), [("One", 1, 10)]);
}

#[tokio::test]
async fn volume_events_follow_the_age_rating_of_their_serie() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let token = owner.as_str();
    let adult_rating = server.rating("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    server.rate_by_hand(serie, None).await;
    let adult_serie = server.add_serie("Adult serie", Some("Adult")).await;
    server.rate_by_hand(adult_serie, Some(adult_rating)).await;
    let kid_id = server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadVolumes])
        .await;
    let adult_id = server
        .add_user("adult", PASSWORD, "Adult", &[Permission::ReadVolumes])
        .await;
    let other_id = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;
    let mut other = connect(address, &server.sign_in("other", PASSWORD).await.access_token).await;

    let summary = |events: Vec<Value>| {
        events
            .into_iter()
            .map(|event| {
                let detail = match &event["payload"] {
                    Value::Object(volume) => volume["title"].to_string(),
                    payload => payload.to_string(),
                };
                format!("{} {detail}", event["type"].as_str().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let step = async |kid: &mut Socket, adult: &mut Socket, other: &mut Socket| {
        for user in [kid_id, adult_id, other_id] {
            server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        }
        (
            summary(events(kid).await),
            summary(events(adult).await),
            summary(events(other).await),
        )
    };

    let one: i64 = server.create_volume(token, serie, (1, 10), "One").await.json();
    let hidden: i64 = server.create_volume(token, adult_serie, (1, 10), "Hidden").await.json();
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec!["VolumeCreated \"One\"".to_owned()],
            vec![
                "VolumeCreated \"One\"".to_owned(),
                "VolumeCreated \"Hidden\"".to_owned()
            ],
            vec![]
        )
    );

    let answer = server
        .edit_volumes(
            token,
            serie,
            json!({
                "deleted": [one],
                "created": [{ "startIndex": 1, "endIndex": 5, "title": "New" }],
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let answer = server
        .edit_volumes(
            token,
            adult_serie,
            json!({ "updated": [{ "id": hidden, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    // Unchanged: nothing goes out.
    let answer = server
        .edit_volumes(
            token,
            adult_serie,
            json!({ "updated": [{ "id": hidden, "title": "Renamed" }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec![format!("VolumeDeleted {one}"), "VolumeCreated \"New\"".to_owned()],
            vec![
                format!("VolumeDeleted {one}"),
                "VolumeCreated \"New\"".to_owned(),
                "VolumeUpdated \"Renamed\"".to_owned()
            ],
            vec![]
        )
    );

    // A deletion goes to every ReadVolumes holder.
    let answer = server
        .call(Method::DELETE, &format!("/api/volumes/{hidden}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(
        step(&mut kid, &mut adult, &mut other).await,
        (
            vec![format!("VolumeDeleted {hidden}")],
            vec![format!("VolumeDeleted {hidden}")],
            vec![]
        )
    );
}

/// A real image, red, in the given format.
fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let red = image::Rgb([200, 30, 30]);
    let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(width, height, red));
    let format = match format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Webp => image::ImageFormat::WebP,
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

/// A `PUT` of the image as the `file` of a form.
async fn upload(server: &Server, uri: &str, token: &str, image: &[u8], only_when_absent: bool) -> Answer {
    let mut body = b"--part\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image\"\r\n\r\n".to_vec();
    body.extend_from_slice(image);
    body.extend_from_slice(b"\r\n--part--\r\n");
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=part");
    if only_when_absent {
        request = request.header(header::IF_NONE_MATCH, "*");
    }
    server.send(request.body(Body::from(body)).unwrap()).await
}

fn stored_width(path: &Path) -> u32 {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(images::format_of(&bytes), Some(ImageFormat::Webp), "{}", path.display());
    image::load_from_memory(&bytes).unwrap().width()
}

#[tokio::test]
async fn posters_and_banners_are_uploaded_and_replaced() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let person = server.create_person(&token, "One").await;
    let first = picture(40, 60, ImageFormat::Webp);
    let second = picture(50, 60, ImageFormat::Webp);

    for (kind, exists) in [
        ("poster", ErrorCode::PosterAlreadyExists),
        ("banner", ErrorCode::BannerAlreadyExists),
    ] {
        let uri = format!("/api/series/{serie}/{kind}");
        let created = upload(&server, &uri, &token, &first, true).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.headers[header::LOCATION], uri.as_str());
        assert_eq!(stored_width(&folder.join(kind)), 40);

        upload(&server, &uri, &token, &second, true)
            .await
            .assert_refused(StatusCode::PRECONDITION_FAILED, exists);
        assert_eq!(stored_width(&folder.join(kind)), 40);
        assert_eq!(
            upload(&server, &uri, &token, &second, false).await.status,
            StatusCode::OK
        );
        // Stored as sent.
        assert_eq!(std::fs::read(folder.join(kind)).unwrap(), second);
    }

    let uri = format!("/api/persons/{person}/poster");
    let stored = server.dir.path().join("persons").join(person.to_string());
    for (image, width) in [(&first, 40), (&second, 50)] {
        assert_eq!(upload(&server, &uri, &token, image, false).await.status, StatusCode::OK);
        assert_eq!(stored_width(&stored), width);
    }

    // Neither another format nor a poster wider than the settings allow is taken.
    let wide = picture(SettingsDataDto::default().max_poster_width + 1, 10, ImageFormat::Webp);
    let png = picture(40, 60, ImageFormat::Png);
    let uri = format!("/api/series/{serie}/poster");
    for bytes in [&wide, &png] {
        upload(&server, &uri, &token, bytes, false)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPosterData);
    }
}

#[tokio::test]
async fn invalid_and_unwanted_uploads_are_refused() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let person = server.create_person(&token, "One").await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let image = picture(40, 60, ImageFormat::Webp);
    let too_large = vec![0; 20 * 1024 * 1024 + 1];

    for (uri, invalid) in [
        (format!("/api/series/{serie}/poster"), ErrorCode::InvalidPosterData),
        (format!("/api/series/{serie}/banner"), ErrorCode::InvalidBannerData),
        (
            format!("/api/persons/{person}/poster"),
            ErrorCode::InvalidPersonPosterData,
        ),
    ] {
        for bytes in [&b"not an image"[..], &too_large] {
            upload(&server, &uri, &token, bytes, false)
                .await
                .assert_refused(StatusCode::BAD_REQUEST, invalid);
        }
        upload(&server, &uri, &nobody, &image, false)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    upload(&server, "/api/series/999/poster", &token, &image, false)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    upload(&server, "/api/persons/999/poster", &token, &image, false)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);

    // The folder of the serie held by another: try again.
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let _held = server.folders.acquire(serie).await;
    upload(&server, &format!("/api/series/{serie}/poster"), &token, &image, false)
        .await
        .assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
}

impl Server {
    /// A second save point, in a folder of its own.
    async fn add_save_point(&self, token: &str) -> (i64, PathBuf) {
        let folder = self.dir.path().join("other");
        std::fs::create_dir(&folder).unwrap();
        let id = self
            .post_json(
                "/api/save-points",
                Some(token),
                json!({ "path": folder.to_string_lossy() }),
            )
            .await
            .json();
        (id, folder)
    }

    async fn deletion_preview(&self, token: &str, id: i64) -> SavePointDeletionPreviewDto {
        let uri = format!("/api/save-points/{id}/deletion-preview");
        self.call(Method::GET, &uri, Some(token), None).await.json()
    }

    async fn delete_save_point(&self, token: &str, id: i64) -> Answer {
        self.call(Method::DELETE, &format!("/api/save-points/{id}"), Some(token), None)
            .await
    }
}

/// The save point events up to the one ending the deletion.
async fn deletion_events(socket: &mut Socket) -> Vec<Notification> {
    let mut events = Vec::new();
    loop {
        let event = next(socket).await.expect("closed before the deletion ended");
        let ended = matches!(
            event,
            Notification::SavePointDeleted(_) | Notification::SavePointDeletionFailed(_)
        );
        if ended || matches!(event, Notification::SavePointDeletionProgress(_)) {
            events.push(event);
        }
        if ended {
            return events;
        }
    }
}

#[tokio::test]
async fn deleting_a_save_point_moves_its_series_to_another() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let empty = server.add_serie("Without folder", None).await;
    let serie = server.add_serie("With a chapter", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let file = format!("{serie}/1.cbz");
    let content = std::fs::read(server.save_point.join(&file)).unwrap();
    let (other_id, other) = server.add_save_point(token).await;

    let preview = server.deletion_preview(token, server.save_point_id).await;
    assert_eq!(
        preview,
        SavePointDeletionPreviewDto {
            series_count: 2,
            size: content.len() as i64,
            refusal: None
        }
    );

    let mut socket = connect(server.listen().await, token).await;
    let answer = server.delete_save_point(token, server.save_point_id).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    let events = deletion_events(&mut socket).await;
    let Some(Notification::SavePointDeleted(done)) = events.last() else {
        panic!("not deleted: {events:?}");
    };
    assert_eq!((done.moved_series, done.total_series), (2, 2));

    assert_eq!(std::fs::read(other.join(&file)).unwrap(), content);
    assert!(!server.save_point.join(serie.to_string()).exists());
    let ids: Vec<i64> = server
        .call(Method::GET, "/api/save-points", Some(token), None)
        .await
        .json();
    assert_eq!(ids, vec![other_id]);
    // Still there, as is the one that had no folder.
    server.serie(token, serie).await;
    server.serie(token, empty).await;
    let running: Vec<SavePointDeletionDto> = server
        .call(Method::GET, "/api/save-points/deletions", Some(token), None)
        .await
        .json();
    assert!(running.is_empty());
}

#[tokio::test]
async fn a_save_point_deletion_without_room_is_refused() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let serie = server.add_serie("Huge", None).await;
    server
        .delete_save_point(token, server.save_point_id)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NoSavePointAvailable);
    server.add_save_point(token).await;
    // Sparse: takes no room, but would once copied.
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir(&folder).unwrap();
    std::fs::File::create(folder.join("1.cbz"))
        .unwrap()
        .set_len(1 << 43)
        .unwrap();

    let preview = server.deletion_preview(token, server.save_point_id).await;
    assert_eq!(preview.refusal, Some(ErrorCode::NotEnoughSpaceInSavePoints));
    assert_eq!(preview.size, 1 << 43);
    server
        .delete_save_point(token, server.save_point_id)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::NotEnoughSpaceInSavePoints);
    assert!(folder.join("1.cbz").exists());
}

#[tokio::test]
async fn a_serie_folder_gone_stops_the_deletion() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let serie = server.add_serie("Gone", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    std::fs::remove_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let (other_id, other) = server.add_save_point(token).await;

    let mut socket = connect(server.listen().await, token).await;
    let answer = server.delete_save_point(token, server.save_point_id).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED);
    let events = deletion_events(&mut socket).await;
    assert!(
        matches!(events.last(), Some(Notification::SavePointDeletionFailed(failed)) if failed.moved_series == 0),
        "{events:?}"
    );
    let ids: Vec<i64> = server
        .call(Method::GET, "/api/save-points", Some(token), None)
        .await
        .json();
    assert_eq!(ids, vec![server.save_point_id, other_id]);
    assert!(!other.join(serie.to_string()).exists());
}

/// A `POST` of a chapter's form, the archive holding these pages.
async fn post_chapter(server: &Server, uri: &str, token: &str, fields: &[(&str, String)], pages: usize) -> Answer {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for page in 0..pages {
        zip.start_file(format!("{page}.webp"), zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&picture(40, 60, ImageFormat::Webp)).unwrap();
    }
    let archive = zip.finish().unwrap().into_inner();

    let mut body = Vec::new();
    for (name, value) in fields {
        write!(
            body,
            "--part\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    body.extend_from_slice(
        b"--part\r\nContent-Disposition: form-data; name=\"file\"; filename=\"chapter.cbz\"\r\n\r\n",
    );
    body.extend(archive);
    body.extend_from_slice(b"\r\n--part--\r\n");
    let request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=part");
    server.send(request.body(Body::from(body)).unwrap()).await
}

/// The chapter of the serie with this many pages.
async fn chapter_with_pages(server: &Server, serie: i64, pages: i64) -> (i64, chrono::DateTime<chrono::Utc>) {
    server
        .db
        .run(move |c| {
            chapters::table
                .filter(chapters::serie_id.eq(serie))
                .filter(chapters::number_of_pages.eq(pages))
                .select((chapters::id, chapters::creation))
                .first(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn chapters_are_uploaded_and_replaced() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    let mut dated = fields.to_vec();
    dated.push(("Creation", "2020-01-02T03:04:05Z".to_owned()));

    post_chapter(&server, "/api/chapters/replacements", &token, &fields, 1)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let added = post_chapter(&server, "/api/chapters", &token, &dated, 2).await;
    assert_eq!(added.status, StatusCode::CREATED);
    let (id, creation) = chapter_with_pages(&server, serie, 2).await;
    assert_eq!(creation.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    let sizes = server
        .call(
            Method::GET,
            &format!("/api/chapters/{id}/page-sizes"),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(sizes.json::<Vec<Value>>().len(), 2);

    post_chapter(&server, "/api/chapters", &token, &fields, 1)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::ChapterAlreadyExists);

    let replaced = post_chapter(&server, "/api/chapters/replacements", &token, &fields, 3).await;
    assert_eq!(replaced.status, StatusCode::OK);
    assert_eq!(chapter_with_pages(&server, serie, 3).await, (id, creation));

    // An archive without a page is refused.
    let fields = [("serieId", serie.to_string()), ("number", "2".to_owned())];
    post_chapter(&server, "/api/chapters", &token, &fields, 0)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidChapterData);

    let missing = [("SerieId", "999".to_owned()), ("Number", "1".to_owned())];
    post_chapter(&server, "/api/chapters", &token, &missing, 1)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    post_chapter(&server, "/api/chapters", &token, &missing[..1], 1)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
}

impl Server {
    async fn candidates(&self, token: &str, query: &str) -> Vec<SerieLinkCandidateDto> {
        let uri = format!("/api/serie-links/candidates?{query}");
        self.call(Method::GET, &uri, Some(token), None).await.json()
    }

    async fn add_alternative_title(&self, serie_id: i64, name: &str) {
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

impl Server {
    async fn enable_issues(&self, token: &str) {
        for feature in [FeatureType::AutomaticIssues, FeatureType::ReportedIssues] {
            let uri = format!("/api/features/{}", feature as i32);
            let answer = self.call(Method::PUT, &uri, Some(token), Some(json!(true))).await;
            assert_eq!(answer.status, StatusCode::OK);
        }
    }

    async fn issues(&self, token: &str, path: &str) -> Vec<Value> {
        self.call(Method::GET, &format!("/api/issues/{path}"), Some(token), None)
            .await
            .json()
    }

    /// Polls the automatic issues of series until one of the problem is there, or not, as wanted.
    async fn serie_problems(&self, token: &str, serie: i64, wanted: &[i64]) -> Vec<i64> {
        let mut found = Vec::new();
        for _ in 0..500 {
            found = self
                .issues(token, "series/automatic")
                .await
                .iter()
                .filter(|issue| issue["serieId"] == serie)
                .map(|issue| issue["problem"].as_i64().unwrap())
                .collect();
            if found == wanted {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        found
    }

    async fn set_min_chapter_width(&self, token: &str, width: u32) {
        let settings = SettingsDataDto {
            min_chapter_width: width,
            ..SettingsDataDto::default()
        };
        let answer = self
            .call(
                Method::PUT,
                "/api/settings",
                Some(token),
                Some(serde_json::to_value(settings).unwrap()),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn lowering_the_minimum_chapter_width_clears_its_issues_without_opening_archives() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    let narrow = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let wide = server.add_chapter(serie, 2, &[("1.png", png(10, 10))]).await;
    server
        .db
        .run(move |c| {
            diesel::update(chapters::table.find(narrow))
                .set(chapters::min_page_width.eq(300))
                .execute(c)?;
            diesel::update(chapters::table.find(wide))
                .set(chapters::min_page_width.eq(700))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let address = server.listen().await;
    let mut socket = connect(address, &token).await;
    // Nothing is opened to find the narrow chapters: the files are gone.
    std::fs::remove_dir_all(server.save_point.join(serie.to_string())).unwrap();

    server.set_min_chapter_width(&token, 600).await;
    let issues = server.issues(&token, "chapters/automatic").await;
    assert_eq!(issues.len(), 1);
    assert_eq!(
        (issues[0]["chapterId"].as_i64(), issues[0]["problem"].as_i64()),
        (Some(narrow), Some(0))
    );
    assert!(issues[0]["createdAt"].is_string());
    let owner_id: i64 = server
        .db
        .run(|c| users::table.select(users::id).first(c).map_err(DbError::from))
        .await
        .unwrap();
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [serde_json::to_value(Notification::AutomaticChapterIssuesChanged(
            IssueChapterAutomaticType::ImageTooSmall
        ))
        .unwrap()]
    );

    server.set_min_chapter_width(&token, 200).await;
    assert_eq!(server.issues(&token, "chapters/automatic").await, Vec::<Value>::new());
    server.set_min_chapter_width(&token, 800).await;
    assert_eq!(server.issues(&token, "chapters/automatic").await.len(), 2);
}

#[tokio::test]
async fn reported_issues_are_created_listed_and_closed() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server
        .add_user(
            "reader",
            PASSWORD,
            "Everyone",
            &[
                Permission::ReadAllIssues,
                Permission::WriteIssues,
                Permission::ReadSeries,
            ],
        )
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let chapter = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let hidden_chapter = server.add_chapter(hidden, 1, &[("1.png", png(10, 10))]).await;

    // Off until the feature is on.
    server
        .call(Method::GET, "/api/issues/chapters/reported", Some(token), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    server.enable_issues(token).await;

    let types = server.issues(token, "chapters/reported/types").await;
    assert_eq!(
        types.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
        ["Missing pages", "Wrong order", "Bad quality"]
    );
    let serie_types = server.issues(token, "series/reported/types").await;
    assert_eq!(serie_types.len(), 3);
    let problem = types[0]["id"].as_i64().unwrap();
    let serie_problem = serie_types[1]["id"].as_i64().unwrap();

    let address = server.listen().await;
    let mut socket = connect(address, token).await;

    let report = json!({ "chapterId": chapter, "problemId": problem });
    let created = server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(report.clone()),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let id: i64 = created.json();
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(report),
        )
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::IssueAlreadyExists);
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": chapter, "problemId": 999 })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::IssueDoesNotExist);
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": 999, "problemId": problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    // Hidden from the reader: not found.
    server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": hidden_chapter, "problemId": problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    let on_serie = server
        .call(
            Method::POST,
            "/api/issues/series/reported",
            Some(&reader.access_token),
            Some(json!({ "serieId": serie, "problemId": serie_problem })),
        )
        .await;
    assert_eq!(on_serie.status, StatusCode::CREATED);
    let serie_issue: i64 = on_serie.json();
    server
        .call(
            Method::POST,
            "/api/issues/series/reported",
            Some(&reader.access_token),
            Some(json!({ "serieId": hidden, "problemId": serie_problem })),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);

    // The owner sees the reports, the reader can write but the age rating hides what it cannot see.
    let listed = server.issues(token, "chapters/reported").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], json!(id));
    assert_eq!(listed[0]["chapterId"], json!(chapter));
    assert_eq!(listed[0]["userId"], json!(owner_of(&server, "reader").await));
    assert_eq!(server.issues(token, "series/reported").await.len(), 1);

    let owner_id = owner_of(&server, "owner").await;
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    let seen = events(&mut socket).await;
    assert_eq!(
        seen.iter().map(|event| event["type"].clone()).collect::<Vec<_>>(),
        ["ReportedChapterIssueCreated", "ReportedSerieIssueCreated"]
    );

    // Closing needs its own permission.
    server
        .call(
            Method::DELETE,
            &format!("/api/issues/chapters/reported/{id}"),
            Some(&reader.access_token),
            None,
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    for (path, id) in [("chapters", id), ("series", serie_issue)] {
        let uri = format!("/api/issues/{path}/reported/{id}");
        let closed = server.call(Method::DELETE, &uri, Some(token), None).await;
        assert_eq!(closed.status, StatusCode::NO_CONTENT);
        server
            .call(Method::DELETE, &uri, Some(token), None)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::IssueDoesNotExist);
    }
    server
        .hub
        .notify(Audience::User(owner_id), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            serde_json::to_value(Notification::ReportedChapterIssueDeleted(id)).unwrap(),
            serde_json::to_value(Notification::ReportedSerieIssueDeleted(serie_issue)).unwrap(),
        ]
    );

    // A report stays when its reporter goes.
    let again = server
        .call(
            Method::POST,
            "/api/issues/chapters/reported",
            Some(&reader.access_token),
            Some(json!({ "chapterId": chapter, "problemId": problem })),
        )
        .await;
    assert_eq!(again.status, StatusCode::CREATED);
    let reader_id = owner_of(&server, "reader").await;
    server
        .call(Method::DELETE, &format!("/api/users/{reader_id}"), Some(token), None)
        .await;
    let listed = server.issues(token, "chapters/reported").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["userId"], json!(null));
}

async fn owner_of(server: &Server, username: &str) -> i64 {
    let username = username.to_owned();
    server
        .db
        .run(move |c| {
            users::table
                .filter(users::username.eq(username))
                .select(users::id)
                .first(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn issues_are_listed_only_for_the_series_a_reader_may_see() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server.enable_issues(&owner.access_token).await;
    server
        .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadAllIssues])
        .await;
    let kid = server.sign_in("kid", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    for serie in [open, hidden] {
        let chapter = server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
        server
            .db
            .run(move |c| {
                diesel::update(chapters::table.find(chapter))
                    .set(chapters::min_page_width.eq(5))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }
    server.set_min_chapter_width(&owner.access_token, 800).await;
    assert_eq!(server.issues(&owner.access_token, "chapters/automatic").await.len(), 2);
    assert_eq!(server.issues(&kid.access_token, "chapters/automatic").await.len(), 1);
}

#[tokio::test]
async fn a_serie_is_checked_for_missing_chapters_and_its_description_after_an_edit() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    server.add_chapter(serie, 3, &[("1.png", png(10, 10))]).await;

    // An empty description is shorter than the minimum, and chapter 2 is missing.
    let edit = |description: &str| {
        let mut body = serie_update("Serie");
        body["description"] = json!(description);
        body
    };
    let answer = server
        .call(
            Method::PUT,
            &format!("/api/series/{serie}"),
            Some(&token),
            Some(edit("")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    // MissingChapter 3, DescriptionTooShort 4.
    assert_eq!(server.serie_problems(&token, serie, &[3, 4]).await, [3, 4]);

    let long = "d".repeat(150);
    server
        .call(
            Method::PUT,
            &format!("/api/series/{serie}"),
            Some(&token),
            Some(edit(&long)),
        )
        .await;
    assert_eq!(server.serie_problems(&token, serie, &[3]).await, [3]);

    // Changing the limits checks every serie again from the database.
    let settings = SettingsDataDto {
        max_description_length: 100,
        ..SettingsDataDto::default()
    };
    server
        .call(
            Method::PUT,
            "/api/settings",
            Some(&token),
            Some(serde_json::to_value(settings).unwrap()),
        )
        .await;
    assert_eq!(server.serie_problems(&token, serie, &[3, 5]).await, [3, 5]);
}

#[tokio::test]
async fn a_poster_raises_and_clears_its_issues() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.enable_issues(&token).await;
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let uri = format!("/api/series/{serie}/poster");

    // The settings changing checks every serie: this one has no poster. PosterMissing is 1.
    let settings = SettingsDataDto {
        min_poster_width: 100,
        max_poster_width: 700,
        ..SettingsDataDto::default()
    };
    let put = |settings: SettingsDataDto| {
        server.call(
            Method::PUT,
            "/api/settings",
            Some(&token),
            Some(serde_json::to_value(settings).unwrap()),
        )
    };
    assert_eq!(put(settings).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[1]).await, [1]);

    // 40 pixels wide is under the minimum: PosterTooSmall is 2.
    let created = upload(&server, &uri, &token, &picture(40, 60, ImageFormat::Webp), true).await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(server.serie_problems(&token, serie, &[2]).await, [2]);

    // Lowering the minimum clears it from the stored width.
    let lowered = SettingsDataDto {
        min_poster_width: 30,
        ..settings
    };
    assert_eq!(put(lowered).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[]).await, Vec::<i64>::new());

    // A file that is no image: PosterCouldNotOpen is 0.
    std::fs::write(
        server.save_point.join(serie.to_string()).join("poster"),
        b"not an image",
    )
    .unwrap();
    let again = SettingsDataDto {
        min_poster_width: 31,
        max_poster_width: 600,
        ..lowered
    };
    assert_eq!(put(again).await.status, StatusCode::OK);
    assert_eq!(server.serie_problems(&token, serie, &[0]).await, [0]);
}

impl Server {
    async fn ranks(&self, token: &str) -> Vec<RankDto> {
        self.call(Method::GET, "/api/ranks", Some(token), None).await.json()
    }

    async fn rank(&self, token: &str, name: &str) -> i64 {
        let found = self.ranks(token).await.into_iter().find(|rank| rank.name == name);
        found.unwrap().id
    }

    async fn rank_serie(&self, token: &str, serie: i64, rank: i64) -> Answer {
        self.call(
            Method::POST,
            "/api/me/ranks",
            Some(token),
            Some(json!({ "serieId": serie, "rankId": rank })),
        )
        .await
    }

    async fn my_ranks(&self, token: &str) -> Vec<(i64, i64)> {
        let ranks: Vec<UserRankDto> = self.call(Method::GET, "/api/me/ranks", Some(token), None).await.json();
        ranks.into_iter().map(|rank| (rank.serie_id, rank.rank_id)).collect()
    }

    async fn delete_rank(&self, token: &str, id: i64, action: &str) -> Answer {
        self.call(
            Method::DELETE,
            &format!("/api/ranks/{id}?action={action}"),
            Some(token),
            None,
        )
        .await
    }
}

const ALL_RANKS: [Permission; 4] = [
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

fn owner_of_kid(connection: &mut SqliteConnection) -> i64 {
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

const ALL_CATEGORIES: [Permission; 2] = [Permission::ReadMyCategories, Permission::WriteMyCategories];

impl Server {
    async fn categories(&self, token: &str) -> Vec<UserCategoryDto> {
        self.call(Method::GET, "/api/me/categories", Some(token), None)
            .await
            .json()
    }

    async fn add_category(&self, token: &str, name: &str) -> Answer {
        self.call(
            Method::POST,
            "/api/me/categories",
            Some(token),
            Some(json!({ "name": name })),
        )
        .await
    }

    async fn category_serie(&self, method: Method, token: &str, category: i64, serie: i64) -> Answer {
        self.call(
            method,
            &format!("/api/me/categories/{category}/series/{serie}"),
            Some(token),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn categories_are_created_renamed_ordered_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let first: i64 = server.add_category(token, " Favourites ").await.json();
    let second: i64 = server.add_category(token, "Later").await.json();
    let third: i64 = server.add_category(token, "Done").await.json();
    let names = |categories: Vec<UserCategoryDto>| -> Vec<(i64, String, i32)> {
        categories.into_iter().map(|c| (c.id, c.name, c.order)).collect()
    };
    assert_eq!(
        names(server.categories(token).await),
        [
            (first, "Favourites".into(), 0),
            (second, "Later".into(), 1),
            (third, "Done".into(), 2)
        ]
    );

    server
        .add_category(token, "Later")
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserCategoryAlreadyExists);
    for bad in [" ".to_owned(), "x".repeat(51)] {
        server
            .add_category(token, &bad)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    }

    let rename = async |id: i64, name: &str| {
        server
            .call(
                Method::PUT,
                &format!("/api/me/categories/{id}"),
                Some(token),
                Some(json!({ "name": name })),
            )
            .await
    };
    assert_eq!(rename(second, "Soon").await.status, StatusCode::OK);
    rename(second, "Done")
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserCategoryAlreadyExists);
    rename(second, "")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    rename(99999, "X")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);

    let order = async |ids: Value| {
        server
            .call(Method::PUT, "/api/me/categories/order", Some(token), Some(ids))
            .await
    };
    assert_eq!(order(json!([third, first, second])).await.status, StatusCode::OK);
    assert_eq!(
        names(server.categories(token).await),
        [
            (third, "Done".into(), 0),
            (first, "Favourites".into(), 1),
            (second, "Soon".into(), 2)
        ]
    );
    for bad in [
        json!([third, first]),
        json!([third, first, first]),
        json!([third, first, second, 9]),
    ] {
        order(bad)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    }

    let delete = async |id: i64| {
        server
            .call(Method::DELETE, &format!("/api/me/categories/{id}"), Some(token), None)
            .await
    };
    assert_eq!(delete(first).await.status, StatusCode::NO_CONTENT);
    delete(first)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    assert_eq!(server.categories(token).await.len(), 2);
}

#[tokio::test]
async fn category_series_keep_their_order_and_hidden_ones_are_left_out() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.add_user("kid", PASSWORD, "Everyone", &ALL_CATEGORIES).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let open = server.add_serie("Open", Some("Everyone")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let late = server.add_serie("Late", None).await;
    let category: i64 = server.add_category(token, "Mixed").await.json();
    for serie in [late, adult, open] {
        assert_eq!(
            server.category_serie(Method::PUT, token, category, serie).await.status,
            StatusCode::OK
        );
    }
    // Again: nothing changes, the place stays.
    assert_eq!(
        server.category_serie(Method::PUT, token, category, late).await.status,
        StatusCode::OK
    );
    assert_eq!(server.categories(token).await[0].serie_ids, [late, adult, open]);
    server
        .category_serie(Method::PUT, token, category, 99999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .category_serie(Method::PUT, token, 99999, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);

    // Another user never sees or touches it.
    assert!(server.categories(&kid).await.is_empty());
    server
        .category_serie(Method::PUT, &kid, category, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    let mine: i64 = server.add_category(&kid, "Mine").await.json();
    server
        .category_serie(Method::PUT, &kid, mine, adult)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        server.category_serie(Method::PUT, &kid, mine, open).await.status,
        StatusCode::OK
    );
    assert_eq!(server.categories(&kid).await[0].serie_ids, [open]);
    // The kid's name may be the owner's too.
    assert_eq!(server.add_category(&kid, "Mixed").await.status, StatusCode::CREATED);

    // Removing: a serie not in it is fine, one hidden from the caller stays.
    assert_eq!(
        server
            .category_serie(Method::DELETE, token, category, adult)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server
            .category_serie(Method::DELETE, token, category, adult)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.categories(token).await[0].serie_ids, [late, open]);
    server
        .category_serie(Method::DELETE, token, 99999, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    // Deleting a serie or the category takes its place away, the series stay.
    server
        .call(
            Method::DELETE,
            &format!("/api/me/categories/{category}"),
            Some(token),
            None,
        )
        .await;
    assert!(server.categories(token).await.is_empty());
}

#[tokio::test]
async fn categories_need_their_permissions() {
    let server = Server::start().await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadMyCategories])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    assert!(server.categories(&reader).await.is_empty());
    assert_eq!(server.add_category(&reader, "A").await.status, StatusCode::FORBIDDEN);
    let answer = server
        .call(Method::GET, "/api/me/categories", Some(&nobody), None)
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
}

impl Server {
    async fn add_named_library(&self, name: &str, rating: &str) -> i64 {
        let rating = self.rating(rating).await;
        let name = name.to_owned();
        self.db
            .run(move |c| {
                diesel::insert_into(libraries::table)
                    .values((
                        libraries::name.eq(name),
                        libraries::creation.eq(chrono::Utc::now()),
                        libraries::age_rating_id.eq(rating),
                    ))
                    .returning(libraries::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }

    async fn add_user_rank(&self, user_id: i64, serie_id: i64, value: i64) {
        use manax_server::schema::{ranks, user_ranks};
        self.db
            .run(move |c| {
                let rank: i64 = ranks::table.filter(ranks::value.eq(value)).select(ranks::id).first(c)?;
                diesel::insert_into(user_ranks::table)
                    .values((
                        user_ranks::user_id.eq(user_id),
                        user_ranks::serie_id.eq(serie_id),
                        user_ranks::rank_id.eq(rank),
                    ))
                    .execute(c)?;
                Ok::<_, DbError>(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn stats_count_what_the_caller_may_see() {
    use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};

    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_named_library("Open", "Everyone").await;
    let hidden = server.add_named_library("Hidden", "Adult").await;
    let a = server.add_serie("A", None).await;
    let b = server.add_serie("B", None).await;
    let c = server.add_serie("C", None).await;
    let d = server.add_serie("D", Some("Adult")).await;
    server.put_in_library(a, open).await;
    server.put_in_library(b, hidden).await;
    let a1 = server
        .add_chapter(a, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    server.add_chapter(a, 2, &[("0.png", png(1, 1))]).await;
    let b1 = server.add_chapter(b, 1, &[("0.png", png(1, 1))]).await;
    let d1 = server.add_chapter(d, 1, &[("0.png", png(1, 1))]).await;
    let kid_id = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadSelfStats, Permission::ReadServerStats],
        )
        .await;
    server.add_read(a1, kid_id, 1).await;
    server.add_read(b1, kid_id, 0).await;
    server.add_read(d1, kid_id, 0).await;
    server.add_user_rank(kid_id, a, 10).await;
    server.add_user_rank(kid_id, d, 10).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;

    let own: UserStatsDto = server.call(Method::GET, "/api/me/stats", Some(&kid), None).await.json();
    assert_eq!(
        (own.series_total, own.series_completed, own.series_in_progress),
        (3, 1, 1)
    );
    assert_eq!(own.series_remaining(), 1);
    assert_eq!(
        (own.chapters_total, own.chapters_read, own.chapters_remaining()),
        (3, 2, 1)
    );
    assert_eq!(own.reading_time, "00:00:00");
    assert_eq!(own.ranks.len(), 1);
    assert_eq!(own.ranks[0].count, 1);
    assert_eq!(own.ranks[0].rank.value, 10);
    let mut read_chapters: Vec<i64> = own.reads.iter().map(|read| read.chapter_id).collect();
    read_chapters.sort();
    assert_eq!(read_chapters, [a1, b1]);

    let server_stats: ServerStatsDto = server.call(Method::GET, "/api/stats", Some(&kid), None).await.json();
    assert_eq!((server_stats.series, server_stats.chapters), (4, 4));
    assert_eq!(server_stats.series_in_libraries.len(), 2);
    assert_eq!(server_stats.series_in_libraries["Open"], 1);
    assert_eq!(server_stats.series_in_libraries["No library"], 2);
    assert_eq!(server_stats.never_read_serie_ids, [c]);
    assert_eq!((server_stats.users, server_stats.active_users), (3, 3));
    assert_eq!(server_stats.inactive_users(), 0);
    assert!(server_stats.disk_size > 0);
    assert!(server_stats.available_disk_size > 0);

    for uri in ["/api/me/stats", "/api/stats"] {
        let answer = server.call(Method::GET, uri, Some(&nobody), None).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }
    let answer = server.call(Method::GET, "/api/stats", None, None).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

/// An element of an OPDS document, enough to read what the tests look for.
#[derive(Debug, Default)]
struct Xml {
    name: String,
    attributes: Vec<(String, String)>,
    text: String,
    children: Vec<Xml>,
}

impl Xml {
    fn parse(document: &str) -> Xml {
        let body = document
            .strip_prefix("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n")
            .expect("an XML declaration");
        let mut stack = vec![Xml::default()];
        let mut rest = body;
        while !rest.is_empty() {
            if let Some(tag) = rest.strip_prefix("</") {
                let (name, after) = tag.split_once('>').unwrap();
                let finished = stack.pop().unwrap();
                assert_eq!(finished.name, name, "a closing tag that matches");
                stack.last_mut().expect("one root").children.push(finished);
                rest = after;
            } else if let Some(tag) = rest.strip_prefix('<') {
                let (inside, after) = tag.split_once('>').unwrap();
                let (inside, empty) = match inside.strip_suffix('/') {
                    Some(inside) => (inside, true),
                    None => (inside, false),
                };
                let (name, mut attributes) = inside.split_once(' ').unwrap_or((inside, ""));
                let mut element = Xml {
                    name: name.to_owned(),
                    ..Xml::default()
                };
                while let Some((key, after)) = attributes.split_once("=\"") {
                    let (value, after) = after.split_once('"').unwrap();
                    element.attributes.push((key.trim().to_owned(), Self::unescape(value)));
                    attributes = after;
                }
                if empty {
                    stack.last_mut().unwrap().children.push(element);
                } else {
                    stack.push(element);
                }
                rest = after;
            } else {
                let (text, after) = rest
                    .split_once('<')
                    .map_or((rest, ""), |(text, _)| (text, &rest[text.len()..]));
                stack.last_mut().unwrap().text.push_str(&Self::unescape(text));
                rest = after;
            }
        }
        assert_eq!(stack.len(), 1, "every element closed");
        stack.pop().unwrap().children.pop().expect("a root element")
    }

    fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&amp;", "&")
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn all(&self, name: &str) -> Vec<&Xml> {
        self.children.iter().filter(|child| child.name == name).collect()
    }

    fn one(&self, name: &str) -> &Xml {
        self.all(name).first().copied().unwrap_or_else(|| panic!("no {name}"))
    }

    fn link(&self, rel: &str) -> Option<&str> {
        self.all("link")
            .into_iter()
            .find(|link| link.attribute("rel") == Some(rel))
            .and_then(|link| link.attribute("href"))
    }

    fn entries(&self) -> Vec<&Xml> {
        self.all("entry")
    }

    fn titles(&self) -> Vec<&str> {
        self.entries()
            .iter()
            .map(|entry| entry.one("title").text.as_str())
            .collect()
    }
}

const ATOM_NAVIGATION: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
const ATOM_ACQUISITION: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";

fn basic(username: &str, password: &str) -> HeaderMap {
    use base64::Engine;
    let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    headers(&[(header::AUTHORIZATION, &format!("Basic {credentials}"))])
}

impl Server {
    async fn opds(&self, uri: &str, user: &str) -> Answer {
        self.call_with(Method::GET, uri, None, None, basic(user, PASSWORD))
            .await
    }

    /// A feed read as the user, its media type checked.
    async fn feed(&self, uri: &str, user: &str, media_type: &str) -> Xml {
        let answer = self.opds(uri, user).await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "{uri}: {}",
            String::from_utf8_lossy(&answer.body)
        );
        let content_type = answer.headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
        assert_eq!(content_type, format!("{media_type}; charset=utf-8"));
        assert_eq!(answer.headers["x-content-type-options"], "nosniff");
        let xml = Xml::parse(std::str::from_utf8(&answer.body).unwrap());
        assert_eq!(xml.name, "feed");
        xml
    }

    async fn insert_returning_id<F>(&self, insert: F) -> i64
    where
        F: FnOnce(&mut SqliteConnection) -> QueryResult<i64> + Send + 'static,
    {
        self.db.run(move |c| insert(c).map_err(DbError::from)).await.unwrap()
    }

    async fn add_shelf(&self, name: &str, series: &[i64]) -> i64 {
        let name = name.to_owned();
        let series = series.to_vec();
        self.insert_returning_id(move |c| {
            let id = diesel::insert_into(libraries::table)
                .values((libraries::name.eq(name), libraries::creation.eq(chrono::Utc::now())))
                .returning(libraries::id)
                .get_result(c)?;
            diesel::update(series::table.filter(series::id.eq_any(series)))
                .set(series::library_id.eq(id))
                .execute(c)?;
            Ok(id)
        })
        .await
    }

    async fn add_tag(&self, name: &str, series: &[i64]) -> i64 {
        let name = name.to_owned();
        let series = series.to_vec();
        self.insert_returning_id(move |c| {
            let id = diesel::insert_into(tags::table)
                .values((tags::name.eq(name), tags::color_argb.eq(0)))
                .returning(tags::id)
                .get_result(c)?;
            for serie in series {
                diesel::insert_into(serie_tags::table)
                    .values((serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(id)))
                    .execute(c)?;
            }
            Ok(id)
        })
        .await
    }

    /// A person with a credit on each serie in the role, named by the role's name.
    async fn add_credit(&self, last_name: &str, pseudonym: &str, role: &str, series: &[i64]) -> (i64, i64) {
        let (last_name, pseudonym, role) = (last_name.to_owned(), pseudonym.to_owned(), role.to_owned());
        let series = series.to_vec();
        let person = self
            .insert_returning_id(move |c| {
                diesel::insert_into(persons::table)
                    .values((
                        persons::first_name.eq("Ada"),
                        persons::last_name.eq(last_name),
                        persons::pseudonym.eq(pseudonym),
                        persons::description.eq(""),
                    ))
                    .returning(persons::id)
                    .get_result(c)
            })
            .await;
        let role_id = self
            .insert_returning_id(move |c| {
                person_roles::table
                    .filter(person_roles::name.eq(role))
                    .select(person_roles::id)
                    .first(c)
            })
            .await;
        self.insert_returning_id(move |c| {
            for serie in series {
                diesel::insert_into(serie_persons::table)
                    .values((
                        serie_persons::serie_id.eq(serie),
                        serie_persons::person_id.eq(person),
                        serie_persons::person_role_id.eq(role_id),
                    ))
                    .execute(c)?;
            }
            Ok(0)
        })
        .await;
        (role_id, person)
    }

    async fn describe(&self, serie: i64, description: &str, modified_days_ago: i64) {
        let description = description.to_owned();
        self.insert_returning_id(move |c| {
            diesel::update(series::table.find(serie))
                .set((
                    series::description.eq(description),
                    series::last_modification.eq(chrono::Utc::now() - chrono::Duration::days(modified_days_ago)),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
    }

    /// A user who may read everything the catalog shows.
    async fn add_reader(&self, name: &str, rating: &str) {
        self.add_user(
            name,
            PASSWORD,
            rating,
            &[
                Permission::ReadSeries,
                Permission::ReadChapters,
                Permission::ReadLibraries,
                Permission::ReadTags,
                Permission::ReadPersons,
                Permission::ReadAgeRatings,
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn the_catalog_is_signed_in_by_basic_authentication() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;

    let none = server.call(Method::GET, "/opds/v1.2/catalog", None, None).await;
    none.assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    assert_eq!(
        none.headers[header::WWW_AUTHENTICATE],
        "Basic realm=\"Manax\", charset=\"UTF-8\""
    );
    for credentials in [basic("owner", "wrong"), basic("nobody", PASSWORD), basic("owner", "")] {
        let answer = server
            .call_with(Method::GET, "/opds/v1.2/catalog", None, None, credentials)
            .await;
        answer.assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
        assert!(answer.headers.contains_key(header::WWW_AUTHENTICATE));
    }

    let catalog = server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    assert_eq!(
        catalog.titles(),
        [
            "Recently updated",
            "All series",
            "Libraries",
            "Tags",
            "People",
            "Age ratings"
        ]
    );
    assert_eq!(catalog.link("self"), Some("/opds/v1.2/catalog"));
    assert_eq!(catalog.link("start"), Some("/opds/v1.2/catalog"));
    let searches: Vec<&str> = catalog
        .all("link")
        .into_iter()
        .filter(|link| link.attribute("rel") == Some("search"))
        .filter_map(|link| link.attribute("href"))
        .collect();
    assert_eq!(
        searches,
        ["/opds/v1.2/opensearch.xml", "/opds/v1.2/search?q={searchTerms}"]
    );
    assert_eq!(catalog.one("author").one("name").text, "Manax");

    // A token works as well, and Basic opens nothing outside the catalog.
    let by_token = server
        .call(Method::GET, "/opds/v1.2/catalog", Some(&owner.access_token), None)
        .await;
    assert_eq!(by_token.status, StatusCode::OK);
    server
        .call_with(Method::GET, "/api/series", None, None, basic("owner", PASSWORD))
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::TokenRequired);

    // The catalog only lists what the user may read.
    server
        .add_user("narrow", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let narrow = server.feed("/opds/v1.2/catalog", "narrow", ATOM_NAVIGATION).await;
    assert_eq!(narrow.titles(), ["Recently updated", "All series"]);
}

#[tokio::test]
async fn basic_sign_in_is_recorded_and_locked_out_like_a_login() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let kinds = |server: &Server| {
        let db = server.db.clone();
        async move {
            db.run(|c| {
                login_attempts::table
                    .order(login_attempts::id)
                    .select((login_attempts::kind, login_attempts::username, login_attempts::success))
                    .load::<(String, String, bool)>(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
        }
    };

    // Remembered: the second request does not check the password again.
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    let attempts = kinds(&server).await;
    assert_eq!(attempts.len(), 2, "the claim, then one sign-in: {attempts:?}");
    assert_eq!(attempts[1], ("Login".to_owned(), "owner".to_owned(), true));

    for _ in 0..6 {
        server
            .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", "wrong"))
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    }
    let locked = server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", "wrong"))
        .await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    assert!(locked.headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn a_changed_password_ends_the_remembered_sign_in() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;

    let new = "Another-horse-2";
    server
        .call(
            Method::PUT,
            "/api/me/password",
            Some(&owner.access_token),
            Some(json!({ "currentPassword": PASSWORD, "newPassword": new })),
        )
        .await
        .json::<Value>();
    server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", PASSWORD))
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    let answer = server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", new))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn the_open_search_description_points_to_the_search() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let answer = server.opds("/opds/v1.2/opensearch.xml", "owner").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.headers[header::CONTENT_TYPE],
        "application/opensearchdescription+xml; charset=utf-8"
    );
    let description = Xml::parse(std::str::from_utf8(&answer.body).unwrap());
    assert_eq!(description.name, "OpenSearchDescription");
    assert_eq!(
        description.one("Url").attribute("template"),
        Some("/opds/v1.2/search?q={searchTerms}")
    );
}

#[tokio::test]
async fn series_are_listed_by_title_and_paged() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let lower = server.add_serie("aardvark", None).await;
    server.describe(lower, "About <b>aardvarks</b> & \u{1}friends", 0).await;
    server.add_serie("Zebra", None).await;
    server.add_serie("Mole", None).await;

    let all = server.feed("/opds/v1.2/series", "owner", ATOM_ACQUISITION).await;
    assert_eq!(all.titles(), ["aardvark", "Mole", "Zebra"]);
    assert_eq!(all.one("title").text, "All series");
    let first = all.entries()[0];
    assert_eq!(
        first.link("subsection"),
        Some(format!("/opds/v1.2/series/{lower}").as_str())
    );
    assert_eq!(
        first.link("http://opds-spec.org/image/thumbnail"),
        Some(format!("/opds/v1.2/series/{lower}/poster").as_str())
    );
    // What was typed is text, and what XML cannot hold is dropped.
    assert_eq!(first.one("summary").text, "About <b>aardvarks</b> & friends");
    assert_eq!(all.link("next"), None);
    assert_eq!(all.link("previous"), None);

    for number in 0..55 {
        server.add_serie(&format!("Extra {number:03}"), None).await;
    }
    let page_one = server.feed("/opds/v1.2/series", "owner", ATOM_ACQUISITION).await;
    assert_eq!(page_one.entries().len(), 50);
    assert_eq!(page_one.link("next"), Some("/opds/v1.2/series?page=2"));
    assert_eq!(page_one.link("self"), Some("/opds/v1.2/series?page=1"));
    let page_two = server.feed("/opds/v1.2/series?page=2", "owner", ATOM_ACQUISITION).await;
    assert_eq!(page_two.entries().len(), 8);
    assert_eq!(page_two.link("next"), None);
    assert_eq!(page_two.link("previous"), Some("/opds/v1.2/series?page=1"));
    assert_eq!(page_two.link("first"), Some("/opds/v1.2/series?page=1"));
    let absurd = server
        .feed("/opds/v1.2/series?page=2147483647", "owner", ATOM_ACQUISITION)
        .await;
    assert!(absurd.entries().is_empty());
    assert_eq!(
        server.opds("/opds/v1.2/series?page=abc", "owner").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn series_sort_by_what_the_reader_asks() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let old = server.add_serie("Old", None).await;
    let new = server.add_serie("New", None).await;
    let many = server.add_serie("Many", None).await;
    server.describe(old, "", 30).await;
    server.describe(new, "", 0).await;
    server.describe(many, "", 10).await;
    server.add_chapter(many, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(many, 2, &[("0.png", png(1, 1))]).await;
    server.add_chapter(new, 1, &[("0.png", png(1, 1))]).await;

    let recent = server
        .feed("/opds/v1.2/series?sort=recent", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(recent.titles(), ["New", "Many", "Old"]);
    assert_eq!(recent.one("title").text, "Recently updated");
    assert_eq!(
        recent.link("self"),
        Some("/opds/v1.2/series?page=1&sort=updated&order=desc")
    );
    let oldest = server
        .feed("/opds/v1.2/series?sort=updated&order=asc", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(oldest.titles(), ["Old", "Many", "New"]);
    let by_chapters = server
        .feed("/opds/v1.2/series?sort=chapters&order=desc", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(by_chapters.titles(), ["Many", "New", "Old"]);
    let by_title = server
        .feed("/opds/v1.2/series?sort=nonsense", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(by_title.titles(), ["Many", "New", "Old"]);
    assert_eq!(by_title.link("self"), Some("/opds/v1.2/series?page=1"));
}

#[tokio::test]
async fn search_and_filters_narrow_the_series_and_keep_to_the_next_pages() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let one = server.add_serie("Dragon Quest", None).await;
    let two = server.add_serie("Slime", None).await;
    let three = server.add_serie("100% Dragon", None).await;
    server.describe(two, "A slime meets a dragon", 0).await;
    server.add_chapter(one, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(one, 2, &[("0.png", png(1, 1))]).await;
    let library = server.add_shelf("Shelf", &[one, two]).await;
    let tag = server.add_tag("Fantasy", &[one, three]).await;
    let (author, ada) = server.add_credit("Lovelace", "", "author", &[one]).await;
    let (artist, _) = server.add_credit("Byron", "Lord", "artist", &[one, two]).await;

    let found = server
        .feed("/opds/v1.2/search?q=dragon", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(found.titles(), ["100% Dragon", "Dragon Quest", "Slime"]);
    assert_eq!(found.one("title").text, "Search: dragon");
    assert_eq!(found.link("self"), Some("/opds/v1.2/search?page=1&q=dragon"));
    // Wildcards are text.
    let literal = server
        .feed("/opds/v1.2/search?q=100%25", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(literal.titles(), ["100% Dragon"]);
    let plus = server
        .feed("/opds/v1.2/search?q=Dragon+Quest", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(plus.titles(), ["Dragon Quest"]);

    let by_library = server
        .feed(
            &format!("/opds/v1.2/series?library={library}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_library.titles(), ["Dragon Quest", "Slime"]);
    assert_eq!(by_library.one("title").text, "Filtered series");
    let by_tag = server
        .feed(
            &format!("/opds/v1.2/series?tag={tag}&excludeLibrary={library}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_tag.titles(), ["100% Dragon"]);
    let by_credit = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{ada}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_credit.titles(), ["Dragon Quest"]);
    // A person asked in a role they do not have there is not enough.
    let wrong_role = server
        .feed(
            &format!("/opds/v1.2/series?person={artist}:{ada}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert!(wrong_role.entries().is_empty());
    let excluded = server
        .feed(
            &format!("/opds/v1.2/series?excludePerson={artist}:{}", ada + 1),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(excluded.titles(), ["100% Dragon"]);
    let two_roles = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{ada}&person={artist}:{}", ada + 1),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(two_roles.titles(), ["Dragon Quest"]);

    let chapters = server
        .feed("/opds/v1.2/series?minChapters=2", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(chapters.titles(), ["Dragon Quest"]);
    let unread = server
        .feed("/opds/v1.2/series?read=Unread&maxChapters=0", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(unread.titles(), ["100% Dragon", "Slime"]);
    let ongoing = server
        .feed(
            "/opds/v1.2/series?status=ongoing&excludeStatus=Completed",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(ongoing.entries().len(), 3);

    for uri in [
        "/opds/v1.2/series?library=abc",
        "/opds/v1.2/series?person=1",
        "/opds/v1.2/series?person=1:x",
        "/opds/v1.2/series?status=Nope",
        &format!("/opds/v1.2/search?q={}", "a".repeat(201)),
        &format!("/opds/v1.2/series?{}", "tag=1&".repeat(101)),
    ] {
        server
            .opds(uri, "owner")
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    }
}

#[tokio::test]
async fn a_filter_is_kept_by_the_links_to_the_next_page() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    for number in 0..51 {
        server.add_serie(&format!("Match {number:02}"), None).await;
    }
    let page = server
        .feed(
            "/opds/v1.2/search?q=a%26b+c%3Dd&status=Ongoing",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(
        page.link("self"),
        Some("/opds/v1.2/search?page=1&q=a%26b%20c%3Dd&status=Ongoing")
    );
    let page = server
        .feed(
            "/opds/v1.2/series?q=Match&status=ongoing&sort=title&order=desc",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(page.titles()[0], "Match 50");
    assert_eq!(
        page.link("next"),
        Some("/opds/v1.2/series?page=2&sort=title&order=desc&q=Match&status=Ongoing")
    );
    let second = server.opds(page.link("next").unwrap(), "owner").await;
    assert_eq!(second.status, StatusCode::OK);
}

#[tokio::test]
async fn a_serie_feed_lists_its_chapters_with_the_ways_to_read_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Dragon", None).await;
    server.describe(serie, "Fire & ice", 0).await;
    let second = server.add_chapter(serie, 2, &[("0.png", png(1, 1))]).await;
    let first = server
        .add_chapter(
            serie,
            1,
            &[("0.png", png(1, 1)), ("1.png", png(1, 1)), ("2.png", png(1, 1))],
        )
        .await;
    server.add_tag("Fantasy", &[serie]).await;
    server.add_credit("Lovelace", "", "author", &[serie]).await;
    server.add_credit("Byron", "Lord", "artist", &[serie]).await;
    server
        .insert_returning_id(move |c| {
            diesel::update(chapters::table.find(second))
                .set(chapters::title.eq("The sequel <2>"))
                .execute(c)?;
            Ok(0)
        })
        .await;

    let feed = server
        .feed(&format!("/opds/v1.2/series/{serie}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(feed.one("title").text, "Dragon");
    assert_eq!(feed.one("subtitle").text, "Fire & ice");
    assert_eq!(feed.link("up"), Some("/opds/v1.2/series"));
    assert_eq!(feed.titles(), ["Chapter 1", "Chapter 2: The sequel <2>"]);
    let entry = feed.entries()[0];
    assert_eq!(entry.one("id").text, format!("urn:manax:chapter:{first}"));
    assert_eq!(
        entry.link("http://opds-spec.org/acquisition"),
        Some(format!("/opds/v1.2/chapters/{first}/archive").as_str())
    );
    let stream = entry
        .all("link")
        .into_iter()
        .find(|link| link.attribute("rel") == Some("http://vaemendis.net/opds-pse/stream"))
        .unwrap();
    assert_eq!(
        stream.attribute("href"),
        Some(format!("/opds/v1.2/chapters/{first}/pages/{{pageNumber}}").as_str())
    );
    assert_eq!(stream.attribute("pse:count"), Some("3"));
    assert_eq!(entry.one("manax:number").text, "1");
    assert!(!entry.one("published").text.is_empty());

    let authors: Vec<(String, String)> = feed
        .all("author")
        .iter()
        .map(|author| (author.one("name").text.clone(), author.one("manax:role").text.clone()))
        .collect();
    assert_eq!(
        authors,
        [
            ("Ada Lovelace".to_owned(), "author".to_owned()),
            ("Lord".to_owned(), "artist".to_owned())
        ]
    );
    let categories: Vec<(&str, Option<&str>)> = feed
        .all("category")
        .iter()
        .map(|category| (category.attribute("term").unwrap(), category.attribute("scheme")))
        .collect();
    assert_eq!(categories, [("Fantasy", None), ("Ongoing", Some("urn:manax:status"))]);

    // A chapter has a feed of its own.
    let chapter = server
        .feed(&format!("/opds/v1.2/chapters/{first}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(chapter.one("title").text, "Chapter 1");
    assert_eq!(chapter.link("up"), Some(format!("/opds/v1.2/series/{serie}").as_str()));
    assert_eq!(chapter.entries().len(), 1);

    server
        .opds("/opds/v1.2/series/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .opds("/opds/v1.2/chapters/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
}

#[tokio::test]
async fn the_chapters_of_a_long_serie_are_paged() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Long", None).await;
    for number in 1..=51 {
        server.add_chapter(serie, number, &[("0.png", png(1, 1))]).await;
    }
    let first = server
        .feed(&format!("/opds/v1.2/series/{serie}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(first.entries().len(), 50);
    assert_eq!(
        first.link("next"),
        Some(format!("/opds/v1.2/series/{serie}?page=2").as_str())
    );
    let second = server
        .feed(&format!("/opds/v1.2/series/{serie}?page=2"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(second.titles(), ["Chapter 51"]);
    assert_eq!(second.link("next"), None);
}

#[tokio::test]
async fn the_navigation_feeds_list_what_the_user_may_see() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let shelf = server.add_shelf("shelf", &[open]).await;
    let attic = server.add_shelf("Attic", &[adult]).await;
    let adult_rating = server.rating("Adult").await;
    server
        .insert_returning_id(move |c| {
            diesel::update(libraries::table.find(attic))
                .set(libraries::age_rating_id.eq(adult_rating))
                .execute(c)?;
            Ok(0)
        })
        .await;
    server.add_tag("zeta", &[open]).await;
    server.add_tag("Alpha", &[open]).await;
    let (role, person) = server.add_credit("Lovelace", "", "author", &[open]).await;
    server.add_credit("Hidden", "", "writer", &[adult]).await;
    server.add_reader("kid", "Everyone").await;

    let libraries = server.feed("/opds/v1.2/libraries", "owner", ATOM_NAVIGATION).await;
    assert_eq!(libraries.titles(), ["Attic", "shelf"]);
    assert_eq!(libraries.link("up"), Some("/opds/v1.2/catalog"));
    let kid = server.feed("/opds/v1.2/libraries", "kid", ATOM_NAVIGATION).await;
    assert_eq!(kid.titles(), ["shelf"]);
    let shelf_series = server
        .feed(&format!("/opds/v1.2/libraries/{shelf}"), "kid", ATOM_ACQUISITION)
        .await;
    assert_eq!(shelf_series.titles(), ["Open"]);
    assert_eq!(shelf_series.link("up"), Some("/opds/v1.2/libraries"));
    assert_eq!(
        shelf_series.link("self"),
        Some(format!("/opds/v1.2/libraries/{shelf}?page=1").as_str())
    );
    server
        .opds("/opds/v1.2/libraries/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);

    let tags = server.feed("/opds/v1.2/tags", "owner", ATOM_NAVIGATION).await;
    assert_eq!(tags.titles(), ["Alpha", "zeta"]);

    let people = server.feed("/opds/v1.2/persons", "owner", ATOM_NAVIGATION).await;
    assert_eq!(people.titles(), ["Ada Lovelace", "Ada Hidden"]);
    let people = server.feed("/opds/v1.2/persons", "kid", ATOM_NAVIGATION).await;
    assert_eq!(people.titles(), ["Ada Lovelace"]);
    let entry = people.entries()[0];
    assert_eq!(entry.one("manax:role").text, "author");
    assert_eq!(
        entry.link("subsection"),
        Some(format!("/opds/v1.2/series?person={role}:{person}").as_str())
    );

    let ratings = server.feed("/opds/v1.2/age-ratings", "kid", ATOM_NAVIGATION).await;
    assert_eq!(ratings.titles()[0], "Everyone");
    assert!(
        ratings.entries()[0]
            .link("subsection")
            .unwrap()
            .starts_with("/opds/v1.2/series?ageRating=")
    );
}

#[tokio::test]
async fn the_catalog_hides_what_the_age_rating_of_the_user_hides() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden_chapter = server.add_chapter(adult, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(open, 1, &[("0.png", png(1, 1))]).await;
    server.add_reader("kid", "Everyone").await;

    let list = server.feed("/opds/v1.2/series", "kid", ATOM_ACQUISITION).await;
    assert_eq!(list.titles(), ["Open"]);
    let found = server.feed("/opds/v1.2/search?q=Adult", "kid", ATOM_ACQUISITION).await;
    assert!(found.entries().is_empty());
    for uri in [
        format!("/opds/v1.2/series/{adult}"),
        format!("/opds/v1.2/series/{adult}/poster"),
    ] {
        server
            .opds(&uri, "kid")
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    for uri in [
        format!("/opds/v1.2/chapters/{hidden_chapter}"),
        format!("/opds/v1.2/chapters/{hidden_chapter}/archive"),
        format!("/opds/v1.2/chapters/{hidden_chapter}/pages/0"),
    ] {
        server
            .opds(&uri, "kid")
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    }
}

#[tokio::test]
async fn every_part_of_the_catalog_needs_its_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    server.add_user("none", PASSWORD, "Adult", &[]).await;
    server
        .add_user("series", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;

    let needing_series = [
        "/opds/v1.2/catalog",
        "/opds/v1.2/opensearch.xml",
        "/opds/v1.2/series",
        "/opds/v1.2/search",
        "/opds/v1.2/libraries",
        &format!("/opds/v1.2/series/{serie}"),
        &format!("/opds/v1.2/series/{serie}/poster"),
        &format!("/opds/v1.2/chapters/{chapter}"),
        &format!("/opds/v1.2/chapters/{chapter}/archive"),
        &format!("/opds/v1.2/chapters/{chapter}/pages/0"),
    ];
    for uri in needing_series {
        let answer = server.opds(uri, "none").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
    }
    // Reading the series is not enough for what lists the libraries, tags, persons, ratings or chapters.
    for uri in [
        "/opds/v1.2/libraries",
        "/opds/v1.2/tags",
        "/opds/v1.2/persons",
        "/opds/v1.2/age-ratings",
        &format!("/opds/v1.2/series/{serie}"),
        &format!("/opds/v1.2/chapters/{chapter}"),
        &format!("/opds/v1.2/chapters/{chapter}/archive"),
        &format!("/opds/v1.2/chapters/{chapter}/pages/0"),
    ] {
        let answer = server.opds(uri, "series").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(server.opds("/opds/v1.2/series", "series").await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_files_are_served_to_the_readers_of_the_catalog() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("A/B: \"Dragon\" é", None).await;
    let chapter = server
        .add_chapter(serie, 7, &[("2.png", png(2, 2)), ("1.png", png(1, 1))])
        .await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::write(folder.join("poster"), png(20, 30)).unwrap();

    let poster = server.opds(&format!("/opds/v1.2/series/{serie}/poster"), "owner").await;
    assert_eq!(poster.status, StatusCode::OK);
    assert_eq!(poster.headers[header::CONTENT_TYPE], "image/png");
    let archive = server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/archive"), "owner")
        .await;
    assert_eq!(archive.status, StatusCode::OK);
    assert_eq!(archive.headers[header::CONTENT_TYPE], "application/x-cbz");
    let disposition = archive.headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"A_B_ _Dragon_ _ - 7.cbz\""),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("filename*=UTF-8''A_B_%20_Dragon_%20%C3%A9%20-%207.cbz"),
        "{disposition}"
    );
    assert_eq!(
        archive.body.as_ref(),
        std::fs::read(folder.join("7.cbz")).unwrap().as_slice()
    );

    let page = server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/pages/0"), "owner")
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.as_ref(), png(1, 1).as_slice());
    server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/pages/2"), "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PageDoesNotExist);
}

fn source_plugin(key: &str) -> Value {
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
async fn source_plugins_start_bundled_and_are_added_replaced_and_deleted() {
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
    let keys: Vec<String> = list().await.into_iter().map(|plugin| plugin.definition.key).collect();
    assert_eq!(keys, ["anilist", "mangadex", "mangaupdates"]);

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
        .call(Method::PUT, &path, token, Some(source_plugin("anilist")))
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
    assert_eq!(list().await.len(), 3);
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

#[tokio::test]
async fn turning_off_persons_hides_them_and_the_credits_of_series() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let author = server.role(token, "author").await;
    let person = server.create_person(token, "One").await;
    let credited = server.add_serie("Credited", None).await;
    let other = server.add_serie("Other", None).await;
    server.credit(credited, person, author).await;
    server.add_reader("reader", "Adult").await;
    server.set_feature(token, FeatureType::Persons, false).await;

    for (method, uri, body) in [
        (Method::GET, "/api/persons".to_owned(), None),
        (
            Method::POST,
            "/api/persons".to_owned(),
            Some(json!({ "pseudonym": "Two" })),
        ),
        (Method::GET, format!("/api/persons/{person}/poster"), None),
        (Method::DELETE, format!("/api/persons/{person}"), None),
        (Method::GET, "/api/person-roles".to_owned(), None),
        (Method::DELETE, format!("/api/person-roles/{author}"), None),
    ] {
        server
            .call(method, &uri, Some(token), body)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    }
    upload(
        &server,
        &format!("/api/persons/{person}/poster"),
        token,
        &picture(40, 60, ImageFormat::Webp),
        false,
    )
    .await
    .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);

    // The credits are neither shown, searched nor changed, and come back with the feature.
    assert!(server.serie(token, credited).await.persons.is_empty());
    assert_eq!(
        server.search(token, json!({ "includedPersons": [person] })).await,
        [credited, other]
    );
    assert_eq!(
        server.set_credits(token, credited, json!([])).await.status,
        StatusCode::OK
    );
    server
        .feed("/opds/v1.2/catalog", "reader", ATOM_NAVIGATION)
        .await
        .titles()
        .iter()
        .for_each(|title| assert_ne!(*title, "People"));
    assert_eq!(
        server.opds("/opds/v1.2/persons", "reader").await.status,
        StatusCode::FORBIDDEN
    );
    let feed = server
        .feed(&format!("/opds/v1.2/series/{credited}"), "reader", ATOM_ACQUISITION)
        .await;
    assert!(
        feed.all("author")
            .iter()
            .all(|author| author.all("manax:role").is_empty())
    );
    let filtered = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{person}"),
            "reader",
            ATOM_ACQUISITION,
        )
        .await;
    // Renamed by the update above.
    assert_eq!(filtered.titles(), ["Other", "Serie"]);

    server.set_feature(token, FeatureType::Persons, true).await;
    assert_eq!(server.serie(token, credited).await.persons, [credit(person, author)]);
}

#[tokio::test]
async fn volumes_categories_banners_and_source_plugins_need_their_feature() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let token = token.as_str();
    let serie = server.add_serie("Serie", None).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    assert_eq!(
        server.create_volume(token, serie, (1, 10), "Vol. 1").await.status,
        StatusCode::CREATED
    );
    let image = picture(40, 60, ImageFormat::Webp);
    let banner = format!("/api/series/{serie}/banner");
    assert_eq!(
        upload(&server, &banner, token, &image, false).await.status,
        StatusCode::CREATED
    );
    for feature in [
        FeatureType::Volumes,
        FeatureType::UserCategories,
        FeatureType::Banners,
        FeatureType::SourcePlugins,
    ] {
        server.set_feature(token, feature, false).await;
    }

    for (method, uri, body) in [
        (Method::GET, format!("/api/series/{serie}/volumes"), None),
        (
            Method::POST,
            "/api/volumes".to_owned(),
            Some(json!({ "serieId": serie, "startIndex": 11, "endIndex": 20, "title": "Vol. 2" })),
        ),
        (Method::GET, "/api/me/categories".to_owned(), None),
        (
            Method::POST,
            "/api/me/categories".to_owned(),
            Some(json!({ "name": "Later" })),
        ),
        (Method::GET, banner.clone(), None),
        (Method::GET, "/api/source-plugins".to_owned(), None),
    ] {
        let answer = server.call(method, &uri, Some(token), body).await;
        assert_eq!(
            (
                answer.status,
                ErrorCode::parse_body(std::str::from_utf8(&answer.body).unwrap())
            ),
            (StatusCode::FORBIDDEN, Some(ErrorCode::FeatureDisabled)),
            "{uri}"
        );
    }
    upload(&server, &banner, token, &image, false)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    // Posters are no banners.
    assert_eq!(
        upload(&server, &format!("/api/series/{serie}/poster"), token, &image, false)
            .await
            .status,
        StatusCode::CREATED
    );

    // What was stored is kept.
    server.set_feature(token, FeatureType::Volumes, true).await;
    server.set_feature(token, FeatureType::Banners, true).await;
    assert_eq!(server.volumes(token, serie).await.len(), 1);
    assert_eq!(
        server.call(Method::GET, &banner, Some(token), None).await.status,
        StatusCode::OK
    );
}
