use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::batch::BatchResultDto;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::Status;
use manax_library::notification::Notification;
use manax_server::hub::Audience;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{connect, events};

impl Server {
    pub(crate) async fn batch(&self, token: &str, path: &str, body: Value) -> Answer {
        self.call(Method::POST, path, Some(token), Some(body)).await
    }
}

/// The series the batch did not change.
fn failed(answer: Answer) -> Vec<i64> {
    let result: BatchResultDto = answer.json();
    result.failed.into_iter().map(|failure| failure.serie_id).collect()
}

#[tokio::test]
async fn whole_series_are_marked_read_and_unread() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Teen", &[Permission::WriteChapterRead])
        .await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let started = server.add_pages(first, 1, 3).await;
    let unread = server.add_pages(first, 2, 3).await;
    let other = server.add_pages(second, 1, 2).await;
    let secret = server.add_pages(hidden, 1, 2).await;
    server.add_read_at(started, reader, 1, "2020-01-01T00:00:00Z").await;

    let address = server.listen().await;
    let mut socket = connect(address, &token).await;
    let body = json!({"serieIds": [first, second, hidden, 999, first], "read": true});
    let answer = server.batch(&token, "/api/me/reads/series", body.clone()).await;
    assert_eq!(failed(answer), [hidden, 999]);
    for chapter in [started, unread] {
        assert_eq!(server.stored_read(chapter, reader).await.unwrap().0, 2);
    }
    assert_eq!(server.stored_read(other, reader).await.unwrap().0, 1);
    assert_eq!(server.stored_read(secret, reader).await, None);
    // Nothing left to mark: nothing is told.
    server.batch(&token, "/api/me/reads/series", body).await;
    server
        .batch(
            &token,
            "/api/me/reads/series",
            json!({"serieIds": [first], "read": false}),
        )
        .await;
    assert_eq!(server.stored_read(started, reader).await, None);
    assert_eq!(server.stored_read(unread, reader).await, None);
    assert!(server.stored_read(other, reader).await.is_some());
    server
        .hub
        .notify(Audience::User(reader), Notification::PersonDeleted(0));
    assert_eq!(
        events(&mut socket).await,
        [
            json!({"type": "ReadsChanged", "payload": [first, second]}),
            json!({"type": "ReadsChanged", "payload": [first]}),
        ]
    );
}

#[tokio::test]
async fn a_batch_takes_from_one_to_its_most_series() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    for serie_ids in [Vec::new(), (1..=101).collect()] {
        server
            .batch(
                &token,
                "/api/me/reads/series",
                json!({"serieIds": serie_ids, "read": true}),
            )
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    }
    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    server
        .batch(&token, "/api/me/reads/series", json!({"serieIds": [1], "read": true}))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}

#[tokio::test]
async fn an_edit_changes_the_fields_named_alone() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.set_feature(&token, FeatureType::AgeRating, true).await;
    let manga = server.add_library("Teen").await;
    let kept = server.create_tag(&token, "Kept").await;
    let removed = server.create_tag(&token, "Removed").await;
    let added = server.create_tag(&token, "Added").await;
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    server.tag_series(first, &[kept, removed]).await;
    server.tag_series(second, &[added]).await;

    let teen = server.rating("Teen").await;
    let edit = json!({
        "serieIds": [first, second, 999], "status": 1, "library": {"libraryId": manga},
        "ageRating": {"rating": teen}, "addTagIds": [added], "removeTagIds": [removed],
    });
    let answer = server.batch(&token, "/api/series/batch/edit", edit).await;
    assert_eq!(failed(answer), [999]);
    for (id, title, tags) in [(first, "First", vec![kept, added]), (second, "Second", vec![added])] {
        let serie = server.serie(&token, id).await;
        assert_eq!((serie.title.as_str(), serie.status), (title, Status::Completed));
        assert_eq!((serie.library_id, serie.age_rating_id), (Some(manga), Some(teen)));
        assert!(serie.is_age_rating_manual);
        let mut tags = tags;
        tags.sort_unstable();
        assert_eq!(server.tags_of(id).await, tags);
    }

    // Back to automatic, out of the library, the status left as it is.
    let edit = json!({"serieIds": [first], "library": {"libraryId": null}, "ageRating": "automatic"});
    assert!(failed(server.batch(&token, "/api/series/batch/edit", edit).await).is_empty());
    let serie = server.serie(&token, first).await;
    assert_eq!((serie.library_id, serie.age_rating_id), (None, None));
    assert!(!serie.is_age_rating_manual);
    assert_eq!(serie.status, Status::Completed);
}

