use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use futures_util::StreamExt;
use manax_library::dto::permission::Permission;
use manax_library::notification;
use manax_library::notification::Notification;
use manax_library::notification::NotificationType;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::hub::MAX_CONNECTIONS_PER_USER;
use manax_server::hub::Rated;
use manax_server::schema::libraries;
use manax_server::schema::serie_relations;
use manax_server::schema::serie_tags;
use manax_server::schema::series;
use manax_server::schema::similar_series;
use manax_server::schema::tags;
use manax_server::server::Limits;
use serde_json::Value;
use serde_json::json;
use std::net::SocketAddr;
use std::time::Duration;

use crate::common::{PASSWORD, Server, png};

/// A client of the push channel.
pub(crate) type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Server {
    pub(crate) async fn add_library(&self, rating: &str) -> i64 {
        let rating = self.rating(rating).await;
        self.db
            .run(move |c| {
                diesel::insert_into(libraries::table)
                    .values((
                        libraries::name.eq("Library"),
                        libraries::creation.eq(chrono::Utc::now()),
                        libraries::age_rating_id.eq(rating),
                    ))
                    .returning(libraries::id)
                    .get_result(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

pub(crate) async fn connect(address: SocketAddr, token: &str) -> Socket {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}{}", notification::PATH)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(
        next(&mut socket).await.map(|n| n.kind()),
        Some(NotificationType::Connected)
    );
    socket
}

/// The next event, `None` once the server closed the connection.
pub(crate) async fn next(socket: &mut Socket) -> Option<Notification> {
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("no message within 5 s");
        match message {
            Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => {}
        }
    }
}

/// The events up to `PersonDeleted(0)`, the marker each test ends with, as JSON for comparing.
pub(crate) async fn events(socket: &mut Socket) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = next(socket).await.expect("closed before the marker");
        if matches!(event, Notification::PersonDeleted(0)) {
            return events;
        }
        events.push(serde_json::to_value(event).unwrap());
    }
}

#[tokio::test]
async fn events_reach_exactly_the_readers_allowed_to_see_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let adult_library = server.add_library("Adult").await;
    let unrated = server.add_serie("Unrated", None).await;
    let teen = server.add_serie("Teen", Some("Teen")).await;
    let teen_chapter = server.add_chapter(teen, 1, &[("0.png", png(1, 1))]).await;
    server
        .db
        .run(move |c| {
            diesel::update(series::table.find(unrated))
                .set(series::library_id.eq(adult_library))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let everyone = [
        Permission::ReadSeries,
        Permission::ReadChapters,
        Permission::ReadPersons,
    ];
    let kid_id = server.add_user("kid", PASSWORD, "Everyone", &everyone).await;
    let adult_id = server
        .add_user(
            "adult",
            PASSWORD,
            "Adult",
            &[everyone.as_slice(), &[Permission::ReadUsers]].concat(),
        )
        .await;
    let other_id = server.add_user("other", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let mut kid = connect(address, &server.sign_in("kid", PASSWORD).await.access_token).await;
    let mut adult = connect(address, &server.sign_in("adult", PASSWORD).await.access_token).await;
    let mut other = connect(address, &server.sign_in("other", PASSWORD).await.access_token).await;

    server.hub.notify(
        Audience::Permission(Permission::ReadUsers),
        Notification::UserDeleted(99),
    );
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadSeries,
            content: Rated::Serie(teen),
            hidden: None,
        },
        Notification::PosterUpdated(teen),
    );
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadChapters,
            content: Rated::Chapter(teen_chapter),
            hidden: None,
        },
        Notification::ChapterRemoved(teen_chapter),
    );
    // Gone: nothing goes out.
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadSeries,
            content: Rated::Serie(9999),
            hidden: None,
        },
        Notification::BannerUpdated(9999),
    );
    server.hub.series_updated(vec![teen, unrated]);
    server.hub.notify(Audience::User(kid_id), Notification::ReadDeleted(1));
    for user in [kid_id, adult_id, other_id] {
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    }

    // The series of one update go out in id order.
    let kid_events = events(&mut kid).await;
    let adult_events = events(&mut adult).await;
    let types = |events: &[Value]| events.iter().map(|e| e["type"].clone()).collect::<Vec<_>>();
    assert_eq!(types(&kid_events), ["SerieUpdated", "SerieDeleted", "ReadDeleted"]);
    assert_eq!(kid_events[0]["payload"]["id"], json!(unrated));
    assert_eq!(kid_events[0]["payload"]["libraryId"], json!(null));
    assert_eq!(kid_events[1]["payload"], json!(teen));
    assert_eq!(
        types(&adult_events),
        [
            "UserDeleted",
            "PosterUpdated",
            "ChapterRemoved",
            "SerieUpdated",
            "SerieUpdated"
        ]
    );
    assert_eq!(adult_events[3]["payload"]["id"], json!(unrated));
    assert_eq!(adult_events[3]["payload"]["libraryId"], json!(adult_library));
    assert_eq!(adult_events[4]["payload"]["id"], json!(teen));
    assert!(events(&mut other).await.is_empty());
}

