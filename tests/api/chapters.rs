use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use manax_library::ErrorCode;
use manax_library::dto::chapter::ChapterDto;
use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;
use manax_server::hub::Audience;
use serde_json::json;

use crate::common::{PASSWORD, Server, png};
use crate::push::{connect, events};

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

pub(crate) fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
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
async fn titles_change_and_nothing_else() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = Some(owner.access_token.as_str());
    let uploader_id = server
        .add_user(
            "uploader",
            PASSWORD,
            "Teen",
            &[Permission::ReadChapters, Permission::UploadChapter],
        )
        .await;
    let uploader = server.sign_in("uploader", PASSWORD).await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let hidden_serie = server.add_serie("Hidden", Some("Adult")).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    let hidden = server.add_chapter(hidden_serie, 1, &[("0.png", png(1, 1))]).await;
    let one = async |id: i64| -> ChapterDto {
        server
            .call(Method::GET, &format!("/api/chapters/{id}"), token, None)
            .await
            .json()
    };
    let modified = async || -> serde_json::Value {
        let serie: serde_json::Value = server
            .call(Method::GET, &format!("/api/series/{serie}"), token, None)
            .await
            .json();
        serie["lastModification"].clone()
    };
    let set = async |token: &str, body: serde_json::Value| {
        server
            .call(Method::PUT, "/api/chapters/titles", Some(token), Some(body))
            .await
    };
    let before = one(chapter).await;
    let serie_modified = modified().await;
    let address = server.listen().await;
    let mut socket = connect(address, &uploader.access_token).await;

    set(&reader.access_token, json!([{"id": chapter, "title": "No"}]))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    let too_many: Vec<_> = (0..101).map(|id| json!({"id": id, "title": null})).collect();
    set(&uploader.access_token, json!(too_many))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::TooManyChaptersRequested);

    // The hidden and the unknown ones are left out.
    let titles = json!([
        {"id": chapter, "title": "Romance Dawn"}, {"id": hidden, "title": "Seen"}, {"id": 999, "title": "None"}
    ]);
    for _ in 0..2 {
        let answer = set(&uploader.access_token, titles.clone()).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
    }
    let named = one(chapter).await;
    assert_eq!(named.title.as_deref(), Some("Romance Dawn"));
    assert_eq!(
        (named.creation, named.last_modification),
        (before.creation, before.last_modification)
    );
    assert_eq!(modified().await, serie_modified);
    assert_eq!(one(hidden).await.title, None);

    set(&uploader.access_token, json!([{"id": chapter, "title": " "}])).await;
    let cleared = one(chapter).await;
    assert_eq!(cleared.title, None);

    server
        .hub
        .notify(Audience::User(uploader_id), Notification::PersonDeleted(0));
    // One event a change: setting the same title again sends none.
    assert_eq!(
        events(&mut socket).await,
        [
            serde_json::to_value(Notification::ChapterUpdated(named)).unwrap(),
            serde_json::to_value(Notification::ChapterUpdated(cleared)).unwrap(),
        ]
    );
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
