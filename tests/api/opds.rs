use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_server::db::DbError;
use manax_server::schema::chapters;
use manax_server::schema::libraries;
use manax_server::schema::login_attempts;
use manax_server::schema::person_roles;
use manax_server::schema::persons;
use manax_server::schema::serie_persons;
use manax_server::schema::serie_tags;
use manax_server::schema::series;
use manax_server::schema::tags;
use serde_json::Value;
use serde_json::json;

use crate::chapters::headers;
use crate::common::{Answer, PASSWORD, Server, png};

/// An element of an OPDS document, enough to read what the tests look for.
#[derive(Debug, Default)]
pub(crate) struct Xml {
    pub(crate) name: String,
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) text: String,
    pub(crate) children: Vec<Xml>,
}

impl Xml {
    pub(crate) fn parse(document: &str) -> Xml {
        let body = document
            .strip_prefix("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n")
            .expect("an XML declaration");
        let mut stack = vec![Xml::default()];
        let mut rest = body;
        while !rest.is_empty() {
            if let Some(tag) = rest.strip_prefix("</") {
                let (name, after) = tag.split_once('>').unwrap();
                let finished = stack.pop().unwrap();
                assert_eq!(finished.name, name, "a closing tag that matches");
                stack.last_mut().expect("one root").children.push(finished);
                rest = after;
            } else if let Some(tag) = rest.strip_prefix('<') {
                let (inside, after) = tag.split_once('>').unwrap();
                let (inside, empty) = match inside.strip_suffix('/') {
                    Some(inside) => (inside, true),
                    None => (inside, false),
                };
                let (name, mut attributes) = inside.split_once(' ').unwrap_or((inside, ""));
                let mut element = Xml {
                    name: name.to_owned(),
                    ..Xml::default()
                };
                while let Some((key, after)) = attributes.split_once("=\"") {
                    let (value, after) = after.split_once('"').unwrap();
                    element.attributes.push((key.trim().to_owned(), Self::unescape(value)));
                    attributes = after;
                }
                if empty {
                    stack.last_mut().unwrap().children.push(element);
                } else {
                    stack.push(element);
                }
                rest = after;
            } else {
                let (text, after) = rest
                    .split_once('<')
                    .map_or((rest, ""), |(text, _)| (text, &rest[text.len()..]));
                stack.last_mut().unwrap().text.push_str(&Self::unescape(text));
                rest = after;
            }
        }
        assert_eq!(stack.len(), 1, "every element closed");
        stack.pop().unwrap().children.pop().expect("a root element")
    }

    pub(crate) fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&amp;", "&")
    }

    pub(crate) fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn all(&self, name: &str) -> Vec<&Xml> {
        self.children.iter().filter(|child| child.name == name).collect()
    }

    pub(crate) fn one(&self, name: &str) -> &Xml {
        self.all(name).first().copied().unwrap_or_else(|| panic!("no {name}"))
    }

    pub(crate) fn link(&self, rel: &str) -> Option<&str> {
        self.all("link")
            .into_iter()
            .find(|link| link.attribute("rel") == Some(rel))
            .and_then(|link| link.attribute("href"))
    }

    pub(crate) fn entries(&self) -> Vec<&Xml> {
        self.all("entry")
    }

    pub(crate) fn titles(&self) -> Vec<&str> {
        self.entries()
            .iter()
            .map(|entry| entry.one("title").text.as_str())
            .collect()
    }
}

pub(crate) const ATOM_NAVIGATION: &str = "application/atom+xml;profile=opds-catalog;kind=navigation";
pub(crate) const ATOM_ACQUISITION: &str = "application/atom+xml;profile=opds-catalog;kind=acquisition";

pub(crate) fn basic(username: &str, password: &str) -> HeaderMap {
    use base64::Engine;
    let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    headers(&[(header::AUTHORIZATION, &format!("Basic {credentials}"))])
}

impl Server {
    pub(crate) async fn opds(&self, uri: &str, user: &str) -> Answer {
        self.call_with(Method::GET, uri, None, None, basic(user, PASSWORD))
            .await
    }

