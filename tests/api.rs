use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use http_body_util::BodyExt;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{ChapterDto, PageSizeDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use manax_library::dto::user::{UserLoginResultDto, UserRole};
use manax_server::auth::password;
use manax_server::config::Config;
use manax_server::db::{Database, DbError};
use manax_server::schema::{age_ratings, chapters, save_points, series, user_permissions, users};
use manax_server::settings::Settings;
use manax_server::{AppState, import, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

struct Server {
    app: Router,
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

impl Server {
    async fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            listen: "127.0.0.1:0".parse().unwrap(),
            age_rating: true,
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
        let app = router(AppState::new(db.clone(), config.clone(), settings_of(&config)))
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        Self {
            app,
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
    let owner = server.sign_in("owner", "secret").await;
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
        .login("nobody", "secret")
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server.sign_in("owner", "secret").await;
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
    let owner = server.sign_in("owner", "secret").await;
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
async fn refresh_rotates_and_accepts_the_previous_token_until_the_new_one_is_used() {
    let server = Server::start().await;
    let refresh = |token: String| {
        let body = json!({ "refreshToken": token });
        let server = &server;
        async move { server.call(Method::POST, "/api/auth/refresh", None, Some(body)).await }
    };
    let first = server.sign_in("owner", "secret").await.refresh_token;

    let second: UserLoginResultDto = refresh(first.clone()).await.json();
    let series = server
        .call(Method::GET, "/api/series", Some(&second.access_token), None)
        .await;
    assert_eq!(series.status, StatusCode::OK);

    // The answer carrying `second` was lost: `first` still works, and `second` no longer does.
    let third: UserLoginResultDto = refresh(first.clone()).await.json();
    refresh(second.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);

    let _fourth: UserLoginResultDto = refresh(third.refresh_token).await.json();
    refresh(first)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
}

#[tokio::test]
async fn repeated_failures_lock_sign_in_out() {
    let server = Server::start().await;
    server.sign_in("owner", "secret").await;
    for _ in 0..6 {
        server
            .login("owner", "wrong")
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    }
    let locked = server.login("owner", "secret").await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    let wait: u64 = locked.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=30).contains(&wait), "Retry-After {wait}");
}

#[tokio::test]
async fn age_rating_hides_series_and_their_chapters() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", "secret").await;
    let unrated = server.add_serie("Unrated", None).await;
    let teen = server.add_serie("Teen", Some("Teen")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let adult_chapter = server.add_chapter(adult, 1, &[("0.png", png(1, 1))]).await;
    server
        .add_user(
            "kid",
            "secret",
            "Everyone",
            &[Permission::ReadSeries, Permission::ReadChapters],
        )
        .await;
    let kid = server.sign_in("kid", "secret").await;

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
    server.sign_in("owner", "secret").await;
    let serie = server.add_serie("Serie", None).await;
    server
        .add_user("reader", "secret", "Adult", &[Permission::ReadSeries])
        .await;
    let reader = server.sign_in("reader", "secret").await;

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
    let owner = server.sign_in("owner", "secret").await;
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
    let owner = server.sign_in("owner", "secret").await;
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
    server.sign_in("owner", "secret").await;
    server
        .add_user("reader", "secret", "Adult", &[Permission::ReadServerSettings])
        .await;
    let reader = server.sign_in("reader", "secret").await;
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
    let owner = server.sign_in("owner", "secret").await;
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

    std::fs::remove_file(server.save_point.join(serie.to_string()).join("2.cbz")).unwrap();
    server
        .call(Method::GET, &format!("/api/chapters/{second}/page-sizes"), token, None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterFileDoesNotExist);
}

#[tokio::test]
async fn posters_are_revalidated_with_their_etag() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", "secret").await;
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
    let owner = server.sign_in("owner", "secret").await;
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

/// The tables and columns of the C# server's database that the import reads, as EF Core writes them.
fn csharp_database(path: &Path, save_point: &Path, password_hash: &str) {
    let mut old = SqliteConnection::establish(&path.to_string_lossy()).unwrap();
    old.batch_execute(
        r#"CREATE TABLE "AgeRatings" ("Id" INTEGER PRIMARY KEY, "Name" TEXT, "Value" INTEGER);
           CREATE TABLE "SavePoints" ("Id" INTEGER PRIMARY KEY, "Path" TEXT, "Creation" TEXT);
           CREATE TABLE "Libraries" ("Id" INTEGER PRIMARY KEY, "Name" TEXT, "Creation" TEXT, "AgeRatingId" INTEGER);
           CREATE TABLE "Users" ("Id" INTEGER PRIMARY KEY, "Username" TEXT, "PasswordHash" TEXT, "Role" INTEGER,
               "Creation" TEXT, "LastLogin" TEXT, "AgeRatingId" INTEGER);
           CREATE TABLE "UserPermissions" ("Id" INTEGER PRIMARY KEY, "UserId" INTEGER, "Permission" INTEGER);
           CREATE TABLE "Series" ("Id" INTEGER PRIMARY KEY, "SavePointId" INTEGER, "LibraryId" INTEGER,
               "AgeRatingId" INTEGER, "IsAgeRatingManual" INTEGER, "Title" TEXT, "Description" TEXT,
               "Status" INTEGER, "Creation" TEXT, "LastModification" TEXT);
           CREATE TABLE "Chapters" ("Id" INTEGER PRIMARY KEY, "SerieId" INTEGER, "UploaderId" INTEGER,
               "Number" INTEGER, "Title" TEXT, "NumberOfPages" INTEGER, "MinPageWidth" INTEGER, "Creation" TEXT,
               "LastModification" TEXT);
           INSERT INTO "AgeRatings" VALUES (4, 'Kids', 3), (7, 'Mature', 21);
           INSERT INTO "Libraries" VALUES (2, 'Manga', '2025-01-02 03:04:05', NULL);
           INSERT INTO "UserPermissions" ("UserId", "Permission") VALUES (8, 11), (8, 21);
           INSERT INTO "Series" VALUES (42, 5, 2, 7, 0, 'Imported', 'About it', 1, '2025-01-02 03:04:05.1234567',
               '2025-02-03 04:05:06');
           INSERT INTO "Chapters" VALUES (100, 42, 8, 1, NULL, 1, 1, '2025-01-02 03:04:05', '2025-01-02 03:04:05');"#,
    )
    .unwrap();
    diesel::sql_query(r#"INSERT INTO "SavePoints" VALUES (5, ?, '2025-01-02 03:04:05.1234567')"#)
        .bind::<diesel::sql_types::Text, _>(save_point.to_string_lossy())
        .execute(&mut old)
        .unwrap();
    diesel::sql_query(r#"INSERT INTO "Users" VALUES (8, 'stan', ?, 3, '2025-01-02 03:04:05.5', NULL, 7)"#)
        .bind::<diesel::sql_types::Text, _>(password_hash)
        .execute(&mut old)
        .unwrap();
}

#[tokio::test]
async fn import_takes_over_the_csharp_database_and_its_files() {
    let dir = TempDir::new().unwrap();
    let save_point = dir.path().join("library");
    let folder = save_point.join("42");
    std::fs::create_dir_all(&folder).unwrap();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(folder.join("1.cbz")).unwrap());
    zip.start_file("0.png", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(&png(7, 9)).unwrap();
    zip.finish().unwrap();
    let old = dir.path().join("database.db");
    csharp_database(&old, &save_point, &password::hash("secret"));

    let config = Config {
        data_dir: dir.path().join("data"),
        listen: "127.0.0.1:0".parse().unwrap(),
        age_rating: true,
    };
    let db = Database::open(&config.database_path()).unwrap();
    let imported = import::import(&db, &old).await.unwrap();
    assert_eq!((imported.users, imported.series, imported.chapters), (1, 1, 1));
    assert!(
        import::import(&db, &old).await.is_err(),
        "imports only into an empty database"
    );

    let app = router(AppState::new(db.clone(), config.clone(), settings_of(&config)))
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))));
    let server = Server {
        app,
        db,
        save_point,
        save_point_id: 5,
        dir,
    };
    let user = server.sign_in("stan", "secret").await;
    assert_eq!((user.user.id, user.user.role), (8, UserRole::Owner));
    let token = Some(user.access_token.as_str());

    let serie: SerieDto = server.call(Method::GET, "/api/series/42", token, None).await.json();
    assert_eq!(serie.title, "Imported");
    assert_eq!(serie.library_id, Some(2));
    assert_eq!(serie.creation.to_rfc3339(), "2025-01-02T03:04:05.123+00:00");
    assert_eq!(serie.chapter_count, 1);
    let sizes: Vec<PageSizeDto> = server
        .call(Method::GET, "/api/chapters/100/page-sizes", token, None)
        .await
        .json();
    assert_eq!(sizes, [PageSizeDto { width: 7, height: 9 }]);
}
