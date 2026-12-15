//! The catalog of the series as OPDS 1.2 feeds (`opds/v1.2`), for the readers that speak it
//! (KOReader, Panels, Moon+...). They sign in with HTTP Basic authentication ([`crate::auth::basic`]). Not part of the
//! JSON API: the documents are Atom ([`crate::opds`]), and the files are the API's. What the age rating of the user
//! hides stays hidden.

use axum::Router;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use diesel::dsl::sql;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text};
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::search::{ReadStatus, Search};
use manax_library::dto::serie::Status;

use super::{chapters, serie_search, series as series_routes};
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::opds::{self, ACQUISITION_TYPE, NAVIGATION_TYPE, OPEN_SEARCH_TYPE};
use crate::rate_limit::PagesPermit;
use crate::schema::{
    age_ratings, chapters as chapters_table, libraries, person_roles, persons, serie_persons, serie_tags, series, tags,
};
use crate::state::AppState;
use crate::visibility::{
    Visibility, visible_libraries, visible_serie_ids, visible_series, visible_tag_ids, visible_tags,
};

const PAGE_SIZE: i64 = 50;
/// Far beyond any catalog, and small enough for the offset of a page not to overflow.
const MAX_PAGE: i64 = 100_000;
const PAGE_TYPE: &str = "image/jpeg";
/// What a filter takes at most of each kind: far more than any user picks.
const MAX_VALUES: usize = 100;
const MAX_QUERY_LENGTH: usize = 200;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/opds/v1.2/catalog", get(catalog))
        .route("/opds/v1.2/opensearch.xml", get(open_search))
        .route("/opds/v1.2/libraries", get(libraries_feed))
        .route("/opds/v1.2/libraries/{id}", get(library_series))
        .route("/opds/v1.2/persons", get(persons_feed))
        .route("/opds/v1.2/age-ratings", get(age_ratings_feed))
        .route("/opds/v1.2/tags", get(tags_feed))
        .route("/opds/v1.2/series", get(all_series))
        .route("/opds/v1.2/search", get(search))
        .route("/opds/v1.2/series/{id}", get(serie_chapters))
        .route("/opds/v1.2/series/{id}/poster", get(series_routes::poster))
        .route("/opds/v1.2/chapters/{id}", get(chapter_feed))
        .route("/opds/v1.2/chapters/{id}/archive", get(archive))
        .route("/opds/v1.2/chapters/{id}/pages/{number}", get(chapters::page))
        // The documents hold text users typed: a browser must not guess them to be something else.
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            );
            response
        }))
}

fn href(path: &str) -> String {
    format!("/opds/v1.2/{path}")
}

fn urn(kind: &str, id: i64) -> String {
    format!("urn:manax:{kind}:{id}")
}

fn require_all(caller: &Caller, permissions: &[Permission]) -> ApiResult<()> {
    permissions
        .iter()
        .try_for_each(|permission| caller.require(*permission))
}

fn feed(media_type: &str, xml: String) -> Response {
    let value = HeaderValue::from_str(&format!("{media_type}; charset=utf-8")).expect("a header value");
    ([(header::CONTENT_TYPE, value)], xml).into_response()
}

/// What a reader sees of the person of a credit: the pseudonym, else the name.
fn person_name(first_name: &str, last_name: &str, pseudonym: &str) -> String {
    if pseudonym.trim().is_empty() {
        format!("{first_name} {last_name}").trim().to_owned()
    } else {
        pseudonym.to_owned()
    }
}

/// The links of a navigation feed: itself, the start, and the catalog above.
fn navigation_links(path: &str) -> Vec<opds::Element> {
    vec![
        opds::link("self", href(path), NAVIGATION_TYPE),
        opds::link("start", href("catalog"), NAVIGATION_TYPE),
        opds::link("up", href("catalog"), NAVIGATION_TYPE),
    ]
}

