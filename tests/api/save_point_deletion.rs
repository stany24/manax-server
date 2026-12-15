use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::save_point::SavePointDeletionDto;
use manax_library::dto::save_point::SavePointDeletionPreviewDto;
use manax_library::notification::Notification;
use serde_json::json;
use std::path::PathBuf;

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