#[tokio::test]
async fn an_edit_with_an_unknown_target_changes_nothing() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    for (edit, status, code) in [
        (json!({}), StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest),
        (
            json!({"library": {"libraryId": 9}}),
            StatusCode::NOT_FOUND,
            ErrorCode::LibraryDoesNotExist,
        ),
        (
            json!({"addTagIds": [9]}),
            StatusCode::NOT_FOUND,
            ErrorCode::TagDoesNotExist,
        ),
        (
            json!({"ageRating": {"rating": 99}}),
            StatusCode::NOT_FOUND,
            ErrorCode::AgeRatingDoesNotExist,
        ),
    ] {
        let mut edit = edit;
        edit["serieIds"] = json!([serie]);
        if code != ErrorCode::InvalidRequest {
            edit["status"] = json!(1);
        }
        server
            .batch(&token, "/api/series/batch/edit", edit)
            .await
            .assert_refused(status, code);
    }
    assert_eq!(server.serie(&token, serie).await.status, Status::Ongoing);
}

#[tokio::test]
async fn series_are_deleted_with_their_folders_and_a_held_one_is_left() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let first = server.add_serie("First", None).await;
    let held = server.add_serie("Held", None).await;
    server.add_pages(first, 1, 1).await;
    server.add_pages(held, 1, 1).await;
    let folder = server.folders.hold(held).await.unwrap();
    let answer = server
        .batch(
            &token,
            "/api/series/batch/delete",
            json!({"serieIds": [first, held, 999]}),
        )
        .await;
    let result: BatchResultDto = answer.json();
    let codes: Vec<(i64, ErrorCode)> = result.failed.iter().map(|f| (f.serie_id, f.code)).collect();
    assert_eq!(
        codes,
        [(held, ErrorCode::ServerBusy), (999, ErrorCode::SerieDoesNotExist)]
    );
    drop(folder);
    assert!(!server.save_point.join(first.to_string()).exists());
    assert!(server.save_point.join(held.to_string()).exists());
    server
        .batch(
            &token,
            "/api/series/batch/delete",
            json!({"serieIds": (1..=11).collect::<Vec<_>>()}),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn series_are_put_in_categories_and_ranked_together() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    server.set_feature(&token, FeatureType::UserCategories, true).await;
    server.set_feature(&token, FeatureType::Ranks, true).await;
    let first = server.add_serie("First", None).await;
    let second = server.add_serie("Second", None).await;
    let add: i64 = server.add_category(&token, "Add").await.json();
    let remove: i64 = server.add_category(&token, "Remove").await.json();
    let left: i64 = server.add_category(&token, "Left").await.json();
    server.category_serie(Method::PUT, &token, remove, first).await;
    server.category_serie(Method::PUT, &token, left, second).await;
    server.category_serie(Method::PUT, &token, add, first).await;

    let body = json!({"serieIds": [first, second, 999], "addCategoryIds": [add], "removeCategoryIds": [remove]});
    let answer = server.batch(&token, "/api/me/categories/series", body).await;
    assert_eq!(failed(answer), [999]);
    let series: Vec<Vec<i64>> = server
        .categories(&token)
        .await
        .into_iter()
        .map(|category| category.serie_ids)
        .collect();
    assert_eq!(series, [vec![first, second], vec![], vec![second]]);
    let body = json!({"serieIds": [first], "addCategoryIds": [999]});
    server
        .batch(&token, "/api/me/categories/series", body)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);

    let rank = server.ranks(&token).await[0].id;
    let body = json!({"serieIds": [first, second], "rankId": rank});
    assert!(failed(server.batch(&token, "/api/me/ranks/series", body).await).is_empty());
    assert_eq!(server.my_ranks(&token).await, [(first, rank), (second, rank)]);
    let body = json!({"serieIds": [second, 999], "rankId": null});
    assert_eq!(failed(server.batch(&token, "/api/me/ranks/series", body).await), [999]);
    assert_eq!(server.my_ranks(&token).await, [(first, rank)]);
    server
        .batch(
            &token,
            "/api/me/ranks/series",
            json!({"serieIds": [first], "rankId": 999}),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::RankDoesNotExist);
}
