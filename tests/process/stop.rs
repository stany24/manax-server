//! Starting and stopping: what a restart gives back, and what a stop does of the requests under way.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use diesel::connection::SimpleConnection;
use manax_library::ErrorCode;
use manax_library::api::ManaxApi;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::library::LibraryCreateDto;
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::read::ReadCreateDto;
use manax_library::dto::serie::{SerieUpdateDto, Status};
use manax_library::dto::setting::SettingsDataDto;
use manax_library::dto::user::UserRole;
use manax_library::notification::Notification;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::program::{
    Folder, PASSWORD, PATIENCE, Program, archive, chapter, picture, read_head, read_to_end, save_point, serie, until,
};

/// Everything a client is told of a small server, the files too.
async fn seen(api: &ManaxApi) -> Value {
    let mut libraries = Vec::new();
    for id in api.library_ids().await.unwrap() {
        libraries.push(api.library(id).await.unwrap());
    }
    let mut series = Vec::new();
    for id in api.serie_ids().await.unwrap() {
        let mut chapters = api.chapters(&api.serie_chapter_ids(id).await.unwrap()).await.unwrap();
        chapters.sort_by_key(|chapter| chapter.id);
        let mut files = Vec::new();
        for chapter in &chapters {
            files.push(api.chapter_archive(chapter.id).await.unwrap());
        }
        series.push(json!({
            "serie": api.serie(id).await.unwrap(),
            "poster": api.serie_poster(id).await.unwrap(),
            "reads": api.serie_reads(id).await.unwrap(),
            "chapters": chapters,
            "files": files,
        }));
    }
    json!({
        "libraries": libraries,
        "series": series,
        "history": api.history(100, None).await.unwrap(),
        "savePoints": api.save_point_ids().await.unwrap(),
        "settings": api.server_settings().await.unwrap(),
        "limits": api.server_limits().await.unwrap(),
        "features": api.features().await.unwrap(),
        "permissions": api.my_permissions().await.unwrap(),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_server_is_claimed_and_filled_then_comes_back_as_it_was() {
    let folder = Folder::new();
    let program = Program::start(&folder.data).await;
    let api = program.api();
    assert_eq!(api.can_claim().await.unwrap(), Some(true));
    let owner = api.claim("owner", PASSWORD).await.unwrap();
    assert_eq!(owner.role, UserRole::Owner);

    let settings = SettingsDataDto {
        poster_quality: 42,
        ..SettingsDataDto::default()
    };
    api.set_server_settings(&settings).await.unwrap();
    let limits = ServerLimitsDto {
        max_chapter_pages: 321,
        ..ServerLimitsDto::default()
    };
    api.set_server_limits(&limits).await.unwrap();
    let feature = Feature {
        key: FeatureType::Volumes,
        value: true,
    };
    api.set_features(&[feature]).await.unwrap();

    api.create_save_point(&save_point(&folder.save)).await.unwrap();
    let library = LibraryCreateDto {
        name: "Manga".to_owned(),
        age_rating_id: None,
    };
    let library = api.create_library(&library).await.unwrap();
    let id = api.create_serie(&serie("Serie")).await.unwrap();
    let update = SerieUpdateDto {
        title: "Série 東京".to_owned(),
        description: "A description".to_owned(),
        library_id: Some(library),
        status: Status::Completed,
        tag_ids: Vec::new(),
        persons: Vec::new(),
        age_rating_id: None,
        is_age_rating_manual: false,
        alternative_titles: Vec::new(),
        relations: Vec::new(),
        similar_serie_ids: Vec::new(),
        creation: None,
        last_modification: None,
    };
    api.update_serie(id, &update).await.unwrap();
    api.upload_serie_poster(id, &picture(0), "poster.webp").await.unwrap();
    for number in 1..=2 {
        let pages = archive(number as usize + 1, 0);
        api.upload_chapter(&chapter(id, number), pages).await.unwrap();
    }
    let read = ReadCreateDto {
        chapter_id: api.serie_chapter_ids(id).await.unwrap()[0],
        page: 1,
        date: None,
        seconds: 30,
        mark: false,
    };
    api.mark_as_read(&read).await.unwrap();
    let before = seen(&api).await;
    assert_eq!(before["series"][0]["files"][1], json!(archive(3, 0)));
    assert_eq!(before["limits"], json!(limits));
    let refresh = api.refresh_token().unwrap();
    assert!(program.stop().await.contains("shutting down"));

    let program = Program::start(&folder.data).await;
    let api = program.api();
    assert_eq!(api.can_claim().await.unwrap(), Some(false));
    let refused = program.api().claim("another", PASSWORD).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::ServerAlreadyClaimed));
    // The client stayed signed in.
    assert_eq!(api.resume(&refresh).await.unwrap().id, owner.id);
    assert_eq!(seen(&api).await, before);
    assert_eq!(program.owner().await.serie_ids().await.unwrap(), [id]);
    program.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_stops_it_as_well() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    // It takes signals once it serves, just after saying that it listens.
    program.api().can_claim().await.unwrap();
    program.signal("INT");
    let (status, console) = program.ended().await;
    assert!(status.success(), "{status}: {console}");
    assert!(console.contains("shutting down"), "{console}");
}

/// The upload of chapter 1 of a serie: the head of its request, with these headers besides, and its body.
fn upload(program: &Program, token: &str, serie: i64, archive: &[u8], headers: &str) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    for (name, value) in [("SerieId", serie.to_string()), ("Number", "1".to_owned())] {
        let field = format!("--part\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n");
        body.extend(field.into_bytes());
    }
    body.extend(b"--part\r\nContent-Disposition: form-data; name=\"file\"; filename=\"chapter.cbz\"\r\n\r\n");
    body.extend(archive);
    body.extend(b"\r\n--part--\r\n");
    let head = format!(
        "POST /api/chapters HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: multipart/form-data; boundary=part\r\nContent-Length: {}\r\n{headers}\r\n",
        program.address,
        body.len()
    );
    (head, body)
}

