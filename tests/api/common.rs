use axum::Router;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use http_body_util::BodyExt;
use manax_library::ErrorCode;
use manax_library::api::ManaxApi;
use manax_library::dto::feature::Feature;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserLoginResultDto;
use manax_server::AppState;
use manax_server::address::Network;
use manax_server::auth::password;
use manax_server::config::Config;
use manax_server::db::Database;
use manax_server::db::DbError;
use manax_server::features::Features;
use manax_server::hub::Hub;
use manax_server::rate_limit::RateLimiter;
use manax_server::router;
use manax_server::routes::openapi::ApiDoc;
use manax_server::schema::age_ratings;
use manax_server::schema::chapters;
use manax_server::schema::save_points;
use manax_server::schema::series;
use manax_server::schema::user_permissions;
use manax_server::schema::users;
use manax_server::server;
use manax_server::server::Limits;
use manax_server::settings::Settings;
use manax_server::storage::SerieFolders;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;
use utoipa::OpenApi;

/// Meets the rule for a new password, as a claim needs.
pub(crate) const PASSWORD: &str = "Correct-horse-1";

/// The stored hash of a test user's password, computed once for each password: hashing is slow on purpose, and most
/// tests add users with the same few. Signing in still checks the password for real.
fn stored_hash(password: &str) -> String {
    static HASHES: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
    let mut hashes = HASHES.lock().unwrap();
    hashes
        .entry(password.to_owned())
        .or_insert_with(|| password::hash(password))
        .clone()
}

pub(crate) struct Server {
    pub(crate) app: Router,
    pub(crate) state: AppState,
    pub(crate) hub: Hub,
    pub(crate) folders: SerieFolders,
    pub(crate) db: Database,
    pub(crate) save_point: PathBuf,
    pub(crate) save_point_id: i64,
    pub(crate) dir: TempDir,
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Answer {
    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        assert!(
            self.status.is_success(),
            "{}: {}",
            self.status,
            String::from_utf8_lossy(&self.body)
        );
        serde_json::from_slice(&self.body).unwrap()
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// A header's value, empty when there is none.
    pub(crate) fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default()
    }

    pub(crate) fn assert_refused(&self, status: StatusCode, code: ErrorCode) {
        assert_eq!(self.status, status, "{}", String::from_utf8_lossy(&self.body));
        assert_eq!(
            ErrorCode::parse_body(std::str::from_utf8(&self.body).unwrap()),
            Some(code)
        );
    }
}

/// How a test server differs from the default one.
pub(crate) struct Setup {
    pub(crate) peer: SocketAddr,
    pub(crate) trusted_proxies: Vec<Network>,
    pub(crate) pages: Option<RateLimiter>,
    pub(crate) development: bool,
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
    pub(crate) async fn start() -> Self {
        Self::start_with(Setup::default()).await
    }

    pub(crate) async fn start_with(setup: Setup) -> Self {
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
        let limits = Settings::load(&config.data_dir).unwrap();
        let settings = settings_of(&config);
        let mut state = AppState::new(db.clone(), config.clone(), settings, limits, features_of(&config));
        if let Some(pages) = setup.pages {
            state.pages = Arc::new(pages);
        }
        let hub = state.hub.clone();
        let folders = state.serie_folders.clone();
        let app = router(state.clone()).layer(MockConnectInfo(setup.peer));
        Self {
            app,
            state,
            hub,
            folders,
            db,
            save_point,
            save_point_id,
            dir,
        }
    }