    /// A feed read as the user, its media type checked.
    pub(crate) async fn feed(&self, uri: &str, user: &str, media_type: &str) -> Xml {
        let answer = self.opds(uri, user).await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "{uri}: {}",
            String::from_utf8_lossy(&answer.body)
        );
        let content_type = answer.headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
        assert_eq!(content_type, format!("{media_type}; charset=utf-8"));
        assert_eq!(answer.headers["x-content-type-options"], "nosniff");
        let xml = Xml::parse(std::str::from_utf8(&answer.body).unwrap());
        assert_eq!(xml.name, "feed");
        xml
    }

    pub(crate) async fn insert_returning_id<F>(&self, insert: F) -> i64
    where
        F: FnOnce(&mut SqliteConnection) -> QueryResult<i64> + Send + 'static,
    {
        self.db.run(move |c| insert(c).map_err(DbError::from)).await.unwrap()
    }

    pub(crate) async fn add_shelf(&self, name: &str, series: &[i64]) -> i64 {
        let name = name.to_owned();
        let series = series.to_vec();
        self.insert_returning_id(move |c| {
            let id = diesel::insert_into(libraries::table)
                .values((libraries::name.eq(name), libraries::creation.eq(chrono::Utc::now())))
                .returning(libraries::id)
                .get_result(c)?;
            diesel::update(series::table.filter(series::id.eq_any(series)))
                .set(series::library_id.eq(id))
                .execute(c)?;
            Ok(id)
        })
        .await
    }

    pub(crate) async fn add_tag(&self, name: &str, series: &[i64]) -> i64 {
        let name = name.to_owned();
        let series = series.to_vec();
        self.insert_returning_id(move |c| {
            let id = diesel::insert_into(tags::table)
                .values((tags::name.eq(name), tags::color_argb.eq(0)))
                .returning(tags::id)
                .get_result(c)?;
            for serie in series {
                diesel::insert_into(serie_tags::table)
                    .values((serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(id)))
                    .execute(c)?;
            }
            Ok(id)
        })
        .await
    }

    /// A person with a credit on each serie in the role, named by the role's name.
    pub(crate) async fn add_credit(&self, last_name: &str, pseudonym: &str, role: &str, series: &[i64]) -> (i64, i64) {
        let (last_name, pseudonym, role) = (last_name.to_owned(), pseudonym.to_owned(), role.to_owned());
        let series = series.to_vec();
        let person = self
            .insert_returning_id(move |c| {
                diesel::insert_into(persons::table)
                    .values((
                        persons::first_name.eq("Ada"),
                        persons::last_name.eq(last_name),
                        persons::pseudonym.eq(pseudonym),
                        persons::description.eq(""),
                    ))
                    .returning(persons::id)
                    .get_result(c)
            })
            .await;
        let role_id = self
            .insert_returning_id(move |c| {
                person_roles::table
                    .filter(person_roles::name.eq(role))
                    .select(person_roles::id)
                    .first(c)
            })
            .await;
        self.insert_returning_id(move |c| {
            for serie in series {
                diesel::insert_into(serie_persons::table)
                    .values((
                        serie_persons::serie_id.eq(serie),
                        serie_persons::person_id.eq(person),
                        serie_persons::person_role_id.eq(role_id),
                    ))
                    .execute(c)?;
            }
            Ok(0)
        })
        .await;
        (role_id, person)
    }

    pub(crate) async fn describe(&self, serie: i64, description: &str, modified_days_ago: i64) {
        let description = description.to_owned();
        self.insert_returning_id(move |c| {
            diesel::update(series::table.find(serie))
                .set((
                    series::description.eq(description),
                    series::last_modification.eq(chrono::Utc::now() - chrono::Duration::days(modified_days_ago)),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
    }

    /// A user who may read everything the catalog shows.
    pub(crate) async fn add_reader(&self, name: &str, rating: &str) {
        self.add_user(
            name,
            PASSWORD,
            rating,
            &[
                Permission::ReadSeries,
                Permission::ReadChapters,
                Permission::ReadLibraries,
                Permission::ReadTags,
                Permission::ReadPersons,
                Permission::ReadAgeRatings,
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn the_catalog_is_signed_in_by_basic_authentication() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;

    let none = server.call(Method::GET, "/opds/v1.2/catalog", None, None).await;
    none.assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    assert_eq!(
        none.headers[header::WWW_AUTHENTICATE],
        "Basic realm=\"Manax\", charset=\"UTF-8\""
    );
    for credentials in [basic("owner", "wrong"), basic("nobody", PASSWORD), basic("owner", "")] {
        let answer = server
            .call_with(Method::GET, "/opds/v1.2/catalog", None, None, credentials)
            .await;
        answer.assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
        assert!(answer.headers.contains_key(header::WWW_AUTHENTICATE));
    }

    let catalog = server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    assert_eq!(
        catalog.titles(),
        [
            "Recently updated",
            "All series",
            "Libraries",
            "Tags",
            "People",
            "Age ratings"
        ]
    );
    assert_eq!(catalog.link("self"), Some("/opds/v1.2/catalog"));
    assert_eq!(catalog.link("start"), Some("/opds/v1.2/catalog"));
    let searches: Vec<&str> = catalog
        .all("link")
        .into_iter()
        .filter(|link| link.attribute("rel") == Some("search"))
        .filter_map(|link| link.attribute("href"))
        .collect();
    assert_eq!(
        searches,
        ["/opds/v1.2/opensearch.xml", "/opds/v1.2/search?q={searchTerms}"]
    );
    assert_eq!(catalog.one("author").one("name").text, "Manax");

    // A token works as well, and Basic opens nothing outside the catalog.
    let by_token = server
        .call(Method::GET, "/opds/v1.2/catalog", Some(&owner.access_token), None)
        .await;
    assert_eq!(by_token.status, StatusCode::OK);
    server
        .call_with(Method::GET, "/api/series", None, None, basic("owner", PASSWORD))
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::TokenRequired);

    // The catalog only lists what the user may read.
    server
        .add_user("narrow", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let narrow = server.feed("/opds/v1.2/catalog", "narrow", ATOM_NAVIGATION).await;
    assert_eq!(narrow.titles(), ["Recently updated", "All series"]);
}

#[tokio::test]
async fn basic_sign_in_is_recorded_and_locked_out_like_a_login() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let kinds = |server: &Server| {
        let db = server.db.clone();
        async move {
            db.run(|c| {
                login_attempts::table
                    .order(login_attempts::id)
                    .select((login_attempts::kind, login_attempts::username, login_attempts::success))
                    .load::<(String, String, bool)>(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
        }
    };

    // Remembered: the second request does not check the password again.
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;
    let attempts = kinds(&server).await;
    assert_eq!(attempts.len(), 2, "the claim, then one sign-in: {attempts:?}");
    assert_eq!(attempts[1], ("Login".to_owned(), "owner".to_owned(), true));

    for _ in 0..6 {
        server
            .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", "wrong"))
            .await
            .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    }
    let locked = server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", "wrong"))
        .await;
    locked.assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);
    assert!(locked.headers.contains_key(header::RETRY_AFTER));
}

/// The limit on names is in characters, as where users are created.
#[tokio::test]
async fn a_name_of_fifty_characters_signs_in_whatever_its_bytes() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let name = "é".repeat(50);
    server
        .add_user(&name, PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    server.sign_in(&name, PASSWORD).await;
    server.feed("/opds/v1.2/catalog", &name, ATOM_NAVIGATION).await;
}

#[tokio::test]
async fn a_changed_password_ends_the_remembered_sign_in() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server.feed("/opds/v1.2/catalog", "owner", ATOM_NAVIGATION).await;

    let new = "Another-horse-2";
    server
        .call(
            Method::PUT,
            "/api/me/password",
            Some(&owner.access_token),
            Some(json!({ "currentPassword": PASSWORD, "newPassword": new })),
        )
        .await
        .json::<Value>();
    server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", PASSWORD))
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::BadCredentials);
    let answer = server
        .call_with(Method::GET, "/opds/v1.2/catalog", None, None, basic("owner", new))
        .await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn the_open_search_description_points_to_the_search() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let answer = server.opds("/opds/v1.2/opensearch.xml", "owner").await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.headers[header::CONTENT_TYPE],
        "application/opensearchdescription+xml; charset=utf-8"
    );
    let description = Xml::parse(std::str::from_utf8(&answer.body).unwrap());
    assert_eq!(description.name, "OpenSearchDescription");
    assert_eq!(
        description.one("Url").attribute("template"),
        Some("/opds/v1.2/search?q={searchTerms}")
    );
}

#[tokio::test]
async fn series_are_listed_by_title_and_paged() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let lower = server.add_serie("aardvark", None).await;
    server.describe(lower, "About <b>aardvarks</b> & \u{1}friends", 0).await;
    server.add_serie("Zebra", None).await;
    server.add_serie("Mole", None).await;

    let all = server.feed("/opds/v1.2/series", "owner", ATOM_ACQUISITION).await;
    assert_eq!(all.titles(), ["aardvark", "Mole", "Zebra"]);
    assert_eq!(all.one("title").text, "All series");
    let first = all.entries()[0];
    assert_eq!(
        first.link("subsection"),
        Some(format!("/opds/v1.2/series/{lower}").as_str())
    );
    assert_eq!(
        first.link("http://opds-spec.org/image/thumbnail"),
        Some(format!("/opds/v1.2/series/{lower}/poster").as_str())
    );
    // What was typed is text, and what XML cannot hold is dropped.
    assert_eq!(first.one("summary").text, "About <b>aardvarks</b> & friends");
    assert_eq!(all.link("next"), None);
    assert_eq!(all.link("previous"), None);

    for number in 0..55 {
        server.add_serie(&format!("Extra {number:03}"), None).await;
    }
    let page_one = server.feed("/opds/v1.2/series", "owner", ATOM_ACQUISITION).await;
    assert_eq!(page_one.entries().len(), 50);
    assert_eq!(page_one.link("next"), Some("/opds/v1.2/series?page=2"));
    assert_eq!(page_one.link("self"), Some("/opds/v1.2/series?page=1"));
    let page_two = server.feed("/opds/v1.2/series?page=2", "owner", ATOM_ACQUISITION).await;
    assert_eq!(page_two.entries().len(), 8);
    assert_eq!(page_two.link("next"), None);
    assert_eq!(page_two.link("previous"), Some("/opds/v1.2/series?page=1"));
    assert_eq!(page_two.link("first"), Some("/opds/v1.2/series?page=1"));
    let absurd = server
        .feed("/opds/v1.2/series?page=2147483647", "owner", ATOM_ACQUISITION)
        .await;
    assert!(absurd.entries().is_empty());
    assert_eq!(
        server.opds("/opds/v1.2/series?page=abc", "owner").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn series_sort_by_what_the_reader_asks() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let old = server.add_serie("Old", None).await;
    let new = server.add_serie("New", None).await;
    let many = server.add_serie("Many", None).await;
    server.describe(old, "", 30).await;
    server.describe(new, "", 0).await;
    server.describe(many, "", 10).await;
    server.add_chapter(many, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(many, 2, &[("0.png", png(1, 1))]).await;
    server.add_chapter(new, 1, &[("0.png", png(1, 1))]).await;

    let recent = server
        .feed("/opds/v1.2/series?sort=recent", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(recent.titles(), ["New", "Many", "Old"]);
    assert_eq!(recent.one("title").text, "Recently updated");
    assert_eq!(
        recent.link("self"),
        Some("/opds/v1.2/series?page=1&sort=updated&order=desc")
    );
    let oldest = server
        .feed("/opds/v1.2/series?sort=updated&order=asc", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(oldest.titles(), ["Old", "Many", "New"]);
    let by_chapters = server
        .feed("/opds/v1.2/series?sort=chapters&order=desc", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(by_chapters.titles(), ["Many", "New", "Old"]);
    let by_title = server
        .feed("/opds/v1.2/series?sort=nonsense", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(by_title.titles(), ["Many", "New", "Old"]);
    assert_eq!(by_title.link("self"), Some("/opds/v1.2/series?page=1"));
}

#[tokio::test]
async fn titles_ignore_the_case_of_accented_letters_and_ties_follow_the_order() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    for title in ["Été", "écran", "École", "same", "Same"] {
        server.add_serie(title, None).await;
    }
    let titles = async |order: &str| {
        server
            .feed(
                &format!("/opds/v1.2/series?sort=title&order={order}"),
                "owner",
                ATOM_ACQUISITION,
            )
            .await
            .titles()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut expected = ["same", "Same", "École", "écran", "Été"];
    assert_eq!(titles("asc").await, expected);
    expected.reverse();
    assert_eq!(titles("desc").await, expected, "the same list from its end");
}

#[tokio::test]
async fn search_and_filters_narrow_the_series_and_keep_to_the_next_pages() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let one = server.add_serie("Dragon Quest", None).await;
    let two = server.add_serie("Slime", None).await;
    let three = server.add_serie("100% Dragon", None).await;
    server.describe(two, "A slime meets a dragon", 0).await;
    server.add_chapter(one, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(one, 2, &[("0.png", png(1, 1))]).await;
    let library = server.add_shelf("Shelf", &[one, two]).await;
    let tag = server.add_tag("Fantasy", &[one, three]).await;
    let (author, ada) = server.add_credit("Lovelace", "", "author", &[one]).await;
    let (artist, _) = server.add_credit("Byron", "Lord", "artist", &[one, two]).await;

    let found = server
        .feed("/opds/v1.2/search?q=dragon", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(found.titles(), ["100% Dragon", "Dragon Quest", "Slime"]);
    assert_eq!(found.one("title").text, "Search: dragon");
    assert_eq!(found.link("self"), Some("/opds/v1.2/search?page=1&q=dragon"));
    // Wildcards are text.
    let literal = server
        .feed("/opds/v1.2/search?q=100%25", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(literal.titles(), ["100% Dragon"]);
    let plus = server
        .feed("/opds/v1.2/search?q=Dragon+Quest", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(plus.titles(), ["Dragon Quest"]);

    let by_library = server
        .feed(
            &format!("/opds/v1.2/series?library={library}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_library.titles(), ["Dragon Quest", "Slime"]);
    assert_eq!(by_library.one("title").text, "Filtered series");
    let by_tag = server
        .feed(
            &format!("/opds/v1.2/series?tag={tag}&excludeLibrary={library}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_tag.titles(), ["100% Dragon"]);
    let by_credit = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{ada}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(by_credit.titles(), ["Dragon Quest"]);
    // A person asked in a role they do not have there is not enough.
    let wrong_role = server
        .feed(
            &format!("/opds/v1.2/series?person={artist}:{ada}"),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert!(wrong_role.entries().is_empty());
    let excluded = server
        .feed(
            &format!("/opds/v1.2/series?excludePerson={artist}:{}", ada + 1),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(excluded.titles(), ["100% Dragon"]);
    let two_roles = server
        .feed(
            &format!("/opds/v1.2/series?person={author}:{ada}&person={artist}:{}", ada + 1),
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(two_roles.titles(), ["Dragon Quest"]);

    let chapters = server
        .feed("/opds/v1.2/series?minChapters=2", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(chapters.titles(), ["Dragon Quest"]);
    let unread = server
        .feed("/opds/v1.2/series?read=Unread&maxChapters=0", "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(unread.titles(), ["100% Dragon", "Slime"]);
    let ongoing = server
        .feed(
            "/opds/v1.2/series?status=ongoing&excludeStatus=Completed",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(ongoing.entries().len(), 3);

    for uri in [
        "/opds/v1.2/series?library=abc",
        "/opds/v1.2/series?person=1",
        "/opds/v1.2/series?person=1:x",
        "/opds/v1.2/series?status=Nope",
        &format!("/opds/v1.2/series?{}", "tag=1&".repeat(101)),
    ] {
        server
            .opds(uri, "owner")
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidRequest);
    }
}

/// Some light novel titles pass the 200 characters a query keeps.
#[tokio::test]
async fn a_serie_is_found_by_the_whole_of_a_long_title() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let title = "Sorcerer".repeat(30);
    server.add_serie(&title, None).await;
    server.add_serie("Slime", None).await;

    let found = server
        .feed(&format!("/opds/v1.2/series?q={title}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(found.titles(), [title.as_str()]);
}

/// As the search of the API: a filter on what the caller may not read is ignored, and the feed does not repeat it.
#[tokio::test]
async fn the_filters_on_what_the_caller_may_not_read_are_ignored() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let one = server.add_serie("One", None).await;
    server.add_serie("Two", None).await;
    let library = server.add_shelf("Shelf", &[one]).await;
    let tag = server.add_tag("Fantasy", &[one]).await;
    let (role, person) = server.add_credit("Lovelace", "", "author", &[one]).await;
    let rating = server.rating("Teen").await;
    server
        .add_user("narrow", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    server.add_reader("reader", "Adult").await;

    for filter in [
        format!("library={library}"),
        format!("excludeLibrary={library}"),
        format!("tag={tag}"),
        format!("excludeTag={tag}"),
        format!("person={role}:{person}"),
        format!("excludePerson={role}:{person}"),
        format!("ageRating={rating}"),
    ] {
        let uri = format!("/opds/v1.2/series?{filter}");
        let ignored = server.feed(&uri, "narrow", ATOM_ACQUISITION).await;
        assert_eq!(ignored.titles(), ["One", "Two"], "{filter}");
        assert_eq!(ignored.one("title").text, "All series", "{filter}");
        assert_eq!(ignored.link("self"), Some("/opds/v1.2/series?page=1"), "{filter}");
        let filtered = server.feed(&uri, "reader", ATOM_ACQUISITION).await;
        assert!(filtered.entries().len() < 2, "{filter}");
        assert_eq!(filtered.one("title").text, "Filtered series", "{filter}");
    }
    // Neither of them may read what was read.
    for user in ["narrow", "reader"] {
        let read = server
            .feed("/opds/v1.2/series?read=Completed", user, ATOM_ACQUISITION)
            .await;
        assert_eq!(read.titles(), ["One", "Two"], "{user}");
    }
}

#[tokio::test]
async fn a_filter_is_kept_by_the_links_to_the_next_page() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    for number in 0..51 {
        server.add_serie(&format!("Match {number:02}"), None).await;
    }
    let page = server
        .feed(
            "/opds/v1.2/search?q=a%26b+c%3Dd&status=Ongoing",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(
        page.link("self"),
        Some("/opds/v1.2/search?page=1&q=a%26b%20c%3Dd&status=Ongoing")
    );
    let page = server
        .feed(
            "/opds/v1.2/series?q=Match&status=ongoing&sort=title&order=desc",
            "owner",
            ATOM_ACQUISITION,
        )
        .await;
    assert_eq!(page.titles()[0], "Match 50");
    assert_eq!(
        page.link("next"),
        Some("/opds/v1.2/series?page=2&sort=title&order=desc&q=Match&status=Ongoing")
    );
    let second = server.opds(page.link("next").unwrap(), "owner").await;
    assert_eq!(second.status, StatusCode::OK);
}

#[tokio::test]
async fn a_serie_feed_lists_its_chapters_with_the_ways_to_read_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Dragon", None).await;
    server.describe(serie, "Fire & ice", 0).await;
    let second = server.add_chapter(serie, 2, &[("0.png", png(1, 1))]).await;
    let first = server
        .add_chapter(
            serie,
            1,
            &[("0.png", png(1, 1)), ("1.png", png(1, 1)), ("2.png", png(1, 1))],
        )
        .await;
    server.add_tag("Fantasy", &[serie]).await;
    server.add_credit("Lovelace", "", "author", &[serie]).await;
    server.add_credit("Byron", "Lord", "artist", &[serie]).await;
    server
        .insert_returning_id(move |c| {
            diesel::update(chapters::table.find(second))
                .set(chapters::title.eq("The sequel <2>"))
                .execute(c)?;
            Ok(0)
        })
        .await;

    let feed = server
        .feed(&format!("/opds/v1.2/series/{serie}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(feed.one("title").text, "Dragon");
    assert_eq!(feed.one("subtitle").text, "Fire & ice");
    assert_eq!(feed.link("up"), Some("/opds/v1.2/series"));
    assert_eq!(feed.titles(), ["Chapter 1", "Chapter 2: The sequel <2>"]);
    let entry = feed.entries()[0];
    assert_eq!(entry.one("id").text, format!("urn:manax:chapter:{first}"));
    assert_eq!(
        entry.link("http://opds-spec.org/acquisition"),
        Some(format!("/opds/v1.2/chapters/{first}/archive").as_str())
    );
    let stream = entry
        .all("link")
        .into_iter()
        .find(|link| link.attribute("rel") == Some("http://vaemendis.net/opds-pse/stream"))
        .unwrap();
    assert_eq!(
        stream.attribute("href"),
        Some(format!("/opds/v1.2/chapters/{first}/pages/{{pageNumber}}").as_str())
    );
    assert_eq!(stream.attribute("pse:count"), Some("3"));
    assert_eq!(entry.one("manax:number").text, "1");
    assert!(!entry.one("published").text.is_empty());

    let authors: Vec<(String, String)> = feed
        .all("author")
        .iter()
        .map(|author| (author.one("name").text.clone(), author.one("manax:role").text.clone()))
        .collect();
    assert_eq!(
        authors,
        [
            ("Ada Lovelace".to_owned(), "author".to_owned()),
            ("Lord".to_owned(), "artist".to_owned())
        ]
    );
    let categories: Vec<(&str, Option<&str>)> = feed
        .all("category")
        .iter()
        .map(|category| (category.attribute("term").unwrap(), category.attribute("scheme")))
        .collect();
    assert_eq!(categories, [("Fantasy", None), ("Ongoing", Some("urn:manax:status"))]);

    // A chapter has a feed of its own.
    let chapter = server
        .feed(&format!("/opds/v1.2/chapters/{first}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(chapter.one("title").text, "Chapter 1");
    assert_eq!(chapter.link("up"), Some(format!("/opds/v1.2/series/{serie}").as_str()));
    assert_eq!(chapter.entries().len(), 1);

    server
        .opds("/opds/v1.2/series/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    server
        .opds("/opds/v1.2/chapters/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
}

#[tokio::test]
async fn a_serie_feed_names_tags_and_people_only_to_who_may_read_them() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Dragon", None).await;
    server.add_tag("Fantasy", &[serie]).await;
    server.add_credit("Lovelace", "", "author", &[serie]).await;
    let reading = [Permission::ReadSeries, Permission::ReadChapters];
    server.add_user("reader", PASSWORD, "Adult", &reading).await;
    server
        .add_user(
            "tags",
            PASSWORD,
            "Adult",
            &[reading.as_slice(), &[Permission::ReadTags]].concat(),
        )
        .await;
    server
        .add_user(
            "persons",
            PASSWORD,
            "Adult",
            &[reading.as_slice(), &[Permission::ReadPersons]].concat(),
        )
        .await;

    let uri = format!("/opds/v1.2/series/{serie}");
    let named = async |user: &str| {
        let feed = server.feed(&uri, user, ATOM_ACQUISITION).await;
        // A feed with no one credited is authored by `Manax`, with no role.
        let authors: Vec<String> = feed
            .all("author")
            .iter()
            .filter(|author| !author.all("manax:role").is_empty())
            .map(|author| author.one("name").text.clone())
            .collect();
        let terms: Vec<String> = feed
            .all("category")
            .iter()
            .filter(|category| category.attribute("scheme").is_none())
            .map(|category| category.attribute("term").unwrap().to_owned())
            .collect();
        (authors, terms)
    };
    assert_eq!(named("reader").await, (vec![], vec![]));
    assert_eq!(named("tags").await, (vec![], vec!["Fantasy".to_owned()]));
    assert_eq!(named("persons").await, (vec!["Ada Lovelace".to_owned()], vec![]));
    assert_eq!(
        named("owner").await,
        (vec!["Ada Lovelace".to_owned()], vec!["Fantasy".to_owned()])
    );
}

#[tokio::test]
async fn the_chapters_of_a_long_serie_are_paged() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Long", None).await;
    for number in 1..=51 {
        server.add_chapter(serie, number, &[("0.png", png(1, 1))]).await;
    }
    let first = server
        .feed(&format!("/opds/v1.2/series/{serie}"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(first.entries().len(), 50);
    assert_eq!(
        first.link("next"),
        Some(format!("/opds/v1.2/series/{serie}?page=2").as_str())
    );
    let second = server
        .feed(&format!("/opds/v1.2/series/{serie}?page=2"), "owner", ATOM_ACQUISITION)
        .await;
    assert_eq!(second.titles(), ["Chapter 51"]);
    assert_eq!(second.link("next"), None);
}

#[tokio::test]
async fn the_navigation_feeds_list_what_the_user_may_see() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let shelf = server.add_shelf("shelf", &[open]).await;
    let attic = server.add_shelf("Attic", &[adult]).await;
    let adult_rating = server.rating("Adult").await;
    server
        .insert_returning_id(move |c| {
            diesel::update(libraries::table.find(attic))
                .set(libraries::age_rating_id.eq(adult_rating))
                .execute(c)?;
            Ok(0)
        })
        .await;
    server.add_tag("zeta", &[open]).await;
    server.add_tag("Alpha", &[open]).await;
    let (role, person) = server.add_credit("Lovelace", "", "author", &[open]).await;
    server.add_credit("Hidden", "", "writer", &[adult]).await;
    server.add_reader("kid", "Everyone").await;

    let libraries = server.feed("/opds/v1.2/libraries", "owner", ATOM_NAVIGATION).await;
    assert_eq!(libraries.titles(), ["Attic", "shelf"]);
    assert_eq!(libraries.link("up"), Some("/opds/v1.2/catalog"));
    let kid = server.feed("/opds/v1.2/libraries", "kid", ATOM_NAVIGATION).await;
    assert_eq!(kid.titles(), ["shelf"]);
    let shelf_series = server
        .feed(&format!("/opds/v1.2/libraries/{shelf}"), "kid", ATOM_ACQUISITION)
        .await;
    assert_eq!(shelf_series.titles(), ["Open"]);
    assert_eq!(shelf_series.link("up"), Some("/opds/v1.2/libraries"));
    assert_eq!(
        shelf_series.link("self"),
        Some(format!("/opds/v1.2/libraries/{shelf}?page=1").as_str())
    );
    server
        .opds("/opds/v1.2/libraries/9999", "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::LibraryDoesNotExist);

    let tags = server.feed("/opds/v1.2/tags", "owner", ATOM_NAVIGATION).await;
    assert_eq!(tags.titles(), ["Alpha", "zeta"]);

    let people = server.feed("/opds/v1.2/persons", "owner", ATOM_NAVIGATION).await;
    assert_eq!(people.titles(), ["Ada Lovelace", "Ada Hidden"]);
    let people = server.feed("/opds/v1.2/persons", "kid", ATOM_NAVIGATION).await;
    assert_eq!(people.titles(), ["Ada Lovelace"]);
    let entry = people.entries()[0];
    assert_eq!(entry.one("manax:role").text, "author");
    assert_eq!(
        entry.link("subsection"),
        Some(format!("/opds/v1.2/series?person={role}:{person}").as_str())
    );

    let ratings = server.feed("/opds/v1.2/age-ratings", "kid", ATOM_NAVIGATION).await;
    assert_eq!(ratings.titles()[0], "Everyone");
    assert!(
        ratings.entries()[0]
            .link("subsection")
            .unwrap()
            .starts_with("/opds/v1.2/series?ageRating=")
    );
}

#[tokio::test]
async fn the_catalog_hides_what_the_age_rating_of_the_user_hides() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let open = server.add_serie("Open", None).await;
    let adult = server.add_serie("Adult", Some("Adult")).await;
    let hidden_chapter = server.add_chapter(adult, 1, &[("0.png", png(1, 1))]).await;
    server.add_chapter(open, 1, &[("0.png", png(1, 1))]).await;
    server.add_reader("kid", "Everyone").await;

    let list = server.feed("/opds/v1.2/series", "kid", ATOM_ACQUISITION).await;
    assert_eq!(list.titles(), ["Open"]);
    let found = server.feed("/opds/v1.2/search?q=Adult", "kid", ATOM_ACQUISITION).await;
    assert!(found.entries().is_empty());
    for uri in [
        format!("/opds/v1.2/series/{adult}"),
        format!("/opds/v1.2/series/{adult}/poster"),
    ] {
        server
            .opds(&uri, "kid")
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    }
    for uri in [
        format!("/opds/v1.2/chapters/{hidden_chapter}"),
        format!("/opds/v1.2/chapters/{hidden_chapter}/archive"),
        format!("/opds/v1.2/chapters/{hidden_chapter}/pages/0"),
    ] {
        server
            .opds(&uri, "kid")
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::ChapterDoesNotExist);
    }
}

#[tokio::test]
async fn every_part_of_the_catalog_needs_its_permissions() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
    server.add_user("none", PASSWORD, "Adult", &[]).await;
    server
        .add_user("series", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;

    let needing_series = [
        "/opds/v1.2/catalog",
        "/opds/v1.2/opensearch.xml",
        "/opds/v1.2/series",
        "/opds/v1.2/search",
        "/opds/v1.2/libraries",
        &format!("/opds/v1.2/series/{serie}"),
        &format!("/opds/v1.2/series/{serie}/poster"),
        &format!("/opds/v1.2/chapters/{chapter}"),
        &format!("/opds/v1.2/chapters/{chapter}/archive"),
        &format!("/opds/v1.2/chapters/{chapter}/pages/0"),
    ];
    for uri in needing_series {
        let answer = server.opds(uri, "none").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
    }
    // Reading the series is not enough for what lists the libraries, tags, persons, ratings or chapters.
    for uri in [
        "/opds/v1.2/libraries",
        "/opds/v1.2/tags",
        "/opds/v1.2/persons",
        "/opds/v1.2/age-ratings",
        &format!("/opds/v1.2/series/{serie}"),
        &format!("/opds/v1.2/chapters/{chapter}"),
        &format!("/opds/v1.2/chapters/{chapter}/archive"),
        &format!("/opds/v1.2/chapters/{chapter}/pages/0"),
    ] {
        let answer = server.opds(uri, "series").await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(server.opds("/opds/v1.2/series", "series").await.status, StatusCode::OK);

    // The archive is named after its serie, so reading the chapters is not enough.
    server
        .add_user("chapters", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    let archive = server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/archive"), "chapters")
        .await;
    assert_eq!(archive.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_files_are_served_to_the_readers_of_the_catalog() {
    let server = Server::start().await;
    server.sign_in("owner", PASSWORD).await;
    let serie = server.add_serie("A/B: \"Dragon\" é", None).await;
    let chapter = server
        .add_chapter(serie, 7, &[("2.png", png(2, 2)), ("1.png", png(1, 1))])
        .await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::write(folder.join("poster"), png(20, 30)).unwrap();

    let poster = server.opds(&format!("/opds/v1.2/series/{serie}/poster"), "owner").await;
    assert_eq!(poster.status, StatusCode::OK);
    assert_eq!(poster.headers[header::CONTENT_TYPE], "image/png");
    let archive = server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/archive"), "owner")
        .await;
    assert_eq!(archive.status, StatusCode::OK);
    assert_eq!(archive.headers[header::CONTENT_TYPE], "application/x-cbz");
    let disposition = archive.headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"A_B_ _Dragon_ _ - 7.cbz\""),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("filename*=UTF-8''A_B_%20_Dragon_%20%C3%A9%20-%207.cbz"),
        "{disposition}"
    );
    assert_eq!(
        archive.body.as_ref(),
        std::fs::read(folder.join("7.cbz")).unwrap().as_slice()
    );

    let page = server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/pages/0"), "owner")
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.as_ref(), png(1, 1).as_slice());
    server
        .opds(&format!("/opds/v1.2/chapters/{chapter}/pages/2"), "owner")
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PageDoesNotExist);
}

/// The age ratings feed follows the feature, as the API's list does, and so does its link in the catalog.
#[tokio::test]
async fn the_age_ratings_feed_needs_the_feature() {
    let server = Server::start().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    server
        .add_user(
            "reader",
            PASSWORD,
            "Adult",
            &[Permission::ReadSeries, Permission::ReadAgeRatings],
        )
        .await;
    let catalog_has = async || {
        let catalog = server.feed("/opds/v1.2/catalog", "reader", ATOM_NAVIGATION).await;
        catalog.titles().contains(&"Age ratings")
    };
    assert_eq!(
        server.opds("/opds/v1.2/age-ratings", "reader").await.status,
        StatusCode::OK
    );
    assert!(catalog_has().await);

    server
        .set_feature(
            &owner.access_token,
            manax_library::dto::feature::FeatureType::AgeRating,
            false,
        )
        .await;
    server
        .opds("/opds/v1.2/age-ratings", "reader")
        .await
        .assert_refused(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled);
    assert!(!catalog_has().await);
}