/// The file of chapter 1, over HTTP, from the program started again.
async fn first_chapter(data: &Path, serie: i64) -> Vec<u8> {
    let program = Program::start(data).await;
    let api = program.owner().await;
    let chapters = api.serie_chapter_ids(serie).await.unwrap();
    assert_eq!(chapters.len(), 1);
    api.chapter_archive(chapters[0]).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_under_way_at_the_stop_is_finished() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let (_, serie) = program.owner_with_serie(&folder).await;
    let sent = archive(2, 100_000);
    let token = program.token().await;
    let (head, body) = upload(&program, &token, serie, &sent, "Expect: 100-continue\r\n");
    let (first, last) = body.split_at(body.len() / 2);
    let mut stream = program.connect().await;
    stream.write_all(head.as_bytes()).await.unwrap();
    // The server says so once it reads the body.
    assert!(read_head(&mut stream).await.starts_with("HTTP/1.1 100 "));
    stream.write_all(first).await.unwrap();

    program.signal("TERM");
    until("the port to close", || {
        std::net::TcpStream::connect(&program.address).is_err()
    })
    .await;
    assert!(!program.has_ended(), "the upload was cut");
    stream.write_all(last).await.unwrap();
    let answer = read_to_end(&mut stream).await;
    assert!(answer.starts_with("HTTP/1.1 201 "), "{answer}");

    let (status, console) = program.ended().await;
    assert!(status.success(), "{status}: {console}");
    assert!(!console.contains("still running"), "{console}");
    assert!(first_chapter(&folder.data, serie).await == sent);
}

/// What the connections of a download hold is far less.
const LARGE: u64 = 128 * 1024 * 1024;