    pub(crate) async fn call(&self, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Answer {
        self.call_with(method, uri, token, body, HeaderMap::new()).await
    }

    pub(crate) async fn call_with(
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

    pub(crate) async fn send(&self, request: Request<Body>) -> Answer {
        let (method, path) = (request.method().clone(), request.uri().path().to_owned());
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        assert_documented(&method, &path, status);
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer { status, headers, body }
    }

    pub(crate) async fn login(&self, username: &str, password: &str) -> Answer {
        self.call(
            Method::POST,
            "/api/auth/login",
            None,
            Some(json!({ "username": username, "password": password })),
        )
        .await
    }

    pub(crate) async fn sign_in(&self, username: &str, password: &str) -> UserLoginResultDto {
        self.login(username, password).await.json()
    }

    /// The library's client, signed in, on a served router.
    pub(crate) async fn client(&self, username: &str, password: &str) -> ManaxApi {
        let api = ManaxApi::new(&self.listen().await.to_string()).unwrap();
        api.login(username, password).await.unwrap();
        api
    }

    /// Serves the router on a loopback port, for the clients that need a real connection.
    pub(crate) async fn listen(&self) -> SocketAddr {
        self.listen_with(Limits::default()).await
    }

    pub(crate) async fn listen_with(&self, limits: Limits) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = server::serve(listener, self.app.clone(), limits, Vec::new(), std::future::pending());
        tokio::spawn(serving);
        address
    }

    pub(crate) async fn rating(&self, name: &str) -> i64 {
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

    pub(crate) async fn add_user(
        &self,
        username: &str,
        password: &str,
        rating: &str,
        permissions: &[Permission],
    ) -> i64 {
        let rating = self.rating(rating).await;
        let hash = stored_hash(password);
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

    pub(crate) async fn add_serie(&self, title: &str, rating: Option<&str>) -> i64 {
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
    pub(crate) async fn add_chapter(&self, serie_id: i64, number: i64, pages: &[(&str, Vec<u8>)]) -> i64 {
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

/// A success of the API or the OPDS catalog has a status its document gives.
fn assert_documented(method: &Method, path: &str, status: StatusCode) {
    static DOCUMENT: LazyLock<Value> = LazyLock::new(|| serde_json::to_value(ApiDoc::openapi()).unwrap());
    // A preflight is answered before the routes.
    if method == Method::OPTIONS || !status.is_success() || !(path.starts_with("/api/") || path.starts_with("/opds/")) {
        return;
    }
    let is_parameter = |segment: &str| segment.starts_with('{');
    let matches = |template: &str| {
        template.split('/').count() == path.split('/').count()
            && template
                .split('/')
                .zip(path.split('/'))
                .all(|(expected, given)| is_parameter(expected) || expected == given)
    };
    // `/api/series/lookup` is not `/api/series/{id}`.
    let (template, item) = DOCUMENT["paths"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(template, _)| matches(template))
        .min_by_key(|(template, _)| template.split('/').filter(|segment| is_parameter(segment)).count())
        .unwrap_or_else(|| panic!("{path} is not documented"));
    let responses = &item[method.as_str().to_lowercase()]["responses"];
    assert!(
        responses[status.as_str()].is_object(),
        "{method} {template} answered {status}, documented as {responses}"
    );
}

pub(crate) fn settings_of(config: &Config) -> Settings {
    Settings::load(&config.data_dir).unwrap()
}

/// Age rating, persons, volumes, user categories, banners and source plugins on, the rest off.
pub(crate) fn features_of(config: &Config) -> Features {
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
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

/// The host a browser of the tests says it reached the server by.
pub(crate) const WEB_HOST: &str = "manax.test";

/// A browser of the web UI: keeps the session cookie the server sets and sends it back, with the `Host` and `Origin`
/// a page of the server sends.
pub(crate) struct Browser<'a> {
    pub(crate) server: &'a Server,
    pub(crate) cookie: std::sync::Mutex<Option<String>>,
    /// Sent with every request: the language, for one.
    pub(crate) headers: Vec<(&'static str, &'static str)>,
}

impl<'a> Browser<'a> {
    pub(crate) fn new(server: &'a Server) -> Self {
        Self {
            server,
            cookie: std::sync::Mutex::new(None),
            headers: Vec::new(),
        }
    }

    pub(crate) fn with(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    pub(crate) fn cookie(&self) -> Option<String> {
        self.cookie.lock().unwrap().clone()
    }

    pub(crate) fn set_cookie(&self, token: Option<&str>) {
        *self.cookie.lock().unwrap() = token.map(str::to_owned);
    }

    pub(crate) async fn get(&self, path: &str) -> Answer {
        self.request(Method::GET, path, &[], None).await
    }

    pub(crate) async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> Answer {
        self.request(Method::GET, path, headers, None).await
    }

    /// A form post from a page of the server.
    pub(crate) async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Answer {
        let origin = format!("http://{WEB_HOST}");
        self.post_with(path, fields, &[("origin", origin.as_str())]).await
    }

    pub(crate) async fn post_with(&self, path: &str, fields: &[(&str, &str)], headers: &[(&str, &str)]) -> Answer {
        let body = fields
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        self.request(Method::POST, path, headers, Some(body)).await
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        form: Option<String>,
    ) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
            request = request.header(header::HOST, WEB_HOST);
        }
        if let Some(cookie) = self.cookie() {
            request = request.header(header::COOKIE, format!("manax_web_session={cookie}"));
        }
        for (name, value) in self.headers.iter().copied().chain(headers.iter().copied()) {
            request = request.header(name, value);
        }
        let request = match form {
            Some(form) => request
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form)),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let answer = self.server.send(request).await;
        for value in answer.headers.get_all(header::SET_COOKIE) {
            let pair = value.to_str().unwrap().split(';').next().unwrap();
            if let Some(token) = pair.strip_prefix("manax_web_session=") {
                self.set_cookie((!token.is_empty()).then_some(token));
            }
        }
        answer
    }

    /// Signs in through the form.
    pub(crate) async fn sign_in(&self, username: &str, password: &str) -> Answer {
        self.post("/web/login", &[("username", username), ("password", password)])
            .await
    }
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

impl Server {
    /// A server whose web UI is on, with an owner and a reader (both with the password `PASSWORD`).
    pub(crate) async fn with_web() -> Self {
        let server = Self::start().await;
        server.sign_in("owner", PASSWORD).await;
        server
            .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
            .await;
        server.set_web(true);
        server
    }

    pub(crate) fn set_web(&self, on: bool) {
        self.state
            .features
            .set(&[Feature {
                key: FeatureType::WebUi,
                value: on,
            }])
            .unwrap();
    }
}