/// A reader looks for how to search in the feed it starts from: some read the template, some the description.
fn search_links() -> Vec<opds::Element> {
    vec![
        opds::link("search", href("opensearch.xml"), OPEN_SEARCH_TYPE),
        opds::link("search", href("search?q={searchTerms}"), ACQUISITION_TYPE),
    ]
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/catalog",
    operation_id = "opds_catalog",
    tag = "opds",
    description = "catalog",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn catalog(State(state): State<AppState>, caller: Caller) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    let persons = state.features.is_enabled(FeatureType::Persons);
    let has = |permission| caller.require(permission).is_ok() && (permission != Permission::ReadPersons || persons);
    let now = Utc::now();
    let mut entries = vec![
        opds::entry(
            "urn:manax:recent",
            "Recently updated",
            now,
            Some("The series that changed last."),
            [opds::link(
                "http://opds-spec.org/sort/new",
                href("series?sort=recent"),
                ACQUISITION_TYPE,
            )],
        ),
        opds::entry(
            "urn:manax:series",
            "All series",
            now,
            Some("Every series, by title."),
            [opds::link("subsection", href("series"), ACQUISITION_TYPE)],
        ),
    ];
    for (permission, id, title, summary, path) in [
        (
            Permission::ReadLibraries,
            "libraries",
            "Libraries",
            "The series of each library.",
            "libraries",
        ),
        (Permission::ReadTags, "tags", "Tags", "The series of each tag.", "tags"),
        (
            Permission::ReadPersons,
            "persons",
            "People",
            "The series of each person, by role.",
            "persons",
        ),
        (
            Permission::ReadAgeRatings,
            "age-ratings",
            "Age ratings",
            "The series of each age rating.",
            "age-ratings",
        ),
    ] {
        if has(permission) {
            entries.push(opds::entry(
                format!("urn:manax:{id}"),
                title,
                now,
                Some(summary),
                [opds::link("subsection", href(path), NAVIGATION_TYPE)],
            ));
        }
    }
    let mut links = vec![
        opds::link("self", href("catalog"), NAVIGATION_TYPE),
        opds::link("start", href("catalog"), NAVIGATION_TYPE),
    ];
    links.extend(search_links());
    Ok(feed(
        NAVIGATION_TYPE,
        opds::Feed {
            id: "urn:manax:catalog".into(),
            title: "Manax",
            updated: now,
            links,
            entries,
            subtitle: None,
            authors: vec![],
            categories: vec![],
        }
        .render(),
    ))
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/opensearch.xml",
    operation_id = "opds_open_search",
    tag = "opds",
    description = "open_search",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn open_search(caller: Caller) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    let xml = opds::open_search_description(&href("search?q={searchTerms}"));
    let value = HeaderValue::from_str(&format!("{OPEN_SEARCH_TYPE}; charset=utf-8")).expect("a header value");
    Ok(([(header::CONTENT_TYPE, value)], xml).into_response())
}

fn simple_feed(id: &str, title: &str, path: &str, entries: Vec<opds::Element>) -> Response {
    feed(
        NAVIGATION_TYPE,
        opds::Feed {
            id: id.to_owned(),
            title,
            updated: Utc::now(),
            links: navigation_links(path),
            entries,
            subtitle: None,
            authors: vec![],
            categories: vec![],
        }
        .render(),
    )
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/libraries",
    operation_id = "opds_libraries_feed",
    tag = "opds",
    description = "libraries_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn libraries_feed(State(state): State<AppState>, caller: Caller) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadLibraries])?;
    let visibility = caller.visibility;
    let libraries: Vec<(i64, String, DateTime<Utc>)> = state
        .db
        .run(move |connection| {
            visible_libraries(visibility)
                .select((libraries::id, libraries::name, libraries::creation))
                .order((sql::<Text>("name COLLATE NOCASE"), libraries::id))
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    let entries = libraries
        .into_iter()
        .map(|(id, name, creation)| {
            opds::entry(
                urn("library", id),
                &name,
                creation,
                None,
                [opds::link(
                    "subsection",
                    href(&format!("libraries/{id}")),
                    ACQUISITION_TYPE,
                )],
            )
        })
        .collect();
    Ok(simple_feed("urn:manax:libraries", "Libraries", "libraries", entries))
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/libraries/{id}",
    operation_id = "opds_library_series",
    tag = "opds",
    description = "library_series",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn library_series(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    RawQuery(query): RawQuery,
) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadLibraries])?;
    let params = Params::new(query);
    let page = params.page()?;
    let visibility = caller.visibility;
    let name: String = state
        .db
        .run(move |connection| {
            visible_libraries(visibility)
                .filter(libraries::id.eq(id))
                .select(libraries::name)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::LibraryDoesNotExist))
        })
        .await?;
    let listing = Listing {
        feed_id: urn("library", id),
        title: name,
        path: format!("libraries/{id}"),
        extra_query: String::new(),
        page,
        order: SeriesOrder::default(),
        up: href("libraries"),
    };
    series_feed(&state, visibility, listing, move |_, visibility| {
        Ok(visible_series(visibility).filter(series::library_id.eq(id)))
    })
    .await
}