/// A download of [`LARGE`] bytes begun: the server is sending it, none of it was read.
async fn download(program: &Program, folder: &Folder) -> tokio::net::TcpStream {
    let (api, serie) = program.owner_with_serie(folder).await;
    api.upload_chapter(&chapter(serie, 1), archive(1, 0)).await.unwrap();
    // Sent as it is, whatever it holds. Without a block on the disk.
    let file = File::options()
        .write(true)
        .open(folder.serie(serie).join("1.cbz"))
        .unwrap();
    file.set_len(LARGE).unwrap();
    let id = api.serie_chapter_ids(serie).await.unwrap()[0];
    let mut stream = program.connect().await;
    let request = format!(
        "GET /api/chapters/{id}/archive HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
        program.address,
        program.token().await
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut stream).await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    stream
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_under_way_at_the_stop_is_finished() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let mut stream = download(&program, &folder).await;
    program.signal("TERM");
    until("the stop", || program.says("shutting down")).await;
    let received = tokio::time::timeout(PATIENCE, tokio::io::copy(&mut stream, &mut tokio::io::sink()))
        .await
        .expect("the download stalls")
        .unwrap();
    assert_eq!(received, LARGE);
    let (status, console) = program.ended().await;
    assert!(status.success(), "{status}: {console}");
    assert!(!console.contains("still running"), "{console}");
}

/// Takes the 30 s of the shutdown timeout.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_nobody_reads_is_dropped_at_the_shutdown_timeout() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let _stream = download(&program, &folder).await;
    program.signal("TERM");
    let asked = Instant::now();
    let (status, console) = program.ended().await;
    assert!(status.success(), "{status}: {console}");
    assert!(
        console.contains("requests still running at the shutdown timeout"),
        "{console}"
    );
    assert!(asked.elapsed() < Duration::from_secs(45), "{:?}", asked.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_without_a_request_do_not_hold_up_the_stop() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let api = Arc::new(program.owner().await);
    let _silent = program.connect().await;
    let mut kept = program.connect().await;
    let request = format!("GET /api/auth/claim HTTP/1.1\r\nHost: {}\r\n\r\n", program.address);
    kept.write_all(request.as_bytes()).await.unwrap();
    assert!(read_head(&mut kept).await.starts_with("HTTP/1.1 200 "));
    let (sender, mut events) = tokio::sync::mpsc::channel(8);
    let receiving = tokio::spawn(async move { api.receive_notifications(sender).await });
    let connected = tokio::time::timeout(PATIENCE, events.recv()).await.unwrap();
    assert!(matches!(connected, Some(Notification::Connected)));

    program.signal("TERM");
    let asked = Instant::now();
    let (status, console) = program.ended().await;
    receiving.abort();
    assert!(status.success(), "{status}: {console}");
    assert!(!console.contains("still running"), "{console}");
    // Well under the shutdown timeout.
    assert!(asked.elapsed() < Duration::from_secs(20), "{:?}", asked.elapsed());
}

/// The upload is stored but for its row, which waits for the database, when its client leaves and the stop comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_whose_client_left_is_finished_before_the_end() {
    let folder = Folder::new();
    let mut program = Program::start(&folder.data).await;
    let (_, serie) = program.owner_with_serie(&folder).await;
    // Large enough to take the database before the file is written.
    let sent = archive(2, 20_000_000);
    let token = program.token().await;
    let (head, body) = upload(&program, &token, serie, &sent, "");
    let mut stream = program.connect().await;
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let file = folder.serie(serie).join("1.cbz");
    until("the chapter to be written", || {
        file.with_added_extension("tmp").exists() || file.exists()
    })
    .await;
    let mut database = folder.database();
    database.batch_execute("BEGIN IMMEDIATE").unwrap();
    drop(stream);
    program.signal("TERM");
    until("the stop", || program.says("shutting down")).await;
    database.batch_execute("COMMIT").unwrap();

    let (status, console) = program.ended().await;
    assert!(status.success(), "{status}: {console}");
    assert!(
        console.contains(&format!("chapter 1 of serie {serie} added")),
        "{console}"
    );
    assert!(!file.with_added_extension("tmp").exists());
    assert!(first_chapter(&folder.data, serie).await == sent);
}
