//! The copy on the backup server, against a stand-in that holds everything in memory.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use chrono::{DateTime, TimeDelta, Utc};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use manax_library::ErrorCode;
use manax_library::backup::{
    FileNameDto, HeldFileDto, InventoryDto, PROTOCOL_VERSION, RetentionDto, SendFileDto, SendSnapshotDto, SnapshotDto,
    UploadDto, VERSION_HEADER,
};
use manax_library::dto::backup::BackupError;
use manax_server::backup::Backup;
use manax_server::backup::sync::{self, Syncer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::PrivateKeyDer;
use tokio_util::sync::CancellationToken;

use crate::chapter_uploads::{chapter_with_pages, post_chapter};
use crate::common::{PASSWORD, Server};
use crate::uploads::{picture, upload};

const KEY: &str = "the-key";

#[derive(Default)]
struct Held {
    files: HashMap<FileNameDto, (HeldFileDto, Vec<u8>)>,
    snapshots: Vec<(SnapshotDto, Vec<u8>)>,
    partial: HashMap<String, Vec<u8>>,
    retention: u32,
    /// The files received, in order.
    received: Vec<String>,
    /// When each was put in place, as last told.
    changed: HashMap<String, Option<DateTime<Utc>>>,
    /// Once this many files are received, the next send is never answered.
    stall_after: Option<usize>,
    /// How long a file takes to be safe on the disk.
    flush: Duration,
    /// The hashes of the files being sent, and the most there were at once.
    sending: HashSet<String>,
    most_sending: usize,
}

type Shared = Arc<Mutex<Held>>;

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn guard(request: Request, next: Next) -> Response {
    let (key, version) = {
        let header = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
        (
            header(header::AUTHORIZATION.as_str()) == Some(&format!("Bearer {KEY}")),
            header(VERSION_HEADER) == Some(&PROTOCOL_VERSION.to_string()),
        )
    };
    match (key, version) {
        (false, _) => StatusCode::UNAUTHORIZED.into_response(),
        (_, false) => StatusCode::UPGRADE_REQUIRED.into_response(),
        _ => next.run(request).await,
    }
}

/// The content of a send once it is whole.
fn append(held: &mut Held, sha256: &str, size: u64, offset: u64, body: &[u8]) -> Result<Vec<u8>, StatusCode> {
    let partial = held.partial.entry(sha256.to_owned()).or_default();
    if offset != partial.len() as u64 {
        return Err(StatusCode::CONFLICT);
    }
    partial.extend_from_slice(body);
    if (partial.len() as u64) < size {
        return Err(StatusCode::BAD_REQUEST);
    }
    let whole = held.partial.remove(sha256).unwrap();
    if whole.len() as u64 != size || hash(&whole) != sha256 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    Ok(whole)
}

fn router(held: Shared) -> Router {
    Router::new()
        .route(
            "/inventory",
            get(|State(held): State<Shared>| async move {
                let held = held.lock().unwrap();
                let mut snapshots: Vec<_> = held.snapshots.iter().map(|(snapshot, _)| snapshot.clone()).collect();
                snapshots.sort_by_key(|snapshot| std::cmp::Reverse(snapshot.taken));
                Json(InventoryDto {
                    files: held.files.values().map(|(file, _)| file.clone()).collect(),
                    snapshots,
                })
            }),
        )
        .route(
            "/uploads/{sha256}",
            get(|State(held): State<Shared>, Path(sha256): Path<String>| async move {
                let received = held.lock().unwrap().partial.get(&sha256).map_or(0, Vec::len) as u64;
                Json(UploadDto { received })
            }),
        )
        .route(
            "/files",
            put(
                |State(held): State<Shared>, Query(query): Query<SendFileDto>, body: Bytes| async move {
                    let stalled = {
                        let held = held.lock().unwrap();
                        held.stall_after.is_some_and(|after| held.received.len() >= after)
                    };
                    if stalled {
                        std::future::pending::<()>().await;
                    }
                    let flush = {
                        let mut held = held.lock().unwrap();
                        if !held.sending.insert(query.sha256.clone()) {
                            return Err(StatusCode::CONFLICT);
                        }
                        held.most_sending = held.most_sending.max(held.sending.len());
                        held.flush
                    };
                    tokio::time::sleep(flush).await;
                    let mut held = held.lock().unwrap();
                    held.sending.remove(&query.sha256);
                    let content = append(&mut held, &query.sha256, query.size, query.offset, &body)?;
                    let file = HeldFileDto {
                        name: query.name(),
                        size: query.size,
                        modified: query.modified,
                        sha256: query.sha256,
                    };
                    held.changed.insert(query.path.clone(), query.changed);
                    held.received.push(query.path);
                    held.files.insert(file.name.clone(), (file, content));
                    Ok::<_, StatusCode>(StatusCode::NO_CONTENT)
                },
            )
            .delete(
                |State(held): State<Shared>, Query(name): Query<FileNameDto>| async move {
                    held.lock().unwrap().files.remove(&name);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/database",
            put(
                |State(held): State<Shared>, Query(query): Query<SendSnapshotDto>, body: Bytes| async move {
                    let mut held = held.lock().unwrap();
                    let content = append(&mut held, &query.sha256, query.size, query.offset, &body)?;
                    let snapshot = SnapshotDto {
                        taken: query.taken,
                        size: query.size,
                        sha256: query.sha256,
                    };
                    held.snapshots.push((snapshot, content));
                    Ok::<_, StatusCode>(StatusCode::NO_CONTENT)
                },
            ),
        )
        .route(
            "/retention",
            put(
                |State(held): State<Shared>, Json(retention): Json<RetentionDto>| async move {
                    held.lock().unwrap().retention = retention.days;
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .layer(middleware::from_fn(guard))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(held)
}

struct StandIn {
    held: Shared,
    address: String,
    fingerprint: String,
    tls: TlsAcceptor,
    serving: Option<JoinHandle<()>>,
}

impl StandIn {
    async fn start() -> Self {
        let made = rcgen::generate_simple_self_signed(["manax-backup".to_owned()]).unwrap();
        let certificate = made.cert.der().clone();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        let fingerprint = hash(&certificate);
        let tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut stand_in = Self {
            held: Shared::default(),
            address: listener.local_addr().unwrap().to_string(),
            fingerprint,
            tls: TlsAcceptor::from(Arc::new(tls)),
            serving: None,
        };
        stand_in.serve(listener);
        stand_in
    }

    fn serve(&mut self, listener: TcpListener) {
        let (tls, app) = (self.tls.clone(), router(self.held.clone()));
        self.serving = Some(tokio::spawn(async move {
            // Dropped, and its connections closed, with this task.
            let mut connections = JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (tls, service) = (tls.clone(), TowerToHyperService::new(app.clone()));
                connections.spawn(async move {
                    if let Ok(stream) = tls.accept(stream).await {
                        let connection = hyper::server::conn::http1::Builder::new();
                        let _ = connection.serve_connection(TokioIo::new(stream), service).await;
                    }
                });
            }
        }));
    }

    async fn stop(&mut self) {
        let serving = self.serving.take().unwrap();
        serving.abort();
        let _ = serving.await;
    }

    async fn restart(&mut self) {
        let listener = TcpListener::bind(&self.address).await.unwrap();
        self.serve(listener);
    }

    fn file(&self, save_point: Option<i64>, path: &str) -> Option<Vec<u8>> {
        let name = FileNameDto {
            save_point,
            path: path.to_owned(),
        };
        let held = self.held.lock().unwrap();
        held.files.get(&name).map(|(_, content)| content.clone())
    }

    fn settings(&self) -> Value {
        json!({ "address": self.address, "key": KEY, "fingerprint": self.fingerprint, "retentionDays": 7 })
    }
}

async fn owner(server: &Server) -> String {
    server.sign_in("owner", PASSWORD).await.access_token
}

async fn configure(server: &Server, token: &str, settings: Value) {
    let set = server
        .call(Method::PUT, "/api/backup/settings", Some(token), Some(settings))
        .await;
    assert_eq!(set.status, StatusCode::OK);
}

async fn status(server: &Server, token: &str) -> Value {
    let status = server.call(Method::GET, "/api/backup/status", Some(token), None).await;
    status.json()
}

/// A server with one serie of one chapter and a poster person, a stand-in set as its backup.
async fn backed_up() -> (Server, StandIn, String, i64) {
    let server = Server::start().await;
    let token = owner(&server).await;
    let serie = server.add_serie("Serie", None).await;
    server.add_chapter(serie, 1, &[("0.png", vec![1, 2, 3])]).await;
    std::fs::create_dir_all(server.dir.path().join("persons")).unwrap();
    std::fs::write(server.dir.path().join("persons/4"), b"face").unwrap();
    let stand_in = StandIn::start().await;
    configure(&server, &token, stand_in.settings()).await;
    (server, stand_in, token, serie)
}

#[tokio::test]
async fn the_first_copy_holds_the_database_the_data_and_the_save_points() {
    let (server, stand_in, token, serie) = backed_up().await;
    Syncer::new(server.state.clone()).pass().await.unwrap();

    let chapter = std::fs::read(server.save_point.join(format!("{serie}/1.cbz"))).unwrap();
    let save_point = Some(server.save_point_id);
    assert_eq!(stand_in.file(save_point, &format!("{serie}/1.cbz")), Some(chapter));
    assert_eq!(stand_in.file(None, "persons/4"), Some(b"face".to_vec()));
    assert!(stand_in.file(None, "settings.json").is_some());
    // The key stays here.
    assert!(stand_in.file(None, "backup.json").is_none());
    {
        let held = stand_in.held.lock().unwrap();
        assert_eq!(held.retention, 7);
        assert_eq!(held.snapshots.len(), 1);
        assert!(held.snapshots[0].1.starts_with(b"SQLite format 3"));
    }
    assert!(!server.dir.path().join("backup-snapshot.db").exists());

    let status = status(&server, &token).await;
    assert_eq!(status["reachable"], true);
    assert_eq!(status["pendingChanges"], 0);
    assert_eq!(status["lastError"], Value::Null);
    assert!(status["lastCompleteCopy"].is_string());
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_with_a_date_of_its_own_still_tells_when_it_came() {
    let (server, stand_in, _token, serie) = backed_up().await;
    let folder = server.save_point.join(serie.to_string());
    let path = folder.join("notes");
    std::fs::write(&path, b"copied with its date").unwrap();
    let old: DateTime<Utc> = "2001-09-09T01:46:40Z".parse().unwrap();
    let before = Utc::now() - TimeDelta::seconds(5);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old.into())
        .unwrap();
    Syncer::new(server.state.clone()).pass().await.unwrap();

    let held = stand_in.held.lock().unwrap();
    let name = FileNameDto {
        save_point: Some(server.save_point_id),
        path: format!("{serie}/notes"),
    };
    assert_eq!(held.files[&name].0.modified, old);
    let changed = held.changed[&name.path].unwrap();
    assert!(changed >= before && changed <= Utc::now(), "{changed}");
}

#[tokio::test]
async fn changes_and_deletions_are_copied() {
    let (server, stand_in, token, serie) = backed_up().await;
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();
    stand_in.held.lock().unwrap().received.clear();

    let poster = picture(40, 60, manax_library::dto::setting::ImageFormat::Webp);
    let uri = format!("/api/series/{serie}/poster");
    let uploaded = upload(&server, &uri, &token, &poster, false).await;
    assert_eq!(uploaded.status, StatusCode::CREATED);
    let fields = [("serieId", serie.to_string()), ("number", "2".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(added.status, StatusCode::CREATED);
    assert_eq!(status(&server, &token).await["pendingChanges"], 1);
    syncer.pass().await.unwrap();

    let save_point = Some(server.save_point_id);
    assert_eq!(stand_in.file(save_point, &format!("{serie}/poster")), Some(poster));
    assert!(stand_in.file(save_point, &format!("{serie}/2.cbz")).is_some());
    // Only what changed was sent, and no second snapshot within the hour.
    let mut received = stand_in.held.lock().unwrap().received.clone();
    received.sort();
    assert_eq!(received, [format!("{serie}/2.cbz"), format!("{serie}/poster")]);
    assert_eq!(stand_in.held.lock().unwrap().snapshots.len(), 1);

    let deleted = server
        .call(Method::DELETE, &format!("/api/series/{serie}"), Some(&token), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    syncer.pass().await.unwrap();
    for file in ["1.cbz", "2.cbz", "poster"] {
        assert!(stand_in.file(save_point, &format!("{serie}/{file}")).is_none());
    }
}

#[tokio::test]
async fn a_file_is_deleted_before_what_takes_its_name_is_sent() {
    let (server, stand_in, _, serie) = backed_up().await;
    let path = server.save_point.join(format!("{serie}/extras"));
    std::fs::write(&path, b"a file").unwrap();
    Syncer::new(server.state.clone()).pass().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("inside"), b"now a folder").unwrap();
    // No send is answered.
    stand_in.held.lock().unwrap().stall_after = Some(0);
    let mut syncer = Syncer::new(server.state.clone());
    let _ = tokio::time::timeout(Duration::from_secs(2), syncer.pass()).await;
    let file = stand_in.file(Some(server.save_point_id), &format!("{serie}/extras"));
    assert!(file.is_none());
}

#[tokio::test]
async fn a_server_that_was_down_is_compared_in_full_once_back() {
    let (server, mut stand_in, token, serie) = backed_up().await;
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();

    stand_in.stop().await;
    // A change nothing noted.
    std::fs::write(server.save_point.join(format!("{serie}/notes")), b"by hand").unwrap();
    assert_eq!(syncer.pass().await, Err(BackupError::Unreachable));
    let down = status(&server, &token).await;
    assert_eq!(down["reachable"], false);
    assert_eq!(down["lastError"], BackupError::Unreachable as i32);
    assert!(down["unreachableSince"].is_string());
    // It dates from the first failure.
    assert_eq!(syncer.pass().await, Err(BackupError::Unreachable));
    let still_down = status(&server, &token).await;
    assert_eq!(still_down["unreachableSince"], down["unreachableSince"]);

    stand_in.restart().await;
    syncer.pass().await.unwrap();
    let file = stand_in.file(Some(server.save_point_id), &format!("{serie}/notes"));
    assert_eq!(file, Some(b"by hand".to_vec()));
    let back = status(&server, &token).await;
    assert_eq!(back["reachable"], true);
    assert_eq!(back["unreachableSince"], Value::Null);
}

#[tokio::test]
async fn a_server_that_is_back_is_told_before_the_pass_ends() {
    let (server, mut stand_in, token, serie) = backed_up().await;
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();
    stand_in.stop().await;
    assert_eq!(syncer.pass().await, Err(BackupError::Unreachable));

    for file in ["first", "second"] {
        std::fs::write(server.save_point.join(format!("{serie}/{file}")), file).unwrap();
    }
    {
        let mut held = stand_in.held.lock().unwrap();
        held.stall_after = Some(held.received.len() + 1);
    }
    stand_in.restart().await;
    let pass = tokio::spawn(async move { syncer.pass().await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while status(&server, &token).await["reachable"] != true {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let back = status(&server, &token).await;
    assert_eq!(back["unreachableSince"], Value::Null);
    assert_eq!(back["lastError"], Value::Null);
    assert!(!pass.is_finished());
    pass.abort();
}

#[tokio::test]
async fn a_missing_save_point_is_reported_and_its_files_are_kept() {
    let (server, stand_in, token, serie) = backed_up().await;
    Syncer::new(server.state.clone()).pass().await.unwrap();
    let chapter = format!("{serie}/1.cbz");
    let away = server.dir.path().join("away");
    std::fs::rename(&server.save_point, &away).unwrap();

    // The folder gone, then an empty mount point left in its place.
    for mount_point in [false, true] {
        if mount_point {
            std::fs::create_dir(&server.save_point).unwrap();
        }
        Syncer::new(server.state.clone()).pass().await.unwrap();
        assert!(stand_in.file(Some(server.save_point_id), &chapter).is_some());
        let status = status(&server, &token).await;
        assert_eq!(status["lastError"], BackupError::SavePointMissing as i32);
        assert_eq!(status["pendingChanges"], 1);
    }

    std::fs::remove_dir(&server.save_point).unwrap();
    std::fs::rename(&away, &server.save_point).unwrap();
    Syncer::new(server.state.clone()).pass().await.unwrap();
    assert_eq!(status(&server, &token).await["pendingChanges"], 0);
}

#[tokio::test]
async fn files_the_database_expects_are_kept_when_a_mount_point_is_written_in() {
    let (server, stand_in, token, serie) = backed_up().await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::write(folder.join("poster"), b"cover").unwrap();
    std::fs::write(folder.join("notes"), b"by hand").unwrap();
    Syncer::new(server.state.clone()).pass().await.unwrap();

    // The disk unplugged, then a chapter uploaded in what is left at its path.
    std::fs::rename(&server.save_point, server.dir.path().join("away")).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let fields = [("serieId", serie.to_string()), ("number", "2".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(added.status, StatusCode::CREATED);
    Syncer::new(server.state.clone()).pass().await.unwrap();

    let held = |file: &str| stand_in.file(Some(server.save_point_id), &format!("{serie}/{file}"));
    assert!(held("1.cbz").is_some());
    assert_eq!(held("poster"), Some(b"cover".to_vec()));
    assert!(held("2.cbz").is_some());
    // Nothing expects it.
    assert!(held("notes").is_none());
    let status = status(&server, &token).await;
    assert_eq!(status["lastError"], BackupError::SavePointMissing as i32);
    assert_eq!(status["pendingChanges"], 1);
}

#[tokio::test]
async fn a_deleted_chapter_goes_from_the_backup() {
    let (server, stand_in, token, serie) = backed_up().await;
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();
    let (chapter, _) = chapter_with_pages(&server, serie, 1).await;
    let uri = format!("/api/chapters/{chapter}");
    let deleted = server.call(Method::DELETE, &uri, Some(&token), None).await;
    assert!(deleted.status.is_success(), "{}", deleted.status);
    syncer.pass().await.unwrap();
    let held = stand_in.file(Some(server.save_point_id), &format!("{serie}/1.cbz"));
    assert!(held.is_none());
    assert_eq!(status(&server, &token).await["lastError"], Value::Null);
}

#[tokio::test]
async fn a_special_chapter_is_kept_with_an_unplugged_disk_and_goes_when_deleted() {
    let (server, stand_in, token, serie) = backed_up().await;
    server.set_specials(true);
    let bonus = server.add_special(&token, serie, Some(1), "Bonus").await;
    let file = format!("{serie}/special-{bonus}.cbz");
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();
    assert!(stand_in.file(Some(server.save_point_id), &file).is_some());

    // The disk unplugged, then a chapter uploaded in what is left at its path. The feature off, its file still counts.
    server.set_specials(false);
    let away = server.dir.path().join("away");
    std::fs::rename(&server.save_point, &away).unwrap();
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let fields = [("serieId", serie.to_string()), ("number", "2".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(added.status, StatusCode::CREATED);
    syncer.pass().await.unwrap();
    assert!(stand_in.file(Some(server.save_point_id), &file).is_some());

    // The disk back, a special chapter deleted goes from the backup.
    std::fs::remove_dir_all(&server.save_point).unwrap();
    std::fs::rename(&away, &server.save_point).unwrap();
    server.set_specials(true);
    let uri = format!("/api/chapters/{bonus}");
    let deleted = server.call(Method::DELETE, &uri, Some(&token), None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    syncer.pass().await.unwrap();
    assert!(stand_in.file(Some(server.save_point_id), &file).is_none());
}

#[tokio::test]
async fn an_interrupted_send_is_resumed() {
    let (server, stand_in, _, _) = backed_up().await;
    let sha256 = hash(b"face");
    stand_in.held.lock().unwrap().partial.insert(sha256, b"fa".to_vec());
    Syncer::new(server.state.clone()).pass().await.unwrap();
    assert_eq!(stand_in.file(None, "persons/4"), Some(b"face".to_vec()));
}

#[tokio::test]
async fn two_files_are_sent_at_once_but_never_the_same_content() {
    let (server, stand_in, token, serie) = backed_up().await;
    let other = server.add_serie("Other", None).await;
    for serie in [serie, other] {
        let folder = server.save_point.join(serie.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        for file in ["a", "b", "c"] {
            std::fs::write(folder.join(file), b"the same").unwrap();
        }
        std::fs::write(folder.join("own"), serie.to_string()).unwrap();
    }
    stand_in.held.lock().unwrap().flush = Duration::from_millis(50);
    Syncer::new(server.state.clone()).pass().await.unwrap();

    for serie in [serie, other] {
        for file in ["a", "b", "c", "own"] {
            let held = stand_in.file(Some(server.save_point_id), &format!("{serie}/{file}"));
            assert!(held.is_some(), "{serie}/{file}");
        }
    }
    assert_eq!(stand_in.held.lock().unwrap().most_sending, 2);
    let status = status(&server, &token).await;
    assert_eq!(status["lastError"], Value::Null);
    assert_eq!(status["pendingChanges"], 0);
}

#[tokio::test]
async fn a_wrong_key_or_fingerprint_is_told() {
    let (server, stand_in, token, _) = backed_up().await;
    let mut settings = stand_in.settings();
    settings["key"] = json!("another");
    configure(&server, &token, settings).await;
    let mut syncer = Syncer::new(server.state.clone());
    assert_eq!(syncer.pass().await, Err(BackupError::WrongKey));

    let mut settings = stand_in.settings();
    settings["fingerprint"] = json!("0".repeat(64));
    configure(&server, &token, settings).await;
    assert_eq!(syncer.pass().await, Err(BackupError::WrongFingerprint));
    assert!(stand_in.held.lock().unwrap().files.is_empty());
}

#[tokio::test]
async fn the_task_copies_then_ends_when_stopped() {
    let (server, stand_in, _, _) = backed_up().await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(sync::run(server.state.clone(), stop.clone()));
    tokio::time::timeout(Duration::from_secs(20), async {
        while stand_in.file(None, "persons/4").is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_settings_are_the_owners_and_never_give_the_key_back() {
    let server = Server::start().await;
    let token = owner(&server).await;
    let get = |token: String| {
        let server = &server;
        async move {
            server
                .call(Method::GET, "/api/backup/settings", Some(&token), None)
                .await
        }
    };
    assert_eq!(get(token.clone()).await.json::<Value>(), Value::Null);

    let fingerprint = "AB:".repeat(31) + "AB";
    let settings = json!({ "address": "nas.lan:8443", "key": KEY, "fingerprint": fingerprint, "retentionDays": 30 });
    configure(&server, &token, settings).await;
    let stored = json!({ "address": "nas.lan:8443", "fingerprint": "ab".repeat(32), "retentionDays": 30 });
    assert_eq!(get(token.clone()).await.json::<Value>(), stored);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::metadata(server.dir.path().join("backup.json")).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }

    // Without a key, the stored one is kept.
    let kept = json!({ "address": "nas.lan:9000", "fingerprint": "ab".repeat(32), "retentionDays": 3 });
    configure(&server, &token, kept).await;
    for (field, value) in [
        ("address", json!("nas.lan")),
        ("fingerprint", json!("abc")),
        ("retentionDays", json!(0)),
        ("key", json!("")),
    ] {
        let mut wrong = stored.clone();
        wrong[field] = value;
        server
            .call(Method::PUT, "/api/backup/settings", Some(&token), Some(wrong))
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidSettings);
    }

    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    get(reader)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);

    let removed = server
        .call(Method::DELETE, "/api/backup/settings", Some(&token), None)
        .await;
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(get(token).await.json::<Value>(), Value::Null);
}

#[tokio::test]
async fn data_folder_changes_reach_the_backup_through_the_journal() {
    let (server, stand_in, token, _) = backed_up().await;
    let mut syncer = Syncer::new(server.state.clone());
    syncer.pass().await.unwrap();
    stand_in.held.lock().unwrap().received.clear();

    let person = server.create_person(&token, "Pen").await;
    let poster = picture(40, 60, manax_library::dto::setting::ImageFormat::Webp);
    let uri = format!("/api/persons/{person}/poster");
    assert_eq!(
        upload(&server, &uri, &token, &poster, false).await.status,
        StatusCode::OK
    );
    let mut settings: Value = server
        .call(Method::GET, "/api/settings", Some(&token), None)
        .await
        .json();
    settings["posterQuality"] = json!(42);
    let written = server
        .call(Method::PUT, "/api/settings", Some(&token), Some(settings))
        .await;
    assert_eq!(written.status, StatusCode::OK);
    assert_eq!(status(&server, &token).await["pendingChanges"], 2);
    syncer.pass().await.unwrap();

    let name = format!("persons/{person}");
    assert_eq!(stand_in.file(None, &name), Some(poster));
    let held = stand_in.file(None, "settings.json").unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&held).unwrap()["posterQuality"], 42);
    let mut received = stand_in.held.lock().unwrap().received.clone();
    received.sort();
    assert_eq!(received, [name.clone(), "settings.json".to_owned()]);

    let deleted = server
        .call(Method::DELETE, &format!("/api/persons/{person}"), Some(&token), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(status(&server, &token).await["pendingChanges"], 1);
    syncer.pass().await.unwrap();
    assert!(stand_in.file(None, &name).is_none());
}

#[tokio::test]
async fn the_settings_and_the_last_copy_are_there_after_a_restart() {
    let (server, stand_in, _, _) = backed_up().await;
    Syncer::new(server.state.clone()).pass().await.unwrap();
    let before = server.state.backup.status(0).last_complete_copy;
    assert!(before.is_some());

    let restarted = Backup::load(server.dir.path());

    assert_eq!(restarted.status(0).last_complete_copy, before);
    let target = restarted.target().expect("the backup is off");
    assert_eq!(target.address, stand_in.address);
    assert_eq!(target.key, KEY);
    assert_eq!(target.fingerprint, stand_in.fingerprint);
    assert_eq!(target.retention_days, 7);
}

#[tokio::test]
async fn unreadable_settings_leave_the_backup_off_until_they_are_set_again() {
    let (server, stand_in, _, _) = backed_up().await;
    let path = server.dir.path().join("backup.json");
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();

    let restarted = Backup::load(server.dir.path());
    assert!(restarted.target().is_none());
    assert!(restarted.settings().is_none());

    let update = serde_json::from_value(stand_in.settings()).unwrap();
    assert!(restarted.set(update).unwrap());
    assert!(Backup::load(server.dir.path()).target().is_some());
}