/// The persons of the series, one entry for each role a person has in any: its title is the name, its `manax:role` the
/// role, and its link the series of that person in that role.
#[utoipa::path(
    get,
    path = "/opds/v1.2/persons",
    operation_id = "opds_persons_feed",
    tag = "opds",
    description = "The persons of the series, one entry for each role a person has in any: its title is the name, its `manax:role` the role, and its link the series of that person in that role.",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn persons_feed(State(state): State<AppState>, caller: Caller) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadPersons])?;
    state.features.require(FeatureType::Persons)?;
    let visibility = caller.visibility;
    // What the age rating of the user hides is no longer a serie of anyone, so nobody is listed for it alone.
    let credits: Vec<(i64, String, i64, String, String, String)> = state
        .db
        .run(move |connection| {
            serie_persons::table
                .inner_join(persons::table)
                .inner_join(person_roles::table)
                .filter(serie_persons::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((
                    person_roles::id,
                    person_roles::name,
                    persons::id,
                    persons::first_name,
                    persons::last_name,
                    persons::pseudonym,
                ))
                .distinct()
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    let mut credits: Vec<(i64, String, i64, String)> = credits
        .into_iter()
        .map(|(role_id, role, person_id, first, last, pseudonym)| {
            (role_id, role, person_id, person_name(&first, &last, &pseudonym))
        })
        .collect();
    credits.sort_by_cached_key(|(_, role, person_id, name)| (role.to_lowercase(), name.to_lowercase(), *person_id));
    let now = Utc::now();
    let entries = credits
        .into_iter()
        .map(|(role_id, role, person_id, name)| {
            opds::entry(
                format!("urn:manax:person:{role_id}:{person_id}"),
                &name,
                now,
                None,
                [opds::link(
                    "subsection",
                    href(&format!("series?person={role_id}:{person_id}")),
                    ACQUISITION_TYPE,
                )],
            )
            .children([opds::role(&role)])
        })
        .collect();
    Ok(simple_feed("urn:manax:persons", "People", "persons", entries))
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/age-ratings",
    operation_id = "opds_age_ratings_feed",
    tag = "opds",
    description = "age_ratings_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn age_ratings_feed(State(state): State<AppState>, caller: Caller) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadAgeRatings])?;
    let ratings: Vec<(i64, String)> = state
        .db
        .run(move |connection| {
            age_ratings::table
                .order((age_ratings::value, age_ratings::id))
                .select((age_ratings::id, age_ratings::name))
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    let now = Utc::now();
    let entries = ratings
        .into_iter()
        .map(|(id, name)| {
            opds::entry(
                urn("age-rating", id),
                &name,
                now,
                None,
                [opds::link(
                    "subsection",
                    href(&format!("series?ageRating={id}")),
                    ACQUISITION_TYPE,
                )],
            )
        })
        .collect();
    Ok(simple_feed(
        "urn:manax:age-ratings",
        "Age ratings",
        "age-ratings",
        entries,
    ))
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/tags",
    operation_id = "opds_tags_feed",
    tag = "opds",
    description = "tags_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn tags_feed(State(state): State<AppState>, caller: Caller) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadTags])?;
    let visibility = caller.visibility;
    let found: Vec<(i64, String)> = state
        .db
        .run(move |connection| {
            visible_tags(visibility)
                .select((tags::id, tags::name))
                .order((sql::<Text>("name COLLATE NOCASE"), tags::id))
                .load(connection)
                .map_err(ApiError::from)
        })
        .await?;
    let now = Utc::now();
    let entries = found
        .into_iter()
        .map(|(id, name)| {
            opds::entry(
                urn("tag", id),
                &name,
                now,
                None,
                [opds::link(
                    "subsection",
                    href(&format!("series?tag={id}")),
                    ACQUISITION_TYPE,
                )],
            )
        })
        .collect();
    Ok(simple_feed("urn:manax:tags", "Tags", "tags", entries))
}

/// The query string of a request, decoded, in the order given. Names are matched ignoring their case.
struct Params(Vec<(String, String)>);

impl Params {
    fn new(query: Option<String>) -> Self {
        Self(
            query
                .unwrap_or_default()
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (decode(name), decode(value))
                })
                .collect(),
        )
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn first<'a>(&'a self, name: &str) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The page, from 1. A value that is no number is a bad request.
    fn page(&self) -> ApiResult<i64> {
        match self.first("page").filter(|page| !page.is_empty()) {
            None => Ok(1),
            Some(page) => Ok(page
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request(ErrorCode::InvalidRequest))?
                .clamp(1, MAX_PAGE)),
        }
    }
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() && hex(bytes[index + 1]).is_some() && hex(bytes[index + 2]).is_some() => {
                out.push(hex(bytes[index + 1]).unwrap() * 16 + hex(bytes[index + 2]).unwrap());
                index += 2;
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// As `Uri.EscapeDataString`: everything but the unreserved characters.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// How a list of series is ordered: by what, and in which direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SeriesOrder {
    key: OrderKey,
    descending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OrderKey {
    #[default]
    Title,
    Updated,
    Created,
    Chapters,
}

impl SeriesOrder {
    /// The series last changed first, which is what `sort=recent` asks.
    fn is_recent(self) -> bool {
        self.key == OrderKey::Updated && self.descending
    }

    /// Reads the `sort` and `order` parameters. What is not known sorts by title, from the start. Without an order,
    /// `recent` goes from the latest and every other sort from the first.
    fn from(sort: Option<&str>, order: Option<&str>) -> Self {
        let name = sort.unwrap_or("").trim().to_lowercase();
        let key = match name.as_str() {
            "updated" | "recent" => OrderKey::Updated,
            "created" => OrderKey::Created,
            "chapters" => OrderKey::Chapters,
            _ => OrderKey::Title,
        };
        let descending = match order.map(str::trim).filter(|order| !order.is_empty()) {
            None => name == "recent",
            Some(order) => order.eq_ignore_ascii_case("desc"),
        };
        Self { key, descending }
    }

    /// The parameters to append to a link, none for the order a reader gets by default.
    fn query_string(self) -> String {
        if self == Self::default() {
            return String::new();
        }
        let key = match self.key {
            OrderKey::Title => "title",
            OrderKey::Updated => "updated",
            OrderKey::Created => "created",
            OrderKey::Chapters => "chapters",
        };
        format!("&sort={key}&order={}", if self.descending { "desc" } else { "asc" })
    }
}

/// The filters of a list of series, read from its query string: repeating a name keeps the series having any of the
/// values (`library=1&library=2`), the `exclude` ones drop them. Everything is optional, and a reader that knows none
/// of it still lists the series.
#[derive(Debug, Default, PartialEq, Eq)]
struct Filter {
    query: String,
    libraries: Vec<i64>,
    excluded_libraries: Vec<i64>,
    statuses: Vec<Status>,
    excluded_statuses: Vec<Status>,
    tags: Vec<i64>,
    excluded_tags: Vec<i64>,
    /// A person in a role, as `role:person` with the ids of both (`person=1:7`, listed in `/opds/v1.2/persons`). The
    /// persons given for one role keep the series having any of them, and the roles all have to be met: the author is
    /// Ada or Bob, and the artist is Cy.
    people: Vec<(i64, i64)>,
    excluded_people: Vec<(i64, i64)>,
    age_ratings: Vec<i64>,
    excluded_age_ratings: Vec<i64>,
    read_statuses: Vec<ReadStatus>,
    min_chapters: Option<i32>,
    max_chapters: Option<i32>,
}

fn invalid() -> ApiError {
    ApiError::bad_request(ErrorCode::InvalidRequest)
}

fn numbers(params: &Params, name: &str) -> ApiResult<Vec<i64>> {
    params
        .all(name)
        .map(|value| value.trim().parse().map_err(|_| invalid()))
        .collect()
}

fn credits(params: &Params, name: &str) -> ApiResult<Vec<(i64, i64)>> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    params
        .all(name)
        .map(|value| {
            let parts = value
                .split_once(':')
                .filter(|(role, person)| digits(role) && digits(person));
            let (role, person) = parts.ok_or_else(invalid)?;
            Ok((
                role.parse().map_err(|_| invalid())?,
                person.parse().map_err(|_| invalid())?,
            ))
        })
        .collect()
}

fn statuses(params: &Params, name: &str) -> ApiResult<Vec<Status>> {
    params
        .all(name)
        .map(|value| match value.trim().to_lowercase().as_str() {
            "ongoing" | "0" => Ok(Status::Ongoing),
            "completed" | "1" => Ok(Status::Completed),
            "hiatus" | "2" => Ok(Status::Hiatus),
            "cancelled" | "3" => Ok(Status::Cancelled),
            _ => Err(invalid()),
        })
        .collect()
}

fn read_statuses(params: &Params, name: &str) -> ApiResult<Vec<ReadStatus>> {
    params
        .all(name)
        .map(|value| match value.trim().to_lowercase().as_str() {
            "unread" | "0" => Ok(ReadStatus::Unread),
            "inprogress" | "1" => Ok(ReadStatus::InProgress),
            "completed" | "2" => Ok(ReadStatus::Completed),
            _ => Err(invalid()),
        })
        .collect()
}

fn bound(params: &Params, name: &str) -> ApiResult<Option<i32>> {
    params
        .first(name)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim().parse().map_err(|_| invalid()))
        .transpose()
}

impl Filter {
    fn parse(params: &Params) -> ApiResult<Self> {
        let filter = Self {
            query: params.first("q").unwrap_or("").to_owned(),
            libraries: numbers(params, "library")?,
            excluded_libraries: numbers(params, "excludeLibrary")?,
            statuses: statuses(params, "status")?,
            excluded_statuses: statuses(params, "excludeStatus")?,
            tags: numbers(params, "tag")?,
            excluded_tags: numbers(params, "excludeTag")?,
            people: credits(params, "person")?,
            excluded_people: credits(params, "excludePerson")?,
            age_ratings: numbers(params, "ageRating")?,
            excluded_age_ratings: numbers(params, "excludeAgeRating")?,
            read_statuses: read_statuses(params, "read")?,
            min_chapters: bound(params, "minChapters")?,
            max_chapters: bound(params, "maxChapters")?,
        };
        let counts = [
            filter.libraries.len(),
            filter.excluded_libraries.len(),
            filter.statuses.len(),
            filter.excluded_statuses.len(),
            filter.tags.len(),
            filter.excluded_tags.len(),
            filter.people.len(),
            filter.excluded_people.len(),
            filter.age_ratings.len(),
            filter.excluded_age_ratings.len(),
            filter.read_statuses.len(),
        ];
        if filter.query.trim().chars().count() > MAX_QUERY_LENGTH || counts.iter().any(|count| *count > MAX_VALUES) {
            return Err(invalid());
        }
        Ok(filter)
    }

    /// Whether nothing filters the series, which then need no search.
    fn is_empty(&self) -> bool {
        *self
            == Self {
                query: self.query.clone(),
                ..Self::default()
            }
            && self.query.trim().is_empty()
    }

    /// The text typed, trimmed.
    fn text(&self) -> &str {
        self.query.trim()
    }

    fn to_search(&self) -> Search {
        // The lists of the search are included ones, which filter nothing while empty, as here.
        Search {
            query: self.query.clone(),
            included_libraries: self.libraries.clone(),
            excluded_libraries: self.excluded_libraries.clone(),
            included_statuses: self.statuses.clone(),
            excluded_statuses: self.excluded_statuses.clone(),
            included_tags: self.tags.clone(),
            excluded_tags: self.excluded_tags.clone(),
            included_persons: Vec::new(),
            excluded_persons: Vec::new(),
            included_age_ratings: self.age_ratings.clone(),
            excluded_age_ratings: self.excluded_age_ratings.clone(),
            included_ranks: Vec::new(),
            excluded_ranks: Vec::new(),
            included_read_statuses: self.read_statuses.clone(),
            min_chapters: self.min_chapters.unwrap_or(0),
            max_chapters: self.max_chapters.unwrap_or(i32::MAX),
        }
    }

    /// The filters as parameters to append to a link (each starting with `&`), so that going to another page of a list
    /// keeps them.
    fn query_string(&self) -> String {
        let mut query = String::new();
        let mut add = |name: &str, value: String| {
            query.push('&');
            query.push_str(name);
            query.push('=');
            query.push_str(&escape(&value));
        };
        if !self.text().is_empty() {
            add("q", self.text().to_owned());
        }
        for id in &self.libraries {
            add("library", id.to_string());
        }
        for id in &self.excluded_libraries {
            add("excludeLibrary", id.to_string());
        }
        for status in &self.statuses {
            add("status", format!("{status:?}"));
        }
        for status in &self.excluded_statuses {
            add("excludeStatus", format!("{status:?}"));
        }
        for id in &self.tags {
            add("tag", id.to_string());
        }
        for id in &self.excluded_tags {
            add("excludeTag", id.to_string());
        }
        for (role, person) in &self.people {
            add("person", format!("{role}:{person}"));
        }
        for (role, person) in &self.excluded_people {
            add("excludePerson", format!("{role}:{person}"));
        }
        for id in &self.age_ratings {
            add("ageRating", id.to_string());
        }
        for id in &self.excluded_age_ratings {
            add("excludeAgeRating", id.to_string());
        }
        for read in &self.read_statuses {
            add("read", format!("{read:?}"));
        }
        if let Some(minimum) = self.min_chapters {
            add("minChapters", minimum.to_string());
        }
        if let Some(maximum) = self.max_chapters {
            add("maxChapters", maximum.to_string());
        }
        query
    }
}

/// The series having a credit of the persons asked for in each role, and none of those excluded: a person asked in a role
/// the serie gives them elsewhere is not enough.
fn with_credits(
    mut query: series::BoxedQuery<'static, diesel::sqlite::Sqlite>,
    included: &[(i64, i64)],
    excluded: &[(i64, i64)],
) -> series::BoxedQuery<'static, diesel::sqlite::Sqlite> {
    let by_role = |credits: &[(i64, i64)]| {
        let mut roles: Vec<(i64, Vec<i64>)> = Vec::new();
        for (role, person) in credits {
            match roles.iter_mut().find(|(id, _)| id == role) {
                Some((_, people)) => people.push(*person),
                None => roles.push((*role, vec![*person])),
            }
        }
        roles
    };
    for (role, people) in by_role(included) {
        query = query.filter(
            series::id.eq_any(
                serie_persons::table
                    .filter(serie_persons::person_role_id.eq(role))
                    .filter(serie_persons::person_id.eq_any(people))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    for (role, people) in by_role(excluded) {
        query = query.filter(
            series::id.ne_all(
                serie_persons::table
                    .filter(serie_persons::person_role_id.eq(role))
                    .filter(serie_persons::person_id.eq_any(people))
                    .select(serie_persons::serie_id),
            ),
        );
    }
    query
}

#[utoipa::path(
    get,
    path = "/opds/v1.2/series",
    operation_id = "opds_all_series",
    tag = "opds",
    description = "all_series",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn all_series(State(state): State<AppState>, caller: Caller, RawQuery(query): RawQuery) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    let params = Params::new(query);
    let order = SeriesOrder::from(params.first("sort"), params.first("order"));
    filtered_series(&state, &caller, "series", order, &params).await
}

/// The address readers search from: `q` is the text, the other filters work as for the series.
#[utoipa::path(
    get,
    path = "/opds/v1.2/search",
    operation_id = "opds_search",
    tag = "opds",
    description = "The address readers search from: `q` is the text, the other filters work as for the series.",
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn search(State(state): State<AppState>, caller: Caller, RawQuery(query): RawQuery) -> ApiResult<Response> {
    caller.require(Permission::ReadSeries)?;
    let params = Params::new(query);
    filtered_series(&state, &caller, "search", SeriesOrder::default(), &params).await
}

async fn filtered_series(
    state: &AppState,
    caller: &Caller,
    path: &str,
    order: SeriesOrder,
    params: &Params,
) -> ApiResult<Response> {
    let page = params.page()?;
    let mut filter = Filter::parse(params)?;
    if !state.features.is_enabled(FeatureType::Persons) {
        filter.people.clear();
        filter.excluded_people.clear();
    }
    let extra_query = format!("{}{}", order.query_string(), filter.query_string());
    let title = if !filter.text().is_empty() {
        format!("Search: {}", filter.text())
    } else if !filter.is_empty() {
        "Filtered series".to_owned()
    } else if order.is_recent() {
        "Recently updated".to_owned()
    } else {
        "All series".to_owned()
    };
    let listing = Listing {
        feed_id: format!("urn:manax:{path}{extra_query}"),
        title,
        path: path.to_owned(),
        extra_query,
        page,
        order,
        up: href("catalog"),
    };
    let user_id = caller.user_id();
    // The same filters as the search of the API: what was typed is matched literally, and what the age rating of the
    // user hides stays hidden.
    series_feed(state, caller.visibility, listing, move |connection, visibility| {
        if filter.is_empty() {
            return Ok(visible_series(visibility));
        }
        let search = filter.to_search();
        let mut query = with_credits(
            serie_search::filtered(visibility, &search, user_id),
            &filter.people,
            &filter.excluded_people,
        );
        if serie_search::counts_chapters(&search) {
            let ids: Vec<i64> = query.select(series::id).load(connection)?;
            let ids = serie_search::by_chapters(connection, &search, user_id, ids)?;
            query = visible_series(visibility).filter(series::id.eq_any(ids));
        }
        Ok(query)
    })
    .await
}

/// A page of a list of series.
struct Listing {
    feed_id: String,
    title: String,
    path: String,
    extra_query: String,
    page: i64,
    order: SeriesOrder,
    up: String,
}

type SerieRow = (i64, String, String, DateTime<Utc>);

/// Ties are broken by the id, so that a serie is never on two pages, or on none, while the list is being paged.
fn ordered(
    query: series::BoxedQuery<'static, diesel::sqlite::Sqlite>,
    order: SeriesOrder,
) -> series::BoxedQuery<'static, diesel::sqlite::Sqlite> {
    let query = match (order.key, order.descending) {
        (OrderKey::Title, false) => query.order(sql::<Text>("title COLLATE NOCASE").asc()),
        (OrderKey::Title, true) => query.order(sql::<Text>("title COLLATE NOCASE").desc()),
        (OrderKey::Updated, false) => query.order(series::last_modification.asc()),
        (OrderKey::Updated, true) => query.order(series::last_modification.desc()),
        (OrderKey::Created, false) => query.order(series::creation.asc()),
        (OrderKey::Created, true) => query.order(series::creation.desc()),
        (OrderKey::Chapters, descending) => {
            let count = sql::<BigInt>("(SELECT COUNT(*) FROM chapters WHERE chapters.serie_id = series.id)");
            if descending {
                query.order(count.desc())
            } else {
                query.order(count.asc())
            }
        }
    };
    query.then_order_by(series::id)
}

fn list_links(path: &str, extra_query: &str, page: i64, has_next: bool, up: &str) -> Vec<opds::Element> {
    let page_href = |number: i64| format!("{}?page={number}{extra_query}", href(path));
    let mut links = vec![
        opds::link("self", page_href(page), ACQUISITION_TYPE),
        opds::link("start", href("catalog"), NAVIGATION_TYPE),
        opds::link("up", up, NAVIGATION_TYPE),
        opds::link("first", page_href(1), ACQUISITION_TYPE),
    ];
    if page > 1 {
        links.push(opds::link("previous", page_href(page - 1), ACQUISITION_TYPE));
    }
    if has_next {
        links.push(opds::link("next", page_href(page + 1), ACQUISITION_TYPE));
    }
    links
}

/// The feed of a page of the series `query` gives. It runs on the blocking thread with the connection, so a filter may
/// need to read first.
async fn series_feed<F>(state: &AppState, visibility: Visibility, listing: Listing, query: F) -> ApiResult<Response>
where
    F: FnOnce(&mut SqliteConnection, Visibility) -> QueryResult<series::BoxedQuery<'static, diesel::sqlite::Sqlite>>
        + Send
        + 'static,
{
    let order = listing.order;
    let page = listing.page;
    let mut rows: Vec<SerieRow> = state
        .db
        .run(move |connection| -> ApiResult<Vec<SerieRow>> {
            let query = query(connection, visibility)?;
            // One more than a page, to know whether there is a next one without counting them all.
            Ok(ordered(query, order)
                .select((
                    series::id,
                    series::title,
                    series::description,
                    series::last_modification,
                ))
                .offset((page - 1) * PAGE_SIZE)
                .limit(PAGE_SIZE + 1)
                .load(connection)?)
        })
        .await?;
    let has_next = rows.len() as i64 > PAGE_SIZE;
    rows.truncate(PAGE_SIZE as usize);
    let entries = rows
        .into_iter()
        .map(|(id, title, description, modified)| {
            opds::entry(
                urn("serie", id),
                &title,
                modified,
                Some(&description),
                [
                    opds::link("subsection", href(&format!("series/{id}")), ACQUISITION_TYPE),
                    opds::link(opds::IMAGE_REL, href(&format!("series/{id}/poster")), PAGE_TYPE),
                    opds::link(opds::THUMBNAIL_REL, href(&format!("series/{id}/poster")), PAGE_TYPE),
                ],
            )
        })
        .collect();
    Ok(feed(
        ACQUISITION_TYPE,
        opds::Feed {
            id: listing.feed_id,
            title: &listing.title,
            updated: Utc::now(),
            links: list_links(&listing.path, &listing.extra_query, page, has_next, &listing.up),
            entries,
            subtitle: None,
            authors: vec![],
            categories: vec![],
        }
        .render(),
    ))
}

type ChapterRow = (i64, i64, Option<String>, i64, DateTime<Utc>, DateTime<Utc>);

fn chapter_entry(serie_id: i64, chapter: ChapterRow) -> opds::Element {
    let (id, number, title, pages, created, updated) = chapter;
    let name = match title.as_deref().filter(|title| !title.trim().is_empty()) {
        Some(title) => format!("Chapter {number}: {title}"),
        None => format!("Chapter {number}"),
    };
    opds::entry(
        urn("chapter", id),
        &name,
        updated,
        None,
        [
            opds::link(
                opds::ACQUISITION_REL,
                href(&format!("chapters/{id}/archive")),
                opds::ARCHIVE_TYPE,
            ),
            opds::stream_link(
                href(&format!("chapters/{id}/pages/")) + "{pageNumber}",
                PAGE_TYPE,
                pages as u32,
            ),
            opds::link(opds::IMAGE_REL, href(&format!("series/{serie_id}/poster")), PAGE_TYPE),
            opds::link(
                opds::THUMBNAIL_REL,
                href(&format!("series/{serie_id}/poster")),
                PAGE_TYPE,
            ),
        ],
    )
    .children([opds::published(created), opds::number(number as u32)])
}

const CHAPTER_COLUMNS: (
    chapters_table::id,
    chapters_table::number,
    chapters_table::title,
    chapters_table::number_of_pages,
    chapters_table::creation,
    chapters_table::last_modification,
) = (
    chapters_table::id,
    chapters_table::number,
    chapters_table::title,
    chapters_table::number_of_pages,
    chapters_table::creation,
    chapters_table::last_modification,
);

#[utoipa::path(
    get,
    path = "/opds/v1.2/series/{id}",
    operation_id = "opds_serie_chapters",
    tag = "opds",
    description = "serie_chapters",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn serie_chapters(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    RawQuery(query): RawQuery,
) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadChapters])?;
    let page = Params::new(query).page()?;
    let visibility = caller.visibility;
    let with_credits = state.features.is_enabled(FeatureType::Persons);
    let (serie, tag_names, credits, mut chapters) = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let serie: (String, String, i32) = visible_series(visibility)
                .filter(series::id.eq(id))
                .select((series::title, series::description, series::status))
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))?;
            let tag_names: Vec<String> = serie_tags::table
                .inner_join(tags::table)
                .filter(serie_tags::serie_id.eq(id))
                .filter(tags::id.eq_any(visible_tag_ids(visibility)))
                .order(tags::id)
                .select(tags::name)
                .load(connection)?;
            let credits: Vec<(String, String, String, String)> = if with_credits {
                serie_persons::table
                    .inner_join(persons::table)
                    .inner_join(person_roles::table)
                    .filter(serie_persons::serie_id.eq(id))
                    .order((persons::id, person_roles::id))
                    .select((
                        persons::first_name,
                        persons::last_name,
                        persons::pseudonym,
                        person_roles::name,
                    ))
                    .load(connection)?
            } else {
                Vec::new()
            };
            let chapters: Vec<ChapterRow> = chapters_table::table
                .filter(chapters_table::serie_id.eq(id))
                .order((chapters_table::number, chapters_table::id))
                .offset((page - 1) * PAGE_SIZE)
                .limit(PAGE_SIZE + 1)
                .select(CHAPTER_COLUMNS)
                .load(connection)?;
            Ok((serie, tag_names, credits, chapters))
        })
        .await?;
    let has_next = chapters.len() as i64 > PAGE_SIZE;
    chapters.truncate(PAGE_SIZE as usize);
    let entries = chapters.into_iter().map(|chapter| chapter_entry(id, chapter)).collect();
    // What the serie is, for the readers that show it: a person is known by the pseudonym, else by the name.
    let mut authors: Vec<(String, Option<String>)> = Vec::new();
    for (first, last, pseudonym, role) in credits {
        let author = (person_name(&first, &last, &pseudonym), Some(role));
        if !authors.contains(&author) {
            authors.push(author);
        }
    }
    let (title, description, status) = serie;
    let status = match status {
        1 => Status::Completed,
        2 => Status::Hiatus,
        3 => Status::Cancelled,
        _ => Status::Ongoing,
    };
    let mut categories: Vec<opds::Element> = tag_names.iter().map(|tag| opds::category(tag, None)).collect();
    categories.push(opds::category(&format!("{status:?}"), Some(opds::STATUS_SCHEME)));
    Ok(feed(
        ACQUISITION_TYPE,
        opds::Feed {
            id: urn("serie", id),
            title: &title,
            updated: Utc::now(),
            links: list_links(&format!("series/{id}"), "", page, has_next, &href("series")),
            entries,
            subtitle: Some(&description),
            authors,
            categories,
        }
        .render(),
    ))
}

