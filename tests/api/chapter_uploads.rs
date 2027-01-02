use axum::body::Body;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::ImageFormat;
use manax_server::db::DbError;
use manax_server::schema::{chapters, every_chapter, special_chapters};
use serde_json::Value;
use std::io::Write;
use std::time::Duration;

use crate::common::{Answer, PASSWORD, Server};
use crate::uploads::picture;

/// A `POST` of a chapter's form, the archive holding these pages.
pub(crate) async fn post_chapter(
    server: &Server,
    uri: &str,
    token: &str,
    fields: &[(&str, String)],
    pages: usize,
) -> Answer {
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
pub(crate) async fn chapter_with_pages(
    server: &Server,
    serie: i64,
    pages: i64,
) -> (i64, chrono::DateTime<chrono::Utc>) {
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

#[tokio::test]
async fn a_serie_rated_above_the_caller_takes_no_chapter_of_theirs() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    server.set_feature(&owner, FeatureType::SpecialChapters, true).await;
    server
        .add_user("teen", PASSWORD, "Teen", &[Permission::UploadChapter])
        .await;
    let teen = server.sign_in("teen", PASSWORD).await.access_token;
    let serie = server.add_serie("Hidden", Some("Adult")).await;
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let numbered = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    let special = [("SerieId", serie.to_string()), ("Title", "Bonus".to_owned())];
    for (uri, fields) in [("/api/chapters", &numbered), ("/api/chapters/specials", &special)] {
        let added = post_chapter(&server, uri, &owner, fields, 2).await;
        assert_eq!(added.status, StatusCode::CREATED, "{uri}");
    }
    let special_id: i64 = server
        .db
        .run(|c| {
            special_chapters::table
                .select(special_chapters::id)
                .first(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();

    // An archive without a page too: a hidden serie is not told from an unknown one. Nor is a number it has.
    for pages in [0, 3] {
        for (uri, fields, code) in [
            ("/api/chapters", &numbered, ErrorCode::SerieDoesNotExist),
            ("/api/chapters/specials", &special, ErrorCode::SerieDoesNotExist),
            ("/api/chapters/replacements", &numbered, ErrorCode::ChapterDoesNotExist),
            (
                format!("/api/chapters/specials/{special_id}/replacement").as_str(),
                &special,
                ErrorCode::ChapterDoesNotExist,
            ),
        ] {
            post_chapter(&server, uri, &teen, fields, pages)
                .await
                .assert_refused(StatusCode::NOT_FOUND, code);
        }
    }
    let stored: Vec<i64> = server
        .db
        .run(|c| {
            every_chapter::table
                .select(every_chapter::number_of_pages)
                .load(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(stored, [2, 2]);
}

/// Files that take long to write, all at once: a pipe nobody reads yet stands where each is written.
#[cfg(unix)]
#[tokio::test]
async fn chapters_being_written_leave_the_database_to_the_other_requests() {
    // As many as the pool has connections.
    const UPLOADS: usize = 8;
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let (mut uploads, mut pipes) = (tokio::task::JoinSet::new(), Vec::new());
    let server = std::sync::Arc::new(server);
    for index in 0..UPLOADS {
        let serie = server.add_serie(&format!("Serie {index}"), None).await;
        let folder = server.save_point.join(serie.to_string());
        std::fs::create_dir_all(&folder).unwrap();
        let pipe = folder.join("1.cbz.tmp");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        pipes.push(pipe);
        let (server, owner) = (server.clone(), owner.clone());
        uploads.spawn(async move {
            let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
            post_chapter(&server, "/api/chapters", &owner, &fields, 1).await.status
        });
    }
    // Long enough for all of them to be writing.
    let early = tokio::time::timeout(Duration::from_secs(1), uploads.join_next()).await;
    let answered = tokio::time::timeout(
        Duration::from_secs(5),
        server.call(Method::GET, "/api/series", Some(&owner), None),
    )
    .await;
    // Read to their end, or the uploads never do.
    for pipe in pipes {
        tokio::task::spawn_blocking(move || std::fs::read(pipe).unwrap())
            .await
            .unwrap();
    }

    assert!(early.is_err(), "an upload ended before its file was written");
    assert_eq!(answered.expect("no connection left").status, StatusCode::OK);
    // A pipe cannot be flushed to a disk: the write failed, and leaves no chapter without its file.
    while let Some(status) = uploads.join_next().await {
        assert_eq!(status.unwrap(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    let left: Vec<i64> = server
        .call(Method::GET, "/api/chapters", Some(&owner), None)
        .await
        .json();
    assert!(left.is_empty());
}

/// Puts a folder where the file of the chapter goes, so that it can be written but not put in place.
fn block(file: &std::path::Path) {
    let _ = std::fs::remove_file(file);
    std::fs::create_dir_all(file.join("in the way")).unwrap();
}

#[tokio::test]
async fn a_chapter_whose_file_cannot_be_put_in_place_is_not_added() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let folder = server.save_point.join(serie.to_string());
    let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    block(&folder.join("1.cbz"));

    let refused = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(refused.status, StatusCode::INTERNAL_SERVER_ERROR);
    let chapters = server.call(Method::GET, "/api/chapters", Some(&token), None).await;
    assert!(chapters.json::<Vec<i64>>().is_empty());
    assert!(!folder.join("1.cbz.tmp").exists());

    // Nothing is left that would refuse it the next time.
    std::fs::remove_dir_all(folder.join("1.cbz")).unwrap();
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 1).await;
    assert_eq!(added.status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_replacement_whose_file_cannot_be_put_in_place_changes_nothing() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 2).await;
    assert_eq!(added.status, StatusCode::CREATED);
    let before = chapter_with_pages(&server, serie, 2).await;
    block(&folder.join("1.cbz"));

    let refused = post_chapter(&server, "/api/chapters/replacements", &token, &fields, 3).await;
    assert_eq!(refused.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(chapter_with_pages(&server, serie, 2).await, before);
    assert!(!folder.join("1.cbz.tmp").exists());
}

#[tokio::test]
async fn a_replacement_the_database_does_not_take_keeps_the_file() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let fields = [("SerieId", serie.to_string()), ("Number", "1".to_owned())];
    let added = post_chapter(&server, "/api/chapters", &token, &fields, 2).await;
    assert_eq!(added.status, StatusCode::CREATED);
    let before = std::fs::read(folder.join("1.cbz")).unwrap();
    server
        .db
        .run(|c| {
            diesel::sql_query("CREATE TRIGGER refuse BEFORE UPDATE ON chapters BEGIN SELECT RAISE(ABORT, 'no'); END")
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();

    let refused = post_chapter(&server, "/api/chapters/replacements", &token, &fields, 3).await;
    assert_eq!(refused.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        std::fs::read(folder.join("1.cbz")).unwrap() == before,
        "the file was replaced"
    );
    chapter_with_pages(&server, serie, 2).await;
    assert!(!folder.join("1.cbz.tmp").exists());
}
