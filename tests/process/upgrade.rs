//! The database of an older release, opened by this program. Its schema is made by the migrations it had, its rows are
//! those of `rows/`, up to its version.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use diesel::connection::SimpleConnection;
use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text};
use diesel_migrations::{FileBasedMigrations, MigrationHarness};
use manax_library::dto::chapter::{FIRST_SPECIAL_ID, NewSpecialChapterDto};
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::issue::IssueSerieAutomaticType;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::{SerieRelationType, Status};
use manax_library::dto::user::UserRole;
use manax_server::auth::password;
use manax_server::schema::{save_points, sessions, user_permissions, users};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::program::{Folder, PASSWORD, Program, archive, chapter, picture};

struct Release {
    /// Its last migration.
    migration: &'static str,
    rows: &'static [&'static str],
    /// How many features it had: their numbers go from 0.
    features: i32,
}

const V0_1_0: Release = Release {
    migration: "20261216100000",
    rows: &[include_str!("rows/v0.1.0.sql")],
    features: 10,
};
const V0_2_0: Release = Release {
    migration: "20261222000000",
    rows: V0_1_0.rows,
    features: 11,
};
const V0_3_0: Release = Release {
    migration: "20261224000000",
    rows: &[include_str!("rows/v0.1.0.sql"), include_str!("rows/v0.3.0.sql")],
    features: 11,
};
const V0_4_0: Release = Release {
    migration: "20261228000000",
    rows: &[
        include_str!("rows/v0.1.0.sql"),
        include_str!("rows/v0.3.0.sql"),
        include_str!("rows/v0.4.0.sql"),
    ],
    features: 12,
};

/// The tokens of the sessions left open, stored hashed.
const REFRESH: &str = "a refresh token of the older release";
const COOKIE: &str = "a-cookie-of-the-older-release";

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

/// The chapters of `rows/`: the serie, the number and the pages of each.
const CHAPTERS: [(i64, u32, usize); 6] = [(1, 0, 2), (1, 1, 3), (1, 2, 4), (2, 1, 5), (2, 3, 6), (3, 0, 7)];
const SPECIAL_PAGES: usize = 8;

fn migrations() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

/// Of a client: the only kind there was at first, without a column to tell.
fn open_session(connection: &mut SqliteConnection, token: &str) {
    let now = chrono::Utc::now();
    diesel::insert_into(sessions::table)
        .values((
            sessions::user_id.eq(1),
            sessions::token_hash.eq(hash(token)),
            sessions::created.eq(now),
            sessions::expiry.eq(now + chrono::TimeDelta::days(10)),
        ))
        .execute(connection)
        .unwrap();
}

/// The data folder and the save point of a server of this release.
fn install(folder: &Folder, release: &Release) {
    fs::create_dir(&folder.data).unwrap();
    let mut connection = folder.database();
    connection
        .batch_execute("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
        .unwrap();
    let source = FileBasedMigrations::from_path(migrations()).unwrap();
    loop {
        let applied = connection.run_next_migration(source.clone()).unwrap().to_string();
        if applied == release.migration {
            break;
        }
    }
    for rows in release.rows {
        connection.batch_execute(rows).unwrap();
    }
    diesel::update(save_points::table)
        .set(save_points::path.eq(folder.save.to_str().unwrap()))
        .execute(&mut connection)
        .unwrap();
    diesel::update(users::table)
        .set(users::password_hash.eq(password::hash(PASSWORD)))
        .execute(&mut connection)
        .unwrap();
    let mut permissions: Vec<(i64, i32)> = Permission::ALL.iter().map(|code| (1, *code as i32)).collect();
    if release.migration < "20261222" {
        // WriteFeatures, not retired yet.
        permissions.push((1, 122));
    }
    for permission in [Permission::ReadSeries, Permission::ReadChapters] {
        permissions.push((2, permission as i32));
    }
    for (user, code) in permissions {
        diesel::insert_into(user_permissions::table)
            .values((
                user_permissions::user_id.eq(user),
                user_permissions::permission.eq(code),
            ))
            .execute(&mut connection)
            .unwrap();
    }
    open_session(&mut connection, REFRESH);
    if release.has_web() {
        open_session(&mut connection, COOKIE);
        diesel::update(sessions::table.filter(sessions::token_hash.eq(hash(COOKIE))))
            .set(sessions::kind.eq(1))
            .execute(&mut connection)
            .unwrap();
    }

    for (serie, number, pages) in CHAPTERS {
        fs::create_dir_all(folder.serie(serie)).unwrap();
        fs::write(folder.serie(serie).join(format!("{number}.cbz")), archive(pages, 0)).unwrap();
    }
    fs::write(folder.serie(1).join("poster"), picture(0)).unwrap();
    if release.has_specials() {
        let file = folder.serie(1).join(format!("special-{FIRST_SPECIAL_ID}.cbz"));
        fs::write(file, archive(SPECIAL_PAGES, 0)).unwrap();
    }
    let on: Vec<_> = (0..release.features)
        .map(|key| json!({ "key": key, "value": true }))
        .collect();
    fs::write(folder.data.join("features.json"), json!(on).to_string()).unwrap();
}

impl Release {
    fn has_web(&self) -> bool {
        self.features > FeatureType::WebUi as i32
    }

    fn has_specials(&self) -> bool {
        self.features > FeatureType::SpecialChapters as i32
    }
}

fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids
}