/// One chapter as a feed of its own, for a reader that knows a chapter and needs its pages: the stream link tells how
/// many there are, which no other part of the catalog does without listing the whole serie.
#[utoipa::path(
    get,
    path = "/opds/v1.2/chapters/{id}",
    operation_id = "opds_chapter_feed",
    tag = "opds",
    description = "One chapter as a feed of its own, for a reader that knows a chapter and needs its pages: the stream link tells how many there are, which no other part of the catalog does without listing the whole serie.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn chapter_feed(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<Response> {
    require_all(&caller, &[Permission::ReadSeries, Permission::ReadChapters])?;
    let visibility = caller.visibility;
    let (serie_id, chapter): (i64, ChapterRow) = state
        .db
        .run(move |connection| {
            chapters_table::table
                .filter(chapters_table::id.eq(id))
                .filter(chapters_table::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((chapters_table::serie_id, CHAPTER_COLUMNS))
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    let number = chapter.1;
    let links = vec![
        opds::link("self", href(&format!("chapters/{id}")), ACQUISITION_TYPE),
        opds::link("start", href("catalog"), NAVIGATION_TYPE),
        opds::link("up", href(&format!("series/{serie_id}")), ACQUISITION_TYPE),
    ];
    Ok(feed(
        ACQUISITION_TYPE,
        opds::Feed {
            id: urn("chapter", id),
            title: &format!("Chapter {number}"),
            updated: Utc::now(),
            links,
            entries: vec![chapter_entry(serie_id, chapter)],
            subtitle: None,
            authors: vec![],
            categories: vec![],
        }
        .render(),
    ))
}

/// The archive of the API, saved under the title of the serie: it is typed by users, so it may hold what a file name
/// cannot.
#[utoipa::path(
    get,
    path = "/opds/v1.2/chapters/{id}/archive",
    operation_id = "opds_archive",
    tag = "opds",
    description = "The archive of the API, saved under the title of the serie: it is typed by users, so it may hold what a file name cannot.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
async fn archive(
    permit: PagesPermit,
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let visibility = caller.visibility;
    let mut response = chapters::archive(permit, State(state.clone()), caller, Path(id), headers).await?;
    let named: Option<(String, i64)> = state
        .db
        .run(move |connection| {
            chapters_table::table
                .inner_join(series::table)
                .filter(chapters_table::id.eq(id))
                .filter(chapters_table::serie_id.eq_any(visible_serie_ids(visibility)))
                .select((series::title, chapters_table::number))
                .first(connection)
                .optional()
                .map_err(ApiError::from)
        })
        .await?;
    if let Some((title, number)) = named {
        let name = format!("{} - {number}.cbz", file_safe(&title));
        let ascii: String = name
            .chars()
            .map(|c| if c.is_ascii() && c != '"' && c != '\\' { c } else { '_' })
            .collect();
        if let Ok(value) = HeaderValue::from_str(&format!(
            "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
            escape(&name)
        )) {
            response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
        }
    }
    Ok(response)
}

fn file_safe(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect()
}
