use axum::http::{Method, StatusCode};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{ChapterDto, FIRST_SPECIAL_ID, SpecialPlaceDto};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ContinueReadingDto, SerieProgressDto};
use manax_library::notification::Notification;
use manax_server::db::DbError;
use manax_server::hub::Audience;
use manax_server::schema::{special_chapters, special_history, special_reads};
use serde_json::{Value, json};

use crate::chapter_uploads::post_chapter;
use crate::common::{Answer, PASSWORD, Server};
use crate::opds::basic;
use crate::push::{connect, events};

impl Server {
    pub(crate) fn set_specials(&self, on: bool) {
        self.state
            .features
            .set(&[Feature {
                key: FeatureType::SpecialChapters,
                value: on,
            }])
            .unwrap();
    }

    /// Uploads a special chapter of three pages. Returns its id.
    pub(crate) async fn add_special(&self, token: &str, serie: i64, after: Option<u32>, title: &str) -> i64 {
        let mut fields = vec![("SerieId", serie.to_string()), ("Title", title.to_owned())];
        fields.extend(after.map(|after| ("After", after.to_string())));
        let added = post_chapter(self, "/api/chapters/specials", token, &fields, 3).await;
        assert_eq!(added.status, StatusCode::CREATED);
        self.db
            .run(|c| {
                special_chapters::table
                    .select(diesel::dsl::max(special_chapters::id))
                    .first::<Option<i64>>(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
            .unwrap()
    }

    async fn get_as(&self, token: &str, path: &str) -> Answer {
        self.call(Method::GET, path, Some(token), None).await
    }
}

/// A serie of the chapters 1, 2 and 3, of three pages each, the feature on.
struct Serie {
    server: Server,
    token: String,
    user: i64,
    id: i64,
    chapters: [i64; 3],
}

impl Serie {
    async fn new() -> Self {
        let server = Server::start().await;
        server.set_specials(true);
        let owner = server.sign_in("owner", PASSWORD).await;
        let (token, user) = (owner.access_token, owner.user.id);
        let id = server.add_serie("Serie", None).await;
        let mut chapters = [0; 3];
        for (index, chapter) in chapters.iter_mut().enumerate() {
            *chapter = server.add_pages(id, index as i64 + 1, 3).await;
        }
        Self {
            server,
            token,
            user,
            id,
            chapters,
        }
    }

    async fn add(&self, after: Option<u32>, title: &str) -> i64 {
        self.server.add_special(&self.token, self.id, after, title).await
    }

    async fn get(&self, path: &str) -> Answer {
        self.server.get_as(&self.token, path).await
    }

    /// The ids of its chapters, in order.
    async fn order(&self) -> Vec<i64> {
        self.get(&format!("/api/series/{}/chapters", self.id)).await.json()
    }

    async fn chapter(&self, id: i64) -> ChapterDto {
        self.get(&format!("/api/chapters/{id}")).await.json()
    }

    async fn put(&self, id: i64, title: &str, after: Option<u32>) -> Answer {
        let body = json!({ "title": title, "after": after });
        let path = format!("/api/chapters/specials/{id}");
        self.server
            .call(Method::PUT, &path, Some(&self.token), Some(body))
            .await
    }

    async fn finish(&self, chapter: i64) {
        let read = json!({ "chapterId": chapter, "page": 2, "seconds": 10 });
        assert_eq!(self.server.mark_read(&self.token, read).await.status, StatusCode::OK);
    }

    /// The chapter to continue with.
    async fn next(&self) -> Option<i64> {
        let items: Vec<ContinueReadingDto> = self.get("/api/me/continue-reading").await.json();
        items.first().map(|item| item.chapter.id)
    }

    /// The chapters and the finished ones of the progress.
    async fn progress(&self) -> (u32, u32) {
        let items: Vec<SerieProgressDto> = self.get("/api/me/progress").await.json();
        (items[0].chapters, items[0].finished)
    }

    fn file(&self, id: i64) -> std::path::PathBuf {
        self.server
            .save_point
            .join(self.id.to_string())
            .join(format!("special-{id}.cbz"))
    }
}

#[tokio::test]
async fn special_chapters_stand_between_the_numbered_ones() {
    let serie = Serie::new().await;
    let [one, two, three] = serie.chapters;
    let bonus = serie.add(Some(2), "Bonus").await;
    let second = serie.add(Some(2), "Bonus 2").await;
    let prologue = serie.add(None, "Prologue").await;
    assert_eq!(bonus, FIRST_SPECIAL_ID);
    assert_eq!(serie.order().await, [prologue, one, two, bonus, second, three]);

    let chapter = serie.chapter(second).await;
    assert_eq!((chapter.number, chapter.title.as_deref()), (None, Some("Bonus 2")));
    assert_eq!(
        chapter.special,
        Some(SpecialPlaceDto {
            after: Some(2),
            position: 1
        })
    );
    // They have no number, and count among the chapters.
    let numbers: Vec<u32> = serie
        .get(&format!("/api/series/{}/chapter-numbers", serie.id))
        .await
        .json();
    assert_eq!(numbers, [1, 2, 3]);
    let found = serie.get(&format!("/api/series/{}", serie.id)).await.json::<Value>();
    assert_eq!(found["chapterCount"], 6);

    // Their pages and archives are read as those of any chapter.
    for (path, status) in [
        ("pages/2", StatusCode::OK),
        ("pages/3", StatusCode::NOT_FOUND),
        ("archive", StatusCode::OK),
        ("page-sizes", StatusCode::OK),
    ] {
        let answer = serie.get(&format!("/api/chapters/{bonus}/{path}")).await;
        assert_eq!(answer.status, status, "{path}");
    }
}

#[tokio::test]
async fn special_chapters_are_moved_renamed_replaced_and_deleted() {
    let serie = Serie::new().await;
    let [one, two, three] = serie.chapters;
    let bonus = serie.add(Some(1), "Bonus").await;
    let other = serie.add(Some(3), "Other").await;

    assert_eq!(
        serie.put(bonus, " Moved ", Some(3)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(serie.order().await, [one, two, three, other, bonus]);
    assert_eq!(serie.chapter(bonus).await.title.as_deref(), Some("Moved"));
    // Renamed alone, it keeps its place.
    assert_eq!(
        serie.put(other, "Renamed", Some(3)).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(serie.order().await, [one, two, three, other, bonus]);
    serie
        .put(bonus, "  ", None)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidChapterData);
    serie
        .put(one, "Numbered", None)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);

    serie.finish(bonus).await;
    let path = format!("/api/chapters/specials/{bonus}/replacement");
    let replaced = post_chapter(&serie.server, &path, &serie.token, &[], 5).await;
    assert_eq!(replaced.status, StatusCode::OK);
    let chapter = serie.chapter(bonus).await;
    assert_eq!((chapter.number_of_pages, chapter.title.as_deref()), (5, Some("Moved")));
    // Finished before, it still is.
    let user = serie.user;
    let page = serie
        .server
        .db
        .run(move |c| {
            special_reads::table
                .find((bonus, user))
                .select(special_reads::page)
                .first::<i64>(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(page, 4);

    assert!(serie.file(bonus).is_file());
    let path = format!("/api/chapters/{bonus}");
    let deleted = serie.server.call(Method::DELETE, &path, Some(&serie.token), None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(!serie.file(bonus).exists());
    assert_eq!(serie.order().await, [one, two, three, other]);
    // The id of a deleted one is not used again.
    assert!(serie.add(None, "New").await > other);
}

#[tokio::test]
async fn a_special_chapter_needs_a_title_a_serie_and_the_right() {
    let serie = Serie::new().await;
    let upload = async |fields: &[(&str, String)], token: &str| {
        post_chapter(&serie.server, "/api/chapters/specials", token, fields, 1).await
    };
    let id = ("SerieId", serie.id.to_string());
    let title = ("Title", "Bonus".to_owned());
    upload(std::slice::from_ref(&id), &serie.token)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidChapterData);
    upload(std::slice::from_ref(&title), &serie.token)
        .await
        .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    upload(&[("SerieId", "999".to_owned()), title.clone()], &serie.token)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    serie
        .server
        .add_user("reader", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    let reader = serie.server.sign_in("reader", PASSWORD).await.access_token;
    let refused = upload(&[id, title], &reader).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn reading_goes_on_with_special_chapters() {
    let serie = Serie::new().await;
    let [one, two, three] = serie.chapters;
    let bonus = serie.add(Some(1), "Bonus").await;

    serie.finish(one).await;
    assert_eq!(serie.next().await, Some(bonus));
    assert_eq!(serie.progress().await, (4, 1));
    serie.finish(bonus).await;
    assert_eq!(serie.next().await, Some(two));
    assert_eq!(serie.progress().await, (4, 2));
    // The history names it, read last.
    let history: Vec<Value> = serie.get("/api/me/history").await.json();
    assert_eq!(history[0]["chapter"]["id"], bonus);
    let reads: Vec<Value> = serie.get(&format!("/api/series/{}/reads", serie.id)).await.json();
    assert_eq!(reads.len(), 2);

    // One added behind is offered once nothing is left ahead, and keeps the serie unfinished.
    let late = serie.add(None, "Late").await;
    serie.finish(two).await;
    assert_eq!(serie.next().await, Some(three));
    serie.finish(three).await;
    assert_eq!(serie.next().await, Some(late));
    let stats: Value = serie.get("/api/me/stats").await.json();
    assert_eq!(
        (
            &stats["chaptersTotal"],
            &stats["chaptersRead"],
            &stats["seriesCompleted"]
        ),
        (&json!(5), &json!(4), &json!(0))
    );
    assert_eq!(stats["readingTime"], "00:00:40");
    serie.finish(late).await;
    assert_eq!(serie.next().await, None);

    let unread = serie
        .server
        .call(
            Method::DELETE,
            &format!("/api/me/reads/{bonus}"),
            Some(&serie.token),
            None,
        )
        .await;
    assert_eq!(unread.status, StatusCode::NO_CONTENT);
    assert_eq!(serie.next().await, Some(bonus));
}

#[tokio::test]
async fn special_chapters_are_marked_with_the_others() {
    let serie = Serie::new().await;
    let [_, two, _] = serie.chapters;
    let prologue = serie.add(None, "Prologue").await;
    let bonus = serie.add(Some(2), "Bonus").await;
    let post = async |path: String, body: Option<Value>| {
        let answer = serie.server.call(Method::POST, &path, Some(&serie.token), body).await;
        assert_eq!(answer.status, StatusCode::OK);
    };
    // The prologue and the first chapter are before the second, its bonus is not.
    post(format!("/api/me/reads/before/{two}"), None).await;
    assert_eq!(serie.progress().await, (5, 2));
    post(format!("/api/me/reads/before/{bonus}"), None).await;
    assert_eq!(serie.progress().await, (5, 3));
    let body = |read: bool| Some(json!({ "serieIds": [serie.id], "read": read }));
    post("/api/me/reads/series".into(), body(true)).await;
    assert_eq!(serie.progress().await, (5, 5));
    post("/api/me/reads/series".into(), body(false)).await;
    let progress: Vec<Value> = serie.get("/api/me/progress").await.json();
    assert!(progress.is_empty());

    // The history is taken away with the serie, its time kept.
    serie.finish(prologue).await;
    let path = format!("/api/me/history/{}", serie.id);
    serie.server.call(Method::DELETE, &path, Some(&serie.token), None).await;
    assert!(serie.get("/api/me/history").await.json::<Vec<Value>>().is_empty());
    let stats: Value = serie.get("/api/me/stats").await.json();
    assert_eq!(stats["readingTime"], "00:00:10");
}

#[tokio::test]
async fn without_the_feature_special_chapters_are_hidden_and_kept() {
    let serie = Serie::new().await;
    let [one, two, three] = serie.chapters;
    let bonus = serie.add(Some(1), "Bonus").await;
    serie.finish(one).await;
    serie.finish(bonus).await;
    serie.server.set_specials(false);

    assert_eq!(serie.order().await, [one, two, three]);
    assert_eq!(serie.next().await, Some(two));
    assert_eq!(serie.progress().await, (3, 1));
    let history: Vec<Value> = serie.get("/api/me/history").await.json();
    assert_eq!(history[0]["chapter"]["id"], one);
    let found = serie.get(&format!("/api/series/{}", serie.id)).await.json::<Value>();
    assert_eq!(found["chapterCount"], 3);
    for path in ["", "/archive", "/pages/0"] {
        serie
            .get(&format!("/api/chapters/{bonus}{path}"))
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    }
    serie
        .put(bonus, "Title", None)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    let fields = [("SerieId", serie.id.to_string()), ("Title", "Bonus".to_owned())];
    post_chapter(&serie.server, "/api/chapters/specials", &serie.token, &fields, 1)
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    // Marking the serie as unread leaves their reads alone.
    let body = json!({ "serieIds": [serie.id], "read": false });
    serie
        .server
        .call(Method::POST, "/api/me/reads/series", Some(&serie.token), Some(body))
        .await;

    serie.server.set_specials(true);
    assert_eq!(serie.order().await, [one, bonus, two, three]);
    assert_eq!(serie.progress().await, (4, 1));
}

#[tokio::test]
async fn special_chapters_miss_no_number_and_go_with_their_serie() {
    let serie = Serie::new().await;
    let bonus = serie.add(Some(9), "Far").await;
    serie.finish(bonus).await;
    serie
        .server
        .state
        .features
        .set(&[Feature {
            key: FeatureType::AutomaticIssues,
            value: true,
        }])
        .unwrap();
    // Checked again after the change of a special chapter.
    serie.put(bonus, "Farther", Some(12)).await;
    let issues: Vec<Value> = serie.get("/api/issues/series/automatic").await.json();
    assert!(!issues.iter().any(|issue| issue["problem"] == 3), "{issues:?}");

    let path = format!("/api/series/{}", serie.id);
    let deleted = serie.server.call(Method::DELETE, &path, Some(&serie.token), None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let left = serie
        .server
        .db
        .run(|c| -> Result<i64, DbError> {
            let chapters: i64 = special_chapters::table.count().get_result(c)?;
            let reads: i64 = special_reads::table.count().get_result(c)?;
            let history: i64 = special_history::table.count().get_result(c)?;
            Ok(chapters + reads + history)
        })
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn special_chapters_are_told_as_chapters() {
    let serie = Serie::new().await;
    let address = serie.server.listen().await;
    let mut socket = connect(address, &serie.token).await;
    let bonus = serie.add(Some(1), "Bonus").await;
    serie.finish(bonus).await;
    serie
        .server
        .state
        .hub
        .notify(Audience::User(serie.user), Notification::PersonDeleted(0));
    let told: Vec<(Value, Value)> = events(&mut socket)
        .await
        .into_iter()
        .map(|event| (event["type"].clone(), event["payload"].clone()))
        .collect();
    let of = |kind: &str| &told.iter().find(|(name, _)| name == kind).unwrap().1;
    assert_eq!(of("ChapterAdded")["special"], json!({ "after": 1, "position": 0 }));
    assert_eq!(of("SerieUpdated")["chapterCount"], 4);
    assert_eq!(of("ReadCreated")["chapterId"], bonus);
}

#[tokio::test]
async fn the_catalog_lists_special_chapters_in_their_place() {
    let serie = Serie::new().await;
    let bonus = serie.add(Some(1), "Bonus").await;
    let get = async |path: String| {
        serie
            .server
            .call_with(Method::GET, &path, None, None, basic("owner", PASSWORD))
            .await
    };
    let feed = get(format!("/opds/v1.2/series/{}", serie.id)).await.text();
    let places: Vec<usize> = [">Chapter 1<", ">Bonus<", ">Chapter 2<"]
        .iter()
        .map(|title| feed.find(title).unwrap_or_else(|| panic!("{title} in {feed}")))
        .collect();
    assert!(places.is_sorted());
    assert!(feed.contains("<manax:special>1</manax:special>"));
    assert_eq!(
        feed.matches("<manax:number>").count(),
        3,
        "a special chapter has no number"
    );
    let alone = get(format!("/opds/v1.2/chapters/{bonus}")).await.text();
    assert!(alone.contains("<title>Bonus</title>"));
    let archive = get(format!("/opds/v1.2/chapters/{bonus}/archive")).await;
    assert!(archive.header("content-disposition").contains("Serie - Bonus.cbz"));
}

#[tokio::test]
async fn a_special_chapter_keeps_the_dates_it_had_elsewhere() {
    use manax_server::schema::series;

    let serie = Serie::new().await;
    let (id, modified) = (serie.id, "2022-01-01T00:00:00+00:00");
    let date = modified.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    serie
        .server
        .db
        .run(move |c| {
            diesel::update(series::table.find(id))
                .set(series::last_modification.eq(date))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    let fields = [
        ("SerieId", id.to_string()),
        ("After", "1".to_owned()),
        ("Title", "Bonus".to_owned()),
        ("Creation", "2020-01-02T03:04:05Z".to_owned()),
        ("LastModification", "2021-01-02T03:04:05Z".to_owned()),
    ];
    let added = post_chapter(&serie.server, "/api/chapters/specials", &serie.token, &fields, 3).await;
    assert_eq!(added.status, StatusCode::CREATED);

    let special = serie.chapter(serie.order().await[1]).await;
    assert_eq!(special.creation.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    assert_eq!(special.last_modification.to_rfc3339(), "2021-01-02T03:04:05+00:00");
    // The serie, modified since, is left alone.
    let after: chrono::DateTime<chrono::Utc> = serie
        .server
        .db
        .run(move |c| {
            series::table
                .find(id)
                .select(series::last_modification)
                .first(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(after, date);
}
