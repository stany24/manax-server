//! `cargo bench --bench api`: whole requests through the router, on a database the size of a large library.

use std::hint::black_box;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use criterion::{Criterion, criterion_group, criterion_main};
use diesel::prelude::*;
use http_body_util::BodyExt;
use manax_library::chrono::{TimeDelta, Utc};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::user::UserLoginResultDto;
use manax_server::config::Config;
use manax_server::db::{Database, DbError};
use manax_server::features::Features;
use manax_server::rate_limit::RateLimiter;
use manax_server::schema::{
    age_ratings, alternative_titles, chapters, libraries, person_roles, persons, reads, save_points, serie_persons,
    serie_tags, series, tags, users,
};
use manax_server::settings::Settings;
use manax_server::{AppState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tower::ServiceExt;

const SERIES: i64 = 2000;
const CHAPTERS_PER_SERIE: i64 = 20;
const PAGES: i64 = 20;

struct Server {
    runtime: Runtime,
    app: Router,
    token: String,
    /// A chapter with its file on disk.
    chapter: i64,
    _directory: TempDir,
}

impl Server {
    fn start() -> Self {
        let runtime = Runtime::new().unwrap();
        let directory = TempDir::new().unwrap();
        let config = Config {
            data_dir: directory.path().to_owned(),
            listen: "127.0.0.1:0".parse().unwrap(),
            trusted_proxies: Vec::new(),
            development: false,
        };
        let database = Database::open(&config.database_path()).unwrap();
        let settings = Settings::load(&config.data_dir).unwrap();
        let limits = Settings::load(&config.data_dir).unwrap();
        let features = Features::load(&config.data_dir).unwrap();
        features
            .set(&[Feature {
                key: FeatureType::AgeRating,
                value: true,
            }])
            .unwrap();

        let app = runtime.block_on(async {
            let mut state = AppState::new(database.clone(), config, settings, limits, features);
            // Pages are limited per address, and every request here comes from one.
            state.pages = Arc::new(RateLimiter::new(u32::MAX, Duration::from_nanos(1), 0));
            router(state).layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
        });
        let mut server = Self {
            runtime,
            app,
            token: String::new(),
            chapter: 0,
            _directory: directory,
        };

        // The first sign-in claims the server.
        let body = json!({ "username": "owner", "password": "Correct-horse-1" });
        let answer = server.send(Method::POST, "/api/auth/login", Some(&body));
        server.token = serde_json::from_slice::<UserLoginResultDto>(&answer)
            .unwrap()
            .access_token;
        server.chapter = server.fill(&database);
        server
    }

    /// Seeds the series and what hangs off them, and returns the chapter written to disk.
    fn fill(&self, database: &Database) -> i64 {
        let save_point = self._directory.path().join("save");
        let folder = save_point.join("1");
        std::fs::create_dir_all(&folder).unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(folder.join("1.cbz")).unwrap());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for page in 0..PAGES {
            zip.start_file(format!("{page}.png"), stored).unwrap();
            // The start of a PNG of 800×1150: enough for its size to be read, padded to the weight of a page.
            zip.write_all(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x03\x20\x00\x00\x04\x7e")
                .unwrap();
            zip.write_all(&[0; 200 * 1024]).unwrap();
        }
        zip.finish().unwrap();

        let path = save_point.to_string_lossy().into_owned();
        self.runtime
            .block_on(
                database.run(move |connection| {
                    connection.transaction::<_, DbError, _>(|connection| seed(connection, &path))
                }),
            )
            .unwrap()
    }

    fn send(&self, method: Method, uri: &str, body: Option<&Value>) -> Bytes {
        let mut request = Request::builder().method(method).uri(uri);
        if !self.token.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        self.runtime.block_on(async {
            let response = self.app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(status, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&body));
            body
        })
    }
}