/// A reader is pushed what the routes give them, nothing more: with links to hidden series, a hidden tag and a hidden
/// library to leave out.
#[tokio::test]
async fn series_and_tags_are_pushed_as_the_routes_give_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let adult_library = server.add_library("Adult").await;
    let serie = server.add_serie("Serie", None).await;
    let teen = server.add_serie("Teen", Some("Teen")).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let (teen_rating, adult_rating) = (server.rating("Teen").await, server.rating("Adult").await);
    let tag = server
        .db
        .run(move |c| {
            diesel::update(series::table.find(serie))
                .set(series::library_id.eq(adult_library))
                .execute(c)?;
            let tag: i64 = diesel::insert_into(tags::table)
                .values((
                    tags::name.eq("Tag"),
                    tags::color_argb.eq(-1),
                    tags::age_rating_id.eq(teen_rating),
                ))
                .returning(tags::id)
                .get_result(c)?;
            let hidden: i64 = diesel::insert_into(tags::table)
                .values((
                    tags::name.eq("Adult tag"),
                    tags::color_argb.eq(-1),
                    tags::age_rating_id.eq(adult_rating),
                ))
                .returning(tags::id)
                .get_result(c)?;
            for (serie, tag) in [(serie, tag), (serie, hidden), (teen, tag), (adult, tag)] {
                diesel::insert_into(serie_tags::table)
                    .values((serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(tag)))
                    .execute(c)?;
            }
            for other in [teen, adult] {
                diesel::insert_into(serie_relations::table)
                    .values((
                        serie_relations::serie_id.eq(serie),
                        serie_relations::related_serie_id.eq(other),
                        serie_relations::relation_type.eq(1),
                    ))
                    .execute(c)?;
                diesel::insert_into(similar_series::table)
                    .values((
                        similar_series::serie_id.eq(other),
                        similar_series::similar_serie_id.eq(serie),
                    ))
                    .execute(c)?;
            }
            Ok::<_, DbError>(tag)
        })
        .await
        .unwrap();
    let address = server.listen().await;

    // Per reader: the links, tags and library left of the serie, and the series of the tag.
    for (name, others, tag_count, library, tagged) in [
        ("Everyone", vec![], 0, None, None),
        ("Teen", vec![teen], 1, None, Some(vec![serie, teen])),
        (
            "Adult",
            vec![teen, adult],
            2,
            Some(adult_library),
            Some(vec![serie, teen, adult]),
        ),
    ] {
        let readers = [Permission::ReadSeries, Permission::ReadTags];
        let user = server.add_user(name, PASSWORD, name, &readers).await;
        let token = server.sign_in(name, PASSWORD).await.access_token;
        let mut socket = connect(address, &token).await;
        server.hub.series_updated(vec![serie]);
        server.hub.tag_updated(tag);
        server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
        let events = events(&mut socket).await;

        let read = server.serie(&token, serie).await;
        assert_eq!(
            read.relations.iter().map(|r| r.related_serie_id).collect::<Vec<_>>(),
            others,
            "{name}"
        );
        assert_eq!(read.similar_serie_ids, others, "{name}");
        assert_eq!(read.tag_ids.len(), tag_count, "{name}");
        assert_eq!(read.library_id, library, "{name}");
        let tag_event = match tagged {
            Some(tagged) => {
                let read = server.tag(&token, tag).await;
                assert_eq!(read.serie_ids, tagged, "{name}");
                Notification::TagUpdated(read)
            }
            None => Notification::TagDeleted(tag),
        };
        let expected =
            [Notification::SerieUpdated(Box::new(read)), tag_event].map(|event| serde_json::to_value(event).unwrap());
        assert_eq!(events, expected, "{name}");
    }
}

