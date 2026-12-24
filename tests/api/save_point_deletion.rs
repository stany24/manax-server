use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::save_point::SavePointDeletionDto;
use manax_library::dto::save_point::SavePointDeletionPreviewDto;
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::schema::{save_points, series};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::{Answer, PASSWORD, Server, png};
use crate::push::{Socket, connect, next};

impl Server {
    /// A second save point, in a folder of its own.
    pub(crate) async fn add_save_point(&self, token: &str) -> (i64, PathBuf) {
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

    pub(crate) async fn deletion_preview(&self, token: &str, id: i64) -> SavePointDeletionPreviewDto {
        let uri = format!("/api/save-points/{id}/deletion-preview");
        self.call(Method::GET, &uri, Some(token), None).await.json()
    }

    pub(crate) async fn delete_save_point(&self, token: &str, id: i64) -> Answer {
        self.call(Method::DELETE, &format!("/api/save-points/{id}"), Some(token), None)
            .await
    }
}

/// The save point events up to the one ending the deletion.
pub(crate) async fn deletion_events(socket: &mut Socket) -> Vec<Notification> {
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

/// Waits for the copy made before the folder of the serie is held.
async fn copied(file: &Path, content: &[u8]) {
    let whole = async {
        while std::fs::read(file).ok().as_deref() != Some(content) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), whole)
        .await
        .expect("not copied");
}

fn assert_deleted(events: &[Notification]) {
    assert!(
        matches!(events.last(), Some(Notification::SavePointDeleted(_))),
        "{events:?}"
    );
}

#[tokio::test]
async fn one_deletion_runs_at_a_time() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Held", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let (other_id, _) = server.add_save_point(&token).await;
    let mut socket = connect(server.listen().await, &token).await;

    // The move waits for the folder.
    let held = server.folders.acquire(serie).await;
    let started = server.delete_save_point(&token, server.save_point_id).await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    for id in [server.save_point_id, other_id] {
        server
            .delete_save_point(&token, id)
            .await
            .assert_refused(StatusCode::CONFLICT, ErrorCode::SavePointDeletionInProgress);
        let preview = server.deletion_preview(&token, id).await;
        assert_eq!(preview.refusal, Some(ErrorCode::SavePointDeletionInProgress));
    }
    drop(held);
    assert_deleted(&deletion_events(&mut socket).await);
}

#[tokio::test]
async fn what_changes_in_a_serie_being_moved_moves_too() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Changed", None).await;
    for number in [1, 2] {
        server.add_chapter(serie, number, &[("1.png", png(10, 10))]).await;
    }
    let from = server.save_point.join(serie.to_string());
    let (_, other) = server.add_save_point(&token).await;
    let to = other.join(serie.to_string());
    let mut socket = connect(server.listen().await, &token).await;

    let held = server.folders.acquire(serie).await;
    server.delete_save_point(&token, server.save_point_id).await;
    for file in ["1.cbz", "2.cbz"] {
        copied(&to.join(file), &std::fs::read(from.join(file)).unwrap()).await;
    }
    std::fs::write(from.join("1.cbz"), "replaced").unwrap();
    std::fs::remove_file(from.join("2.cbz")).unwrap();
    std::fs::write(from.join("poster"), "added").unwrap();
    drop(held);
    assert_deleted(&deletion_events(&mut socket).await);

    assert_eq!(std::fs::read(to.join("1.cbz")).unwrap(), b"replaced");
    assert!(!to.join("2.cbz").exists());
    assert_eq!(std::fs::read(to.join("poster")).unwrap(), b"added");
    assert!(!from.exists());
}

#[tokio::test]
async fn a_serie_deleted_while_it_is_moved_leaves_no_copy() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Deleted", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let from = server.save_point.join(serie.to_string());
    let (_, other) = server.add_save_point(&token).await;
    let to = other.join(serie.to_string());
    let mut socket = connect(server.listen().await, &token).await;

    let held = server.folders.acquire(serie).await;
    server.delete_save_point(&token, server.save_point_id).await;
    copied(&to.join("1.cbz"), &std::fs::read(from.join("1.cbz")).unwrap()).await;
    let delete = move |c: &mut manax_server::db::Connection| {
        diesel::delete(series::table.find(serie))
            .execute(c)
            .map_err(DbError::from)
    };
    server.db.run(delete).await.unwrap();
    std::fs::remove_dir_all(&from).unwrap();
    drop(held);

    assert_deleted(&deletion_events(&mut socket).await);
    assert!(!to.exists());
}

/// Both have as much room, being on one disk: the first is tried first, unless the disk is written to meanwhile.
#[cfg(unix)]
#[tokio::test]
async fn a_serie_goes_to_another_save_point_when_one_does_not_take_it() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Moved", None).await;
    server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    let content = std::fs::read(server.save_point.join(format!("{serie}/1.cbz"))).unwrap();
    let (_, broken) = server.add_save_point(&token).await;
    // No folder can be made there, and nothing tells it before.
    std::os::unix::fs::symlink("/nowhere/at/all", broken.join(serie.to_string())).unwrap();
    let working = server.dir.path().join("working");
    std::fs::create_dir(&working).unwrap();
    let working_id: i64 = server
        .post_json(
            "/api/save-points",
            Some(&token),
            json!({ "path": working.to_string_lossy() }),
        )
        .await
        .json();
    let mut socket = connect(server.listen().await, &token).await;

    server.delete_save_point(&token, server.save_point_id).await;
    assert_deleted(&deletion_events(&mut socket).await);

    assert_eq!(std::fs::read(working.join(format!("{serie}/1.cbz"))).unwrap(), content);
    let load = move |c: &mut manax_server::db::Connection| {
        series::table
            .inner_join(save_points::table)
            .filter(series::id.eq(serie))
            .select(save_points::id)
            .first::<i64>(c)
            .map_err(DbError::from)
    };
    assert_eq!(server.db.run(load).await.unwrap(), working_id);
}
