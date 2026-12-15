use axum::http::Method;
use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::UserCategoryDto;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};

pub(crate) const ALL_CATEGORIES: [Permission; 2] = [Permission::ReadMyCategories, Permission::WriteMyCategories];

impl Server {
    pub(crate) async fn categories(&self, token: &str) -> Vec<UserCategoryDto> {
        self.call(Method::GET, "/api/me/categories", Some(token), None)
            .await
            .json()
    }

    pub(crate) async fn add_category(&self, token: &str, name: &str) -> Answer {
        self.call(
            Method::POST,
            "/api/me/categories",
            Some(token),
            Some(json!({ "name": name })),
        )
        .await
    }

    pub(crate) async fn category_serie(&self, method: Method, token: &str, category: i64, serie: i64) -> Answer {
        self.call(
            method,
            &format!("/api/me/categories/{category}/series/{serie}"),
            Some(token),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn categories_are_created_renamed_ordered_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let first: i64 = server.add_category(token, " Favourites ").await.json();
    let second: i64 = server.add_category(token, "Later").await.json();
    let third: i64 = server.add_category(token, "Done").await.json();
    let names = |categories: Vec<UserCategoryDto>| -> Vec<(i64, String, i32)> {
        categories.into_iter().map(|c| (c.id, c.name, c.order)).collect()
    };
    assert_eq!(
        names(server.categories(token).await),
        [
            (first, "Favourites".into(), 0),
            (second, "Later".into(), 1),
            (third, "Done".into(), 2)
        ]
    );

    server
        .add_category(token, "Later")
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserCategoryAlreadyExists);
    for bad in [" ".to_owned(), "x".repeat(51)] {
        server
            .add_category(token, &bad)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    }

    let rename = async |id: i64, name: &str| {
        server
            .call(
                Method::PUT,
                &format!("/api/me/categories/{id}"),
                Some(token),
                Some(json!({ "name": name })),
            )
            .await
    };
    assert_eq!(rename(second, "Soon").await.status, StatusCode::OK);
    rename(second, "Done")
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserCategoryAlreadyExists);
    rename(second, "")
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    rename(99999, "X")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);

    let order = async |ids: Value| {
        server
            .call(Method::PUT, "/api/me/categories/order", Some(token), Some(ids))
            .await
    };
    assert_eq!(order(json!([third, first, second])).await.status, StatusCode::OK);
    assert_eq!(
        names(server.categories(token).await),
        [
            (third, "Done".into(), 0),
            (first, "Favourites".into(), 1),
            (second, "Soon".into(), 2)
        ]
    );
    for bad in [
        json!([third, first]),
        json!([third, first, first]),
        json!([third, first, second, 9]),
    ] {
        order(bad)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidUserCategoryData);
    }

    let delete = async |id: i64| {
        server
            .call(Method::DELETE, &format!("/api/me/categories/{id}"), Some(token), None)
            .await
    };
    assert_eq!(delete(first).await.status, StatusCode::NO_CONTENT);
    delete(first)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    assert_eq!(server.categories(token).await.len(), 2);
}

#[tokio::test]
async fn category_series_keep_their_order_and_hidden_ones_are_left_out() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    server.add_user("kid", PASSWORD, "Everyone", &ALL_CATEGORIES).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    let open = server.add_serie("Open", Some("Everyone")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let late = server.add_serie("Late", None).await;
    let category: i64 = server.add_category(token, "Mixed").await.json();
    for serie in [late, adult, open] {
        assert_eq!(
            server.category_serie(Method::PUT, token, category, serie).await.status,
            StatusCode::OK
        );
    }
    // Again: nothing changes, the place stays.
    assert_eq!(
        server.category_serie(Method::PUT, token, category, late).await.status,
        StatusCode::OK
    );
    assert_eq!(server.categories(token).await[0].serie_ids, [late, adult, open]);
    server
        .category_serie(Method::PUT, token, category, 99999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .category_serie(Method::PUT, token, 99999, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);

    // Another user never sees or touches it.
    assert!(server.categories(&kid).await.is_empty());
    server
        .category_serie(Method::PUT, &kid, category, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    let mine: i64 = server.add_category(&kid, "Mine").await.json();
    server
        .category_serie(Method::PUT, &kid, mine, adult)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    assert_eq!(
        server.category_serie(Method::PUT, &kid, mine, open).await.status,
        StatusCode::OK
    );
    assert_eq!(server.categories(&kid).await[0].serie_ids, [open]);
    // The kid's name may be the owner's too.
    assert_eq!(server.add_category(&kid, "Mixed").await.status, StatusCode::CREATED);

    // Removing: a serie not in it is fine, one hidden from the caller stays.
    assert_eq!(
        server
            .category_serie(Method::DELETE, token, category, adult)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server
            .category_serie(Method::DELETE, token, category, adult)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(server.categories(token).await[0].serie_ids, [late, open]);
    server
        .category_serie(Method::DELETE, token, 99999, open)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserCategoryDoesNotExist);
    // Deleting a serie or the category takes its place away, the series stay.
    server
        .call(
            Method::DELETE,
            &format!("/api/me/categories/{category}"),
            Some(token),
            None,
        )
        .await;
    assert!(server.categories(token).await.is_empty());
}

#[tokio::test]
async fn categories_need_their_permissions() {
    let server = Server::start().await;
    server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadMyCategories])
        .await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let reader = server.sign_in("reader", PASSWORD).await.access_token;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    assert!(server.categories(&reader).await.is_empty());
    assert_eq!(server.add_category(&reader, "A").await.status, StatusCode::FORBIDDEN);
    let answer = server
        .call(Method::GET, "/api/me/categories", Some(&nobody), None)
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
}