async fn upgraded(release: &Release) {
    let folder = Folder::new();
    install(&folder, release);
    let program = Program::start(&folder.data).await;

    // Both users sign in with their password, and the client left signed in still is.
    let reader = program.api();
    let user = reader.login("reader", PASSWORD).await.unwrap();
    assert_eq!((user.id, user.role, user.age_rating_id), (2, UserRole::User, 2));
    // The others are rated above them.
    assert_eq!(sorted(reader.serie_ids().await.unwrap()), [1, 3]);
    let api = program.api();
    assert_eq!(api.resume(REFRESH).await.unwrap().username, "owner");
    let permissions: BTreeSet<_> = api.my_permissions().await.unwrap().into_iter().collect();
    assert_eq!(permissions, Permission::ALL.iter().copied().collect());
    if release.has_web() {
        let request = format!(
            "GET /web/series HTTP/1.1\r\nHost: {}\r\nCookie: manax_web_session={COOKIE}\r\nConnection: close\r\n\r\n",
            program.address
        );
        let page = program.exchange(&request).await;
        assert!(
            page.starts_with("HTTP/1.1 200 ") && page.contains("From zero"),
            "{page}"
        );
    }
    for feature in api.features().await.unwrap() {
        assert_eq!(feature.value, (feature.key as i32) < release.features, "{feature:?}");
    }

    // The series and their files.
    assert_eq!(sorted(api.serie_ids().await.unwrap()), [1, 2, 3, 4]);
    let serie = api.serie(1).await.unwrap();
    assert_eq!(
        (serie.title.as_str(), serie.description.as_str()),
        ("From zero", "Zéro, 東京")
    );
    assert_eq!((serie.status, serie.library_id), (Status::Completed, Some(1)));
    assert_eq!(serie.creation.to_rfc3339(), "2026-12-19T10:00:00+00:00");
    assert_eq!(serie.chapter_count, if release.has_specials() { 4 } else { 3 });
    assert_eq!(serie.alternative_titles[0].name, "Depuis zéro");
    assert_eq!(serie.relations[0].related_serie_id, 2);
    assert_eq!(serie.relations[0].relation_type, SerieRelationType::Sequel);
    assert_eq!(serie.similar_serie_ids, [3]);
    assert_eq!(serie.tag_ids, [1]);
    assert_eq!(serie.persons.len(), 2);
    let gap = api.serie(2).await.unwrap();
    assert_eq!((gap.age_rating_id, gap.is_age_rating_manual), (Some(4), true));
    for (serie, number, pages) in CHAPTERS {
        let chapters = api
            .chapters(&api.serie_chapter_ids(serie).await.unwrap())
            .await
            .unwrap();
        let held = chapters.iter().find(|chapter| chapter.number == Some(number)).unwrap();
        assert_eq!(held.number_of_pages as usize, pages);
        assert!(api.chapter_archive(held.id).await.unwrap() == archive(pages, 0));
    }
    assert!(api.serie_poster(1).await.unwrap() == Some(picture(0)));
    let library = api.library(2).await.unwrap();
    assert_eq!((library.name.as_str(), library.age_rating_id), ("Adults", Some(3)));
    assert_eq!(api.serie_volumes(1).await.unwrap()[0].title, "Volume 1");
    assert_eq!(api.serie_links().await.unwrap()[0].directory, "/home/owner/From zero");
    let person = &api.persons().await.unwrap()[0];
    assert_eq!((person.pseudonym.as_str(), person.series.len()), ("ONE", 2));
    assert_eq!(api.tag(1).await.unwrap().color_argb, -65536);

    // What the owner did of them.
    let reads = api.serie_reads(1).await.unwrap();
    for (chapter, page) in [(2, 2), (3, 1)] {
        assert_eq!(reads.iter().find(|read| read.chapter_id == chapter).unwrap().page, page);
    }
    let history = api.history(100, None).await.unwrap();
    assert_eq!(history.len(), 1, "what was removed from it is back");
    assert_eq!(history[0].chapter.id, 3);
    let ranks = api.my_ranks().await.unwrap();
    assert!(ranks.iter().any(|rank| (rank.serie_id, rank.rank_id) == (1, 1)));
    let categories = api.my_categories().await.unwrap();
    assert_eq!(categories[0].serie_ids, [2, 1]);
    assert_eq!(categories[1].name, "Later");

    // What the owner changed of the tables a new server fills is not filled again.
    assert_eq!(api.ranks().await.unwrap().len(), 2);
    assert_eq!(api.age_ratings().await.unwrap().len(), 4);
    assert_eq!(api.person_roles().await.unwrap().len(), 4);
    let mut types = api.reported_chapter_issue_types().await.unwrap();
    types.sort_by_key(|kind| kind.id);
    let types: Vec<_> = types.into_iter().map(|kind| kind.name).collect();
    assert_eq!(
        types,
        [
            "Missing pages",
            "Wrong order",
            "Bad quality",
            "Previous chapter's pages"
        ]
    );
    assert_eq!(api.reported_chapter_issues().await.unwrap().len(), 2);
    assert_eq!(api.reported_serie_issues().await.unwrap().len(), 1);
    let plugins = api.source_plugins().await.unwrap();
    assert_eq!((plugins.len(), plugins[0].definition.key.as_str()), (1, "example"));
    assert_eq!(api.source_links(1).await.unwrap()[0].external_id, "zero-1");

    // The issues raised by mistake for a chapter 0 are gone, the others are not.
    let problems = async || {
        let issues = api.automatic_serie_issues().await.unwrap();
        let mut problems: Vec<_> = issues.iter().map(|issue| (issue.serie_id, issue.problem)).collect();
        problems.sort_by_key(|(serie, _)| *serie);
        problems
    };
    assert_eq!(
        problems().await,
        [
            (2, IssueSerieAutomaticType::MissingChapter),
            (4, IssueSerieAutomaticType::PosterMissing)
        ]
    );
    assert_eq!(api.automatic_chapter_issues().await.unwrap()[0].chapter_id, 4);

    // It goes on from there, with what is new too.
    api.upload_chapter(&chapter(2, 2), archive(2, 0)).await.unwrap();
    let missing = IssueSerieAutomaticType::MissingChapter;
    assert!(problems().await.iter().all(|(_, problem)| *problem != missing));
    let feature = Feature {
        key: FeatureType::SpecialChapters,
        value: true,
    };
    api.set_features(&[feature]).await.unwrap();
    let mut expected = vec![1, 2, FIRST_SPECIAL_ID, 3];
    if release.has_specials() {
        assert!(api.chapter_archive(FIRST_SPECIAL_ID).await.unwrap() == archive(SPECIAL_PAGES, 0));
        let read = reads.iter().find(|read| read.chapter_id == FIRST_SPECIAL_ID).unwrap();
        assert_eq!(read.page, 5);
        expected.insert(3, FIRST_SPECIAL_ID + 1);
    }
    let special = NewSpecialChapterDto {
        serie_id: 1,
        after: Some(1),
        title: "Another".to_owned(),
        ..NewSpecialChapterDto::default()
    };
    api.upload_special_chapter(&special, archive(2, 0)).await.unwrap();
    assert_eq!(api.serie_chapter_ids(1).await.unwrap(), expected);

    program.kill();
    sound(&folder);
    // Nothing is left to migrate.
    let program = Program::start(&folder.data).await;
    assert_eq!(program.owner().await.serie_chapter_ids(1).await.unwrap(), expected);
}