/// Deleted before the event goes out: told gone, never brought back.
#[tokio::test]
async fn an_update_of_deleted_content_is_pushed_as_its_deletion() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let readers = [
        Permission::ReadSeries,
        Permission::ReadTags,
        Permission::ReadPersons,
        Permission::ReadLibraries,
    ];
    let user = server.add_user("reader", PASSWORD, "Adult", &readers).await;
    let address = server.listen().await;
    let mut socket = connect(address, &server.sign_in("reader", PASSWORD).await.access_token).await;
    server.hub.series_updated(vec![9999]);
    server.hub.tag_updated(9999);
    server.hub.notify(
        Audience::Rated {
            permission: Permission::ReadLibraries,
            content: Rated::Library(9999),
            hidden: Some(Notification::LibraryDeleted(9999)),
        },
        Notification::LibraryDeleted(1),
    );
    // Nothing for these.
    server.hub.serie_created(9999);
    server.hub.person_updated(9999);
    server.hub.notify(Audience::User(user), Notification::PersonDeleted(0));
    let expected = [
        Notification::SerieDeleted(9999),
        Notification::TagDeleted(9999),
        Notification::LibraryDeleted(9999),
    ]
    .map(|event| serde_json::to_value(event).unwrap());
    assert_eq!(events(&mut socket).await, expected);
}

#[tokio::test]
async fn signing_out_closes_the_push_connections_of_the_session() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    let address = server.listen().await;
    let first = server.sign_in("reader", PASSWORD).await;
    let second = server.sign_in("reader", PASSWORD).await;
    let mut first_socket = connect(address, &first.access_token).await;
    let mut second_socket = connect(address, &second.access_token).await;

    let answer = server
        .call(Method::POST, "/api/auth/logout", Some(&first.access_token), None)
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert!(next(&mut first_socket).await.is_none());

    server
        .hub
        .notify(Audience::User(first.user.id), Notification::PersonDeleted(0));
    assert!(events(&mut second_socket).await.is_empty());
}

#[tokio::test]
async fn the_push_channel_needs_a_valid_token() {
    let server = Server::start().await;
    let address = server.listen().await;
    let request = format!("ws://{address}{}", notification::PATH);
    let error = tokio_tungstenite::connect_async(request).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("{error}")
    };
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_user_has_a_bounded_number_of_push_connections() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let address = server.listen().await;
    let mut sockets = Vec::new();
    for _ in 0..MAX_CONNECTIONS_PER_USER {
        sockets.push(connect(address, &owner.access_token).await);
    }
    let mut request = format!("ws://{address}{}", notification::PATH)
        .into_client_request()
        .unwrap();
    let bearer = format!("Bearer {}", owner.access_token).parse().unwrap();
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    let error = tokio_tungstenite::connect_async(request.clone()).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("{error}")
    };
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // A closed one frees its place.
    sockets.pop().unwrap().close(None).await.unwrap();
    let reconnected = async {
        loop {
            if tokio_tungstenite::connect_async(request.clone()).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), reconnected).await.unwrap();
}

#[tokio::test]
async fn a_push_connection_sending_a_large_message_is_closed() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let address = server.listen().await;
    let mut socket = connect(address, &owner.access_token).await;
    socket.send(Message::text("a".repeat(8 * 1024))).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), next(&mut socket))
        .await
        .unwrap();
    assert!(closed.is_none());
}

/// A client sending its headers slowly, or leaving its connection idle, does not keep it open.
#[tokio::test]
async fn connections_close_when_headers_are_late() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = Server::start().await;
    let limits = Limits {
        header_read_timeout: Duration::from_millis(300),
        ..Limits::default()
    };
    let address = server.listen_with(limits).await;
    let closed = |mut stream: tokio::net::TcpStream| async move {
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest))
            .await
            .expect("closed by the server")
            .ok();
        rest
    };

    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /api/auth/claim HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    closed(stream).await;

    // Not enough to tell HTTP/1 from HTTP/2: nothing, then the start of the HTTP/2 preface.
    for start in [b"".as_slice(), b"P", b"PRI * HT"] {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(start).await.unwrap();
        assert!(closed(stream).await.is_empty());
    }

    // Kept alive after an answer, then idle.
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /api/auth/claim HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let answer = closed(stream).await;
    assert!(
        answer.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
}

/// The listener reads the first bytes to tell the version: HTTP/2 goes on from them, however they are cut.
#[tokio::test]
async fn http_2_is_told_from_a_preface_in_pieces() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = Server::start().await;
    let mut stream = tokio::net::TcpStream::connect(server.listen().await).await.unwrap();
    stream.set_nodelay(true).unwrap();
    // The last piece ends with the empty SETTINGS frame of the client.
    for piece in [
        b"PRI * HT".as_slice(),
        b"TP/2.0\r\n\r\nSM",
        b"\r\n\r\n\0\0\0\x04\0\0\0\0\0",
    ] {
        stream.write_all(piece).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut header = [0; 9];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header))
        .await
        .expect("answered")
        .unwrap();
    assert_eq!(header[3], 4, "a SETTINGS frame: {header:?}");
}
