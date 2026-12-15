use axum::http::Method;
use axum::http::StatusCode;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_server::db::DbError;
use manax_server::schema::libraries;

use crate::common::{PASSWORD, Server, png};

impl Server {
    pub(crate) async fn add_named_library(&self, name: &str, rating: &str) -> i64 {
        let rating = self.rating(rating).await;
        let name = name.to_owned();
        self.db
            .run(move |c| {
                diesel::insert_into(libraries::table)
                    .values((
                        libraries::name.eq(name),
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

    pub(crate) async fn add_user_rank(&self, user_id: i64, serie_id: i64, value: i64) {
        use manax_server::schema::{ranks, user_ranks};
        self.db
            .run(move |c| {
                let rank: i64 = ranks::table.filter(ranks::value.eq(value)).select(ranks::id).first(c)?;
                diesel::insert_into(user_ranks::table)
                    .values((
                        user_ranks::user_id.eq(user_id),
                        user_ranks::serie_id.eq(serie_id),
                        user_ranks::rank_id.eq(rank),
                    ))
                    .execute(c)?;
                Ok::<_, DbError>(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn stats_count_what_the_caller_may_see() {
    use manax_library::dto::stats::{ServerStatsDto, UserStatsDto};

    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_named_library("Open", "Everyone").await;
    let hidden = server.add_named_library("Hidden", "Adult").await;
    let a = server.add_serie("A", None).await;
    let b = server.add_serie("B", None).await;
    let c = server.add_serie("C", None).await;
    let d = server.add_serie("D", Some("Adult")).await;
    server.put_in_library(a, open).await;
    server.put_in_library(b, hidden).await;
    let a1 = server
        .add_chapter(a, 1, &[("0.png", png(1, 1)), ("1.png", png(1, 1))])
        .await;
    server.add_chapter(a, 2, &[("0.png", png(1, 1))]).await;
    let b1 = server.add_chapter(b, 1, &[("0.png", png(1, 1))]).await;
    let d1 = server.add_chapter(d, 1, &[("0.png", png(1, 1))]).await;
    let kid_id = server
        .add_user(
            "kid",
            PASSWORD,
            "Everyone",
            &[Permission::ReadSelfStats, Permission::ReadServerStats],
        )
        .await;
    server.add_read(a1, kid_id, 1).await;
    server.add_read(b1, kid_id, 0).await;
    server.add_read(d1, kid_id, 0).await;
    server.add_user_rank(kid_id, a, 10).await;
    server.add_user_rank(kid_id, d, 10).await;
    let kid = server.sign_in("kid", PASSWORD).await.access_token;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;

    let own: UserStatsDto = server.call(Method::GET, "/api/me/stats", Some(&kid), None).await.json();
    assert_eq!(
        (own.series_total, own.series_completed, own.series_in_progress),
        (3, 1, 1)
    );
    assert_eq!(own.series_remaining(), 1);
    assert_eq!(
        (own.chapters_total, own.chapters_read, own.chapters_remaining()),
        (3, 2, 1)
    );
    assert_eq!(own.reading_time, "00:00:00");
    assert_eq!(own.ranks.len(), 1);
    assert_eq!(own.ranks[0].count, 1);
    assert_eq!(own.ranks[0].rank.value, 10);
    let mut read_chapters: Vec<i64> = own.reads.iter().map(|read| read.chapter_id).collect();
    read_chapters.sort();
    assert_eq!(read_chapters, [a1, b1]);

    let server_stats: ServerStatsDto = server.call(Method::GET, "/api/stats", Some(&kid), None).await.json();
    assert_eq!((server_stats.series, server_stats.chapters), (4, 4));
    assert_eq!(server_stats.series_in_libraries.len(), 2);
    assert_eq!(server_stats.series_in_libraries["Open"], 1);
    assert_eq!(server_stats.series_in_libraries["No library"], 2);
    assert_eq!(server_stats.never_read_serie_ids, [c]);
    assert_eq!((server_stats.users, server_stats.active_users), (3, 3));
    assert_eq!(server_stats.inactive_users(), 0);
    assert!(server_stats.disk_size > 0);
    assert!(server_stats.available_disk_size > 0);

    for uri in ["/api/me/stats", "/api/stats"] {
        let answer = server.call(Method::GET, uri, Some(&nobody), None).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }
    let answer = server.call(Method::GET, "/api/stats", None, None).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}