fn seed(connection: &mut SqliteConnection, save_path: &str) -> Result<i64, DbError> {
    let now = Utc::now();
    let owner: i64 = users::table
        .filter(users::username.eq("owner"))
        .select(users::id)
        .first(connection)?;
    let ratings: Vec<i64> = age_ratings::table.select(age_ratings::id).load(connection)?;
    let roles: Vec<i64> = person_roles::table.select(person_roles::id).load(connection)?;
    let save_point: i64 = diesel::insert_into(save_points::table)
        .values((save_points::path.eq(save_path), save_points::creation.eq(now)))
        .returning(save_points::id)
        .get_result(connection)?;

    let mut library_ids = Vec::new();
    for number in 0..4 {
        let id: i64 = diesel::insert_into(libraries::table)
            .values((
                libraries::name.eq(format!("Library {number}")),
                libraries::creation.eq(now),
            ))
            .returning(libraries::id)
            .get_result(connection)?;
        library_ids.push(id);
    }
    let mut tag_ids = Vec::new();
    for number in 0..30 {
        let id: i64 = diesel::insert_into(tags::table)
            .values((tags::name.eq(format!("Tag {number}")), tags::color_argb.eq(-1)))
            .returning(tags::id)
            .get_result(connection)?;
        tag_ids.push(id);
    }
    let mut person_ids = Vec::new();
    for number in 0..500 {
        let id: i64 = diesel::insert_into(persons::table)
            .values((
                persons::first_name.eq("First"),
                persons::last_name.eq(format!("Last {number}")),
                persons::pseudonym.eq(""),
                persons::description.eq(""),
            ))
            .returning(persons::id)
            .get_result(connection)?;
        person_ids.push(id);
    }

    let mut first_chapter = 0;
    for serie in 0..SERIES {
        let pick = |ids: &[i64], offset: i64| ids[((serie + offset) % ids.len() as i64) as usize];
        let date = now - TimeDelta::minutes(serie);
        let id: i64 = diesel::insert_into(series::table)
            .values((
                series::save_point_id.eq(save_point),
                series::library_id.eq(pick(&library_ids, 0)),
                series::age_rating_id.eq(pick(&ratings, 0)),
                series::title.eq(format!("Serie number {serie}")),
                series::description.eq("A description long enough to be like a real one. ".repeat(8)),
                series::status.eq((serie % 4) as i32),
                series::is_age_rating_manual.eq(false),
                series::creation.eq(date),
                series::last_modification.eq(date),
            ))
            .returning(series::id)
            .get_result(connection)?;
        for offset in 0..5 {
            diesel::insert_into(serie_tags::table)
                .values((
                    serie_tags::serie_id.eq(id),
                    serie_tags::tag_id.eq(pick(&tag_ids, offset)),
                ))
                .execute(connection)?;
        }
        for offset in 0..2 {
            diesel::insert_into(serie_persons::table)
                .values((
                    serie_persons::serie_id.eq(id),
                    serie_persons::person_id.eq(pick(&person_ids, offset)),
                    serie_persons::person_role_id.eq(pick(&roles, offset)),
                ))
                .execute(connection)?;
        }
        diesel::insert_into(alternative_titles::table)
            .values((
                alternative_titles::serie_id.eq(id),
                alternative_titles::name.eq(format!("Other name of {serie}")),
                alternative_titles::language.eq("en"),
            ))
            .execute(connection)?;
        for number in 1..=CHAPTERS_PER_SERIE {
            let chapter: i64 = diesel::insert_into(chapters::table)
                .values((
                    chapters::serie_id.eq(id),
                    chapters::number.eq(number),
                    chapters::number_of_pages.eq(PAGES),
                    chapters::creation.eq(date),
                    chapters::last_modification.eq(date),
                ))
                .returning(chapters::id)
                .get_result(connection)?;
            if serie == 0 && number == 1 {
                first_chapter = chapter;
            }
            // A reader of every third serie, half way through.
            if serie % 3 == 0 && number <= CHAPTERS_PER_SERIE / 2 {
                diesel::insert_into(reads::table)
                    .values((
                        reads::chapter_id.eq(chapter),
                        reads::user_id.eq(owner),
                        reads::page.eq(PAGES - 1),
                        reads::date.eq(date),
                    ))
                    .execute(connection)?;
            }
        }
    }
    // The folder on disk is the one of the first serie.
    let first_serie: i64 = chapters::table
        .find(first_chapter)
        .select(chapters::serie_id)
        .first(connection)?;
    assert_eq!(first_serie, 1);
    Ok(first_chapter)
}

fn requests(criterion: &mut Criterion) {
    let server = Server::start();
    let chapter = server.chapter;
    let lookup = json!((1..=1000).collect::<Vec<i64>>());
    let search = json!({ "query": "number 1", "includedTags": [1, 2], "excludedTags": [3], "minChapters": 1 });

    let mut get = |name: &str, uri: &str| {
        criterion.bench_function(name, |bencher| {
            bencher.iter(|| server.send(Method::GET, black_box(uri), None))
        });
    };
    get("series/ids", "/api/series");
    get("series/one", "/api/series/1");
    get("tags/list", "/api/tags");
    get("persons/list", "/api/persons");
    get("reads/continue reading", "/api/me/continue-reading");
    get("stats/mine", "/api/me/stats");
    get("stats/server", "/api/stats");
    get("opds/series", "/opds/v1.2/series");
    get("chapter/page sizes", &format!("/api/chapters/{chapter}/page-sizes"));
    get("chapter/page", &format!("/api/chapters/{chapter}/pages/10"));

    criterion.bench_function("series/lookup 1000", |bencher| {
        bencher.iter(|| server.send(Method::POST, "/api/series/lookup", Some(black_box(&lookup))))
    });
    criterion.bench_function("series/search", |bencher| {
        bencher.iter(|| server.send(Method::POST, "/api/series/search", Some(black_box(&search))))
    });
}

criterion_group!(benches, requests);
criterion_main!(benches);
