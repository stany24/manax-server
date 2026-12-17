//! The log files, in a test binary of their own: the log is set once per process.

use std::net::SocketAddr;
use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use manax_server::config::Config;
use manax_server::db::Database;
use manax_server::features::Features;
use manax_server::settings::Settings;
use manax_server::{AppState, logging, router};
use serde_json::json;
use tower::ServiceExt;

/// Meets the rule for a new password, as a claim needs.
const PASSWORD: &str = "Correct-horse-1";

async fn login(app: &Router, username: &str, password: &str) -> StatusCode {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "username": username, "password": password }).to_string(),
        ))
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

fn read(folder: &Path, prefix: &str) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_str().unwrap().starts_with(prefix) {
            text += &std::fs::read_to_string(path).unwrap();
        }
    }
    text
}

#[tokio::test]
async fn sign_ins_and_panics_are_in_both_files_anonymized_in_the_second() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        listen: "127.0.0.1:0".parse().unwrap(),
        trusted_proxies: Vec::new(),
        development: false,
    };
    logging::init(&config).unwrap();
    let db = Database::open(&config.database_path()).unwrap();
    let logs = config.logs_dir();
    let settings = Settings::load(&config.data_dir).unwrap();
    let limits = Settings::load(&config.data_dir).unwrap();
    let app = router(AppState::new(
        db,
        config,
        settings,
        limits,
        Features::load(dir.path()).unwrap(),
    ))
    .layer(MockConnectInfo(SocketAddr::from(([10, 1, 2, 3], 40000))));

    assert_eq!(login(&app, "Rosalind", PASSWORD).await, StatusCode::OK);
    assert_eq!(login(&app, "Rosalind", PASSWORD).await, StatusCode::OK);
    assert_eq!(login(&app, "Rosalind", "wrong").await, StatusCode::UNAUTHORIZED);
    // At most 50 characters: no user has a longer name, so a longer one is refused without its name logged.
    let forged = "Mallory\n2026-12-09T00:00:00Z  INFO User Rosalind";
    assert_eq!(login(&app, forged, "wrong").await, StatusCode::UNAUTHORIZED);
    std::thread::spawn(|| panic!("boom")).join().unwrap_err();

    let plain = read(&logs, "logs.");
    let anonymized = read(&logs, "anonymized-logs.");
    assert!(plain.contains("Server claimed by Rosalind from 10.1.2.3"), "{plain}");
    assert!(
        plain.contains("User Rosalind logged in successfully from 10.1.2.3"),
        "{plain}"
    );
    assert!(
        plain.contains("Failed login attempt for Rosalind from 10.1.2.3"),
        "{plain}"
    );
    assert!(
        plain.contains("Failed login attempt for Mallory2026-12-09T00:00:00Z"),
        "{plain}"
    );
    assert!(plain.contains("panicked: boom"), "{plain}");

    assert!(
        anonymized.contains("Server claimed by user1 from address#"),
        "{anonymized}"
    );
    assert!(
        anonymized.contains("User user1 logged in successfully from address#"),
        "{anonymized}"
    );
    assert!(
        anonymized.contains("Failed login attempt for user1 from address#"),
        "{anonymized}"
    );
    assert!(anonymized.contains("Failed login attempt for user#"), "{anonymized}");
    assert!(anonymized.contains("panicked: boom"), "{anonymized}");
    for name in ["Rosalind", "Mallory", "10.1.2.3"] {
        assert!(!anonymized.contains(name), "{name} in {anonymized}");
    }
}
