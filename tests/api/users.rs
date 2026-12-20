use std::sync::Arc;

use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::limits::PasswordRulesDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserDto;
use manax_library::dto::user::UserLoginResultDto;
use manax_library::dto::user::UserRole;
use manax_library::notification::Notification;
use manax_library::password;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::login_attempts;
use manax_server::schema::users;
use serde_json::Value;
use serde_json::json;

use crate::common::{Answer, PASSWORD, Server};
use crate::push::{connect, events};

impl Server {
    pub(crate) async fn set_role(&self, user: i64, role: UserRole) {
        self.db
            .run(move |c| {
                diesel::update(users::table.find(user))
                    .set(users::role.eq(role as i32))
                    .execute(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap();
    }

    pub(crate) async fn create_user(&self, token: &str, username: &str, role: UserRole, rating: i64) -> Answer {
        let body = json!({ "username": username, "password": PASSWORD, "role": role, "ageRatingId": rating });
        self.post_json("/api/users", Some(token), body).await
    }

    pub(crate) async fn update_user(&self, token: &str, id: i64, body: Value) -> Answer {
        self.call(Method::PUT, &format!("/api/users/{id}"), Some(token), Some(body))
            .await
    }
}

#[tokio::test]
async fn users_are_created_read_updated_and_deleted() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let token = owner.access_token.as_str();
    let teen = server.rating("Teen").await;

    let created = server.create_user(token, "ann", UserRole::Admin, teen).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let ann: i64 = created.json();
    assert_eq!(created.headers[header::LOCATION], format!("/api/users/{ann}").as_str());

    let ids: Vec<i64> = server.call(Method::GET, "/api/users", Some(token), None).await.json();
    assert_eq!(ids, [owner.user.id, ann]);
    let user: UserDto = server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        (user.username.as_str(), user.role, user.age_rating_id),
        ("ann", UserRole::Admin, teen)
    );
    let permissions: Vec<Permission> = server
        .call(Method::GET, &format!("/api/users/{ann}/permissions"), Some(token), None)
        .await
        .json();
    assert!(permissions.contains(&Permission::ReadUsers) && !permissions.contains(&Permission::WriteUsers));
    assert_eq!(permissions.len(), 28);
    server.sign_in("ann", PASSWORD).await;

    server
        .create_user(token, "ann", UserRole::User, teen)
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserAlreadyExists);
    server
        .create_user(token, "boss", UserRole::Owner, teen)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    server
        .create_user(token, "lost", UserRole::User, 9999)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::AgeRatingDoesNotExist);
    server
        .post_json(
            "/api/users",
            Some(token),
            json!({ "username": "weak", "password": "weak", "role": 1, "ageRatingId": teen }),
        )
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPassword);

    let answer = server
        .update_user(token, ann, json!({ "username": "anne", "role": 1 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let user: UserDto = server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .json();
    assert_eq!(
        (user.username.as_str(), user.role, user.age_rating_id),
        ("anne", UserRole::User, teen)
    );
    server
        .update_user(token, ann, json!({ "username": "owner", "role": 1 }))
        .await
        .assert_refused(StatusCode::CONFLICT, ErrorCode::UserAlreadyExists);
    server
        .update_user(token, owner.user.id, json!({ "username": "owner", "role": 3 }))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    server
        .update_user(token, 9999, json!({ "username": "nobody", "role": 1 }))
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);

    server
        .call(
            Method::DELETE,
            &format!("/api/users/{}", owner.user.id),
            Some(token),
            None,
        )
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotDeleteSelf);
    let answer = server
        .call(Method::DELETE, &format!("/api/users/{ann}"), Some(token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    server
        .call(Method::GET, &format!("/api/users/{ann}"), Some(token), None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);
    server
        .login("anne", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
}

#[tokio::test]
async fn users_are_managed_only_below_the_callers_role() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let admin = server
        .add_user(
            "admin",
            PASSWORD,
            "Adult",
            &[
                Permission::ReadUsers,
                Permission::WriteUsers,
                Permission::DeleteUsers,
                Permission::ResetPasswords,
                Permission::WritePermissions,
            ],
        )
        .await;
    server.set_role(admin, UserRole::Admin).await;
    let peer = server.add_user("peer", PASSWORD, "Adult", &[]).await;
    server.set_role(peer, UserRole::Admin).await;
    let user = server.add_user("user", PASSWORD, "Adult", &[]).await;
    let token = server.sign_in("admin", PASSWORD).await.access_token;
    let adult = server.rating("Adult").await;

    let refused = |answer: Answer| answer.assert_refused(StatusCode::FORBIDDEN, ErrorCode::CannotSetRoleHigherThanSelf);
    refused(server.create_user(&token, "new", UserRole::Admin, adult).await);
    refused(
        server
            .update_user(&token, admin, json!({ "username": "admin", "role": 1 }))
            .await,
    );
    refused(
        server
            .update_user(&token, peer, json!({ "username": "peer", "role": 1 }))
            .await,
    );
    refused(
        server
            .update_user(&token, user, json!({ "username": "user", "role": 2 }))
            .await,
    );
    refused(
        server
            .call(
                Method::DELETE,
                &format!("/api/users/{}", owner.user.id),
                Some(&token),
                None,
            )
            .await,
    );
    refused(
        server
            .call(
                Method::POST,
                &format!("/api/users/{peer}/password-reset"),
                Some(&token),
                None,
            )
            .await,
    );
    let set_permissions = |token: &str, id: i64| {
        let (token, uri) = (token.to_owned(), format!("/api/users/{id}/permissions"));
        let server = &server;
        async move { server.call(Method::PUT, &uri, Some(&token), Some(json!([21]))).await }
    };
    for target in [owner.user.id, admin, peer] {
        refused(set_permissions(&token, target).await);
    }
    // Not even the owner edits their own: they would lose `WritePermissions` for good.
    refused(set_permissions(&owner.access_token, owner.user.id).await);
    assert_eq!(set_permissions(&token, user).await.status, StatusCode::OK);

    assert_eq!(
        server.create_user(&token, "new", UserRole::User, adult).await.status,
        StatusCode::CREATED
    );
    let answer = server
        .update_user(&token, user, json!({ "username": "renamed", "role": 1 }))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn a_password_reset_answers_a_new_password_and_ends_the_sessions() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;

    let answer = server
        .call(
            Method::POST,
            &format!("/api/users/{reader}/password-reset"),
            Some(&owner.access_token),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
        answer.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let generated = String::from_utf8(answer.body.to_vec()).unwrap();
    assert!(
        password::is_valid(&generated, &PasswordRulesDto { min_length: 14 }),
        "{generated}"
    );

    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .refresh("/api/auth/refresh", &session.refresh_token)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    server
        .login("reader", PASSWORD)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    server.sign_in("reader", &generated).await;
}

/// A password being checked while it is replaced is no longer the user's once checked.
#[tokio::test]
async fn a_password_replaced_while_it_is_checked_opens_no_session() {
    let server = Arc::new(Server::start().await);
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;
    let attempts = async |server: &Server| -> i64 {
        server
            .db
            .run(|c| login_attempts::table.count().get_result(c).map_err(DbError::from))
            .await
            .unwrap()
    };

    // A change of it: the reset answers its password, which must stay the one that works.
    let before = attempts(&server).await;
    let change = tokio::spawn({
        let server = server.clone();
        async move {
            server
                .change_password(&session.access_token, PASSWORD, "Another-horse-2")
                .await
        }
    });
    while attempts(&server).await == before {}
    let reset = server
        .call(
            Method::POST,
            &format!("/api/users/{reader}/password-reset"),
            Some(&owner.access_token),
            None,
        )
        .await;
    assert_eq!(reset.status, StatusCode::OK);
    change.await.unwrap();
    server
        .login("reader", "Another-horse-2")
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    let generated = String::from_utf8(reset.body.to_vec()).unwrap();
    server.sign_in("reader", &generated).await;

    // A sign-in: what a reset stores, stored before the check is over.
    let before = attempts(&server).await;
    let login = tokio::spawn({
        let server = server.clone();
        async move { server.login("reader", &generated).await }
    });
    while attempts(&server).await == before {}
    let tokens = server.state.tokens.clone();
    server
        .db
        .run(move |c| {
            diesel::update(users::table.find(reader))
                .set(users::password_hash.eq("replaced"))
                .execute(c)?;
            tokens.sign_out_user(c, reader).map_err(DbError::from)
        })
        .await
        .unwrap();
    login
        .await
        .unwrap()
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
}

#[tokio::test]
async fn a_permission_change_revokes_the_access_tokens_of_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);
    let mine: Vec<Permission> = server
        .call(Method::GET, "/api/me/permissions", Some(&session.access_token), None)
        .await
        .json();
    assert_eq!(mine, [Permission::ReadSeries]);

    let uri = format!("/api/users/{reader}/permissions");
    server
        .call(Method::PUT, &uri, Some(&owner.access_token), Some(json!([21, 9999])))
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPermissionData);
    server
        .call(
            Method::PUT,
            "/api/users/9999/permissions",
            Some(&owner.access_token),
            Some(json!([21])),
        )
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::UserDoesNotExist);
    server
        .call(Method::PUT, &uri, Some(&session.access_token), Some(json!([21])))
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);

    let answer = server
        .call(
            Method::PUT,
            &uri,
            Some(&owner.access_token),
            Some(json!([21, 2, 21, 81, 82])),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    let stored: Vec<Permission> = server
        .call(Method::GET, &uri, Some(&owner.access_token), None)
        .await
        .json();
    assert_eq!(stored, [Permission::ReadChapters]);

    let renewed: UserLoginResultDto = server.refresh("/api/auth/refresh", &session.refresh_token).await.json();
    server
        .call(Method::GET, "/api/series", Some(&renewed.access_token), None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
}

#[tokio::test]
async fn an_age_rating_change_revokes_the_access_tokens_of_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let session = server.sign_in("reader", PASSWORD).await;
    let adult = server.rating("Adult").await;
    let teen = server.rating("Teen").await;

    let same = json!({ "username": "reader", "role": 1, "ageRatingId": adult });
    assert_eq!(
        server.update_user(&owner.access_token, reader, same).await.status,
        StatusCode::OK
    );
    assert_eq!(server.series_status(&session.access_token).await, StatusCode::OK);

    let lower = json!({ "username": "reader", "role": 1, "ageRatingId": teen });
    assert_eq!(
        server.update_user(&owner.access_token, reader, lower).await.status,
        StatusCode::OK
    );
    server
        .call(Method::GET, "/api/series", Some(&session.access_token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    let user: UserDto = server
        .call(
            Method::GET,
            &format!("/api/users/{reader}"),
            Some(&owner.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(user.age_rating_id, teen);
}

#[tokio::test]
async fn user_events_reach_the_user_readers_and_permission_changes_the_user() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut owner_socket = connect(address, &owner.access_token).await;
    let reader_session = server.sign_in("reader", PASSWORD).await;
    let mut reader_socket = connect(address, &reader_session.access_token).await;
    let teen = server.rating("Teen").await;

    let ann: i64 = server
        .create_user(&owner.access_token, "ann", UserRole::User, teen)
        .await
        .json();
    server
        .update_user(&owner.access_token, ann, json!({ "username": "anne", "role": 1 }))
        .await;
    server
        .call(
            Method::PUT,
            &format!("/api/users/{reader}/permissions"),
            Some(&owner.access_token),
            Some(json!([11, 2])),
        )
        .await;
    server
        .call(
            Method::DELETE,
            &format!("/api/users/{ann}"),
            Some(&owner.access_token),
            None,
        )
        .await;
    for user in [owner.user.id, reader] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    let owner_events = events(&mut owner_socket).await;
    let types: Vec<_> = owner_events.iter().map(|event| event["type"].clone()).collect();
    assert_eq!(
        types,
        [json!("UserCreated"), json!("UserUpdated"), json!("UserDeleted")]
    );
    assert_eq!(owner_events[1]["payload"]["username"], json!("anne"));
    assert_eq!(owner_events[2]["payload"], json!(ann));
    assert_eq!(
        events(&mut reader_socket).await,
        [json!({ "type": "PermissionModified", "payload": [11] })]
    );
}