/// Every migration is applied, and SQLite finds nothing to say of the database.
fn sound(folder: &Folder) {
    let mut connection = folder.database();
    let applied = connection.applied_migrations().unwrap().len();
    assert_eq!(applied, fs::read_dir(migrations()).unwrap().count());
    let count = |connection: &mut SqliteConnection, query: &str| -> i64 {
        diesel::select(sql::<BigInt>(&format!("({query})")))
            .get_result(connection)
            .unwrap()
    };
    let broken = "SELECT COUNT(*) FROM pragma_foreign_key_check";
    assert_eq!(count(&mut connection, broken), 0);
    let retired = "SELECT COUNT(*) FROM user_permissions WHERE permission IN (81, 82, 122)";
    assert_eq!(count(&mut connection, retired), 0);
    let checked: String = diesel::select(sql::<Text>("(SELECT integrity_check FROM pragma_integrity_check)"))
        .get_result(&mut connection)
        .unwrap();
    assert_eq!(checked, "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_0_1_0_is_upgraded_with_its_data() {
    upgraded(&V0_1_0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_0_2_0_is_upgraded_with_its_data() {
    upgraded(&V0_2_0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_0_3_0_is_upgraded_with_its_data() {
    upgraded(&V0_3_0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_0_4_0_is_upgraded_with_its_data() {
    upgraded(&V0_4_0).await;
}
