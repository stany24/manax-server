//! The series pages of the web UI: the lists with their search and filters, the serie page, and the posters and banners
//! it shows. Every page reads through [`Access`]: a part the user may not see is left out, not refused.

use askama::Template;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use manax_library::dto::permission::Permission;
use manax_library::dto::search::Search;
use manax_library::dto::serie::{SerieRelationType, Status};
use manax_library::dto::volume::volume_range;

use super::batch::Actions;
use super::dropdown::{Choice, Dropdown};
use super::lang::Lang;
use super::live::{Live, Part};
use super::session::WebUser;
use super::visit::{Visit, part};
use super::{Tab, WebError};
use crate::access::{Card, Chapters, Credit, Library, Linked, Next, ReadState, TagLabel, Volume};
use crate::error::ApiError;
use crate::query;
use crate::routes::series::{Image, image};
use crate::serie::search::{Order, OrderKey, Wanted};
use crate::state::AppState;

/// Series on a page of a list.
pub const PAGE_SIZE: usize = 24;

/// How a list may be ordered, as the client's sort buttons.
const SORTS: [OrderKey; 4] = [
    OrderKey::Title,
    OrderKey::Updated,
    OrderKey::Created,
    OrderKey::Chapters,
];

/// The name of an order in the address of a list.
fn sort_key(sort: OrderKey) -> &'static str {
    match sort {
        OrderKey::Title => "name",
        OrderKey::Updated => "updated",
        OrderKey::Created => "created",
        OrderKey::Chapters => "chapters",
    }
}

fn sort_label(lang: Lang, sort: OrderKey) -> &'static str {
    match sort {
        OrderKey::Title => lang.t("Name"),
        OrderKey::Updated => lang.t("Last updated"),
        OrderKey::Created => lang.t("Date added"),
        OrderKey::Chapters => lang.t("Chapter count"),
    }
}

/// What a list asks for, from its query string.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    pub query: String,
    pub library: Option<i64>,
    pub tags: Vec<i64>,
    pub persons: Vec<i64>,
    pub sort: OrderKey,
    pub descending: bool,
    /// From 1.
    pub page: usize,
}

impl Listing {
    pub fn parse(raw: Option<&str>) -> Self {
        let mut listing = Self {
            page: 1,
            ..Self::default()
        };
        let mut order = None;
        for (key, value) in query::pairs(raw.unwrap_or_default()) {
            match key.as_str() {
                "q" => listing.query = value.trim().chars().take(200).collect(),
                "library" => listing.library = value.parse().ok(),
                "tag" => listing.tags.extend(value.parse::<i64>().ok()),
                "person" => listing.persons.extend(value.parse::<i64>().ok()),
                "sort" => {
                    listing.sort = SORTS
                        .into_iter()
                        .find(|sort| sort_key(*sort) == value)
                        .unwrap_or_default()
                }
                "order" => order = Some(value == "desc"),
                "page" => listing.page = value.parse().ok().filter(|page| *page > 0).unwrap_or(1),
                _ => {}
            }
        }
        listing.tags.sort_unstable();
        listing.tags.dedup();
        listing.persons.sort_unstable();
        listing.persons.dedup();
        // Names read from A to Z, the rest from the most to the least.
        listing.descending = order.unwrap_or(listing.sort != OrderKey::Title);
        listing
    }

    /// The address of a page of this list.
    pub fn link(&self, page: usize) -> String {
        let mut link = format!("/web/series?sort={}&order={}", sort_key(self.sort), self.order());
        if !self.query.is_empty() {
            link.push_str(&format!("&q={}", query::encode(&self.query)));
        }
        if let Some(library) = self.library {
            link.push_str(&format!("&library={library}"));
        }
        for tag in &self.tags {
            link.push_str(&format!("&tag={tag}"));
        }
        for person in &self.persons {
            link.push_str(&format!("&person={person}"));
        }
        if page > 1 {
            link.push_str(&format!("&page={page}"));
        }
        link
    }

    /// The same library and order, with nothing left out.
    fn unfiltered(&self) -> Self {
        Self {
            library: self.library,
            sort: self.sort,
            descending: self.descending,
            page: 1,
            ..Self::default()
        }
    }

    fn order(&self) -> &'static str {
        if self.descending { "desc" } else { "asc" }
    }

    pub(super) fn search(&self) -> Search {
        Search {
            included_libraries: self.library.into_iter().collect(),
            included_tags: self.tags.clone(),
            included_persons: self.persons.clone(),
            query: self.query.clone(),
            ..Search::default()
        }
    }
}

/// The tabs over the home page and the lists, as the client's: home, every serie, then each library the caller may
/// see. `library` is the one shown, on a list.
pub(super) enum Shown {
    Home,
    List(Option<i64>),
}

pub(super) fn library_tabs(lang: Lang, libraries: Vec<Library>, shown: &Shown) -> Vec<Tab> {
    let mut tabs = vec![
        Tab {
            name: lang.t("Home").to_owned(),
            href: "/web".to_owned(),
            selected: matches!(shown, Shown::Home),
        },
        Tab {
            name: lang.t("All series").to_owned(),
            href: "/web/series".to_owned(),
            selected: matches!(shown, Shown::List(None)),
        },
    ];
    let libraries = libraries
        .into_iter()
        .map(|library| (library.id, library.name))
        .collect();
    tabs.extend(by_name(libraries).into_iter().map(|(id, name)| Tab {
        name,
        href: format!("/web/series?library={id}"),
        selected: matches!(shown, Shown::List(Some(library)) if *library == id),
    }));
    tabs
}

#[derive(Template)]
#[template(path = "series_results.html")]
struct Results<'a> {
    lang: Lang,
    cards: &'a [Card],
    /// The address of the next page, when there is one.
    next: Option<String>,
    /// The page of the cards: the id of its link to the next, which htmx names as the target.
    page: usize,
    empty: bool,
    /// How many series the list has, and what narrows it, over its first page only.
    summary: Option<Summary>,
}

/// The line over the cards: what the list is filtered on, each a link to the list without it, and how many series are
/// left.
struct Summary {
    chips: Vec<Tab>,
    /// The list without any filter.
    clear: String,
    total: u64,
    /// The tags chosen, told again to the button of the form when the results are swapped alone.
    chosen_tags: usize,
    swapped: bool,
}

pub struct Pick {
    pub id: i64,
    pub name: String,
    pub checked: bool,
}

#[derive(Template)]
#[template(path = "series.html")]
struct ListPage<'a> {
    lang: Lang,
    live: Live,
    tabs: Vec<Tab>,
    listing: &'a Listing,
    results: Results<'a>,
    tags: &'a [Pick],
    chosen_tags: usize,
    sort: Dropdown,
    order: Dropdown,
    actions: Actions,
}

/// `GET /web/series`: the series the caller may see, searched, filtered and sorted. A whole page, the content of it,
/// the results alone (the form swapping them) or the cards of one more page (the end of the list coming into view).
pub async fn list(State(state): State<AppState>, visit: Visit, RawQuery(raw): RawQuery) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadSeries)?;
    let mut listing = Listing::parse(raw.as_deref());
    let more_target = visit.part.as_deref().is_some_and(|id| id.starts_with("more-"));
    let (listing, shown, total, libraries, tag_picks, person_picks, actions) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let tags = access.tags(connection)?;
            let persons = access.person_names(connection, &listing.persons)?;
            // A tag or person that is gone no longer filters: the browser remembers the filters.
            listing.tags.retain(|id| tags.iter().any(|(tag, _)| tag == id));
            listing.persons.retain(|id| persons.contains_key(id));
            let wanted = Wanted {
                search: listing.search(),
                order: Order {
                    key: listing.sort,
                    descending: listing.descending,
                },
                first: i64::try_from((listing.page - 1).saturating_mul(PAGE_SIZE)).unwrap_or(i64::MAX),
                count: PAGE_SIZE as i64,
                ..Wanted::default()
            };
            let found = access.page(connection, wanted)?;
            let total = usize::try_from(found.total).unwrap_or(0);
            let shown = access.cards(connection, &found.ids)?;
            if more_target {
                return Ok((
                    listing,
                    shown,
                    total,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Actions::default(),
                ));
            }
            let libraries = access.libraries(connection)?;
            let tag_picks = named(tags, &listing.tags);
            let person_picks = named(persons.into_iter().collect(), &listing.persons);
            let actions = Actions::load(&access, connection)?;
            Ok((listing, shown, total, libraries, tag_picks, person_picks, actions))
        })
        .await?;
    let results_alone = visit.part.as_deref() == Some("results");
    let chosen_tags = tag_picks.iter().filter(|tag| tag.checked).count();
    let summary = (listing.page == 1).then(|| Summary {
        chips: chips(&listing, &tag_picks, &person_picks),
        clear: listing.unfiltered().link(1),
        total: total as u64,
        chosen_tags,
        swapped: results_alone,
    });
    let results = Results {
        lang,
        empty: shown.is_empty() && listing.page == 1,
        next: (total > listing.page.saturating_mul(PAGE_SIZE)).then(|| listing.link(listing.page + 1)),
        page: listing.page,
        cards: &shown,
        summary,
    };
    if results_alone || more_target {
        return Ok(part(&results));
    }
    Ok(visit.page(
        lang.t("Series"),
        &ListPage {
            lang,
            live: Live::of(&[Part::LibraryTabs, Part::TagChoice, Part::PersonChips, Part::Cards]),
            tabs: library_tabs(lang, libraries, &Shown::List(listing.library)),
            listing: &listing,
            results,
            tags: &tag_picks,
            chosen_tags,
            sort: Dropdown::new(
                lang.t("Sort by"),
                "sort",
                SORTS
                    .into_iter()
                    .map(|sort| Choice::new(sort_key(sort), sort_label(lang, sort), sort == listing.sort))
                    .collect(),
            ),
            order: Dropdown::new(
                lang.t("Order"),
                "order",
                vec![
                    Choice::new("asc", lang.t("Ascending"), !listing.descending),
                    Choice::new("desc", lang.t("Descending"), listing.descending),
                ],
            ),
            actions,
        },
    ))
}

/// The filters in use, each leading to the list without it.
fn chips(listing: &Listing, tags: &[Pick], persons: &[Pick]) -> Vec<Tab> {
    let chip = |pick: &Pick, without: Listing| Tab {
        name: pick.name.clone(),
        href: without.link(1),
        selected: true,
    };
    let mut chips: Vec<Tab> = Vec::new();
    for tag in tags.iter().filter(|tag| tag.checked) {
        let mut without = listing.clone();
        without.tags.retain(|id| *id != tag.id);
        chips.push(chip(tag, without));
    }
    for person in persons {
        let mut without = listing.clone();
        without.persons.retain(|id| *id != person.id);
        chips.push(chip(person, without));
    }
    chips
}

fn by_name(mut found: Vec<(i64, String)>) -> Vec<(i64, String)> {
    found.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
    found
}

/// The names to pick from, by name, the ones in `chosen` checked.
fn named(found: Vec<(i64, String)>, chosen: &[i64]) -> Vec<Pick> {
    by_name(found)
        .into_iter()
        .map(|(id, name)| Pick {
            checked: chosen.contains(&id),
            id,
            name,
        })
        .collect()
}

/// The heading of a volume.
struct Heading {
    title: String,
    from: u32,
    to: u32,
}

struct Related {
    id: i64,
    title: String,
    /// `None` for a similar serie.
    relation: Option<&'static str>,
}

impl Related {
    fn of(linked: Linked, lang: Lang) -> Self {
        Self {
            id: linked.cover.id,
            title: linked.cover.title,
            relation: linked.relation.map(|relation| relation_label(lang, relation)),
        }
    }
}

struct ChapterRow {
    id: i64,
    number: u32,
    title: Option<String>,
    pages: u32,
    /// When it was added.
    added: String,
    /// Whether chapters come before it: they can be marked read up to it.
    follows: bool,
    /// `None` when the reads are not shown.
    state: Option<ReadState>,
}

impl ChapterRow {
    fn is_finished(&self) -> bool {
        matches!(self.state, Some(ReadState::Finished))
    }
}

/// Chapters in a row under the same volume, or under none.
struct ChapterGroup {
    /// None for the chapters no volume holds.
    volume: Option<Heading>,
    /// How many are read, once one is.
    progress: Option<String>,
    all_read: bool,
    rows: Vec<ChapterRow>,
}

/// The chapters of a serie as the serie page lists them, with the marks the user may make on them.
pub(super) struct ChapterList {
    groups: Vec<ChapterGroup>,
    /// Whether the groups have a heading: the serie has volumes.
    headed: bool,
    volumes: u64,
    next: Option<Next>,
    /// Whether a chapter may be marked read or unread: the user may write reads.
    marks: bool,
    /// Whether an issue may be reported with a chapter.
    reports: bool,
}

/// The chapters of the serie page, alone: what a mark swaps in place.
#[derive(Template)]
#[template(path = "chapters.html")]
pub(super) struct ChaptersPart {
    pub lang: Lang,
    pub list: ChapterList,
}

impl ChapterList {
    /// By number, from the last when `newest_first`: the volumes and the chapters of each.
    pub(super) fn of(list: Chapters, lang: Lang, newest_first: bool) -> Self {
        let numbers: Vec<u32> = list.chapters.iter().map(|chapter| chapter.number).collect();
        let ranges: Vec<(u32, u32)> = list.volumes.iter().map(|volume| volume.range).collect();
        let mut left = list.chapters.into_iter().enumerate();
        let mut groups: Vec<ChapterGroup> = volume_range::runs(&numbers, &ranges)
            .into_iter()
            .map(|run| {
                let rows = left
                    .by_ref()
                    .take(run.chapters.len())
                    .map(|(index, chapter)| ChapterRow {
                        id: chapter.id,
                        number: chapter.number,
                        title: chapter.title.filter(|title| !title.trim().is_empty()),
                        pages: chapter.pages,
                        added: lang.date(chapter.added),
                        follows: index > 0,
                        state: chapter.state,
                    })
                    .collect();
                ChapterGroup::of(run.volume.map(|place| &list.volumes[place]), rows, lang)
            })
            .collect();
        if newest_first {
            groups.reverse();
            for group in &mut groups {
                group.rows.reverse();
            }
        }
        Self {
            groups,
            headed: !list.volumes.is_empty(),
            volumes: list.volumes.len() as u64,
            next: list.next,
            marks: list.marks,
            reports: list.reports,
        }
    }
}

impl ChapterGroup {
    fn of(volume: Option<&Volume>, rows: Vec<ChapterRow>, lang: Lang) -> Self {
        let read = rows.iter().filter(|row| row.is_finished()).count();
        let all_read = read == rows.len();
        let progress = (read > 0).then(|| {
            if all_read {
                lang.t("All read").to_owned()
            } else {
                lang.t("{} of {} read")
                    .replacen("{}", &read.to_string(), 1)
                    .replacen("{}", &rows.len().to_string(), 1)
            }
        });
        Self {
            volume: volume.map(|volume| Heading {
                title: volume.title.trim().to_owned(),
                from: volume.range.0,
                to: volume.range.1,
            }),
            progress,
            all_read,
            rows,
        }
    }
}

/// What the serie page shows under the serie, by tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panel {
    Chapters,
    People,
    Related,
    Similar,
}

impl Panel {
    const ALL: [Self; 4] = [Self::Chapters, Self::People, Self::Related, Self::Similar];

    fn key(self) -> &'static str {
        match self {
            Self::Chapters => "chapters",
            Self::People => "people",
            Self::Related => "related",
            Self::Similar => "similar",
        }
    }

    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Chapters => lang.t("Chapters"),
            Self::People => lang.t("People"),
            Self::Related => lang.t("Related series"),
            Self::Similar => lang.t("Similar series"),
        }
    }
}

#[derive(Template)]
#[template(path = "serie.html")]
struct SeriePage {
    lang: Lang,
    live: Live,
    id: i64,
    title: String,
    description: String,
    status: &'static str,
    updated: String,
    chapter_count: u64,
    banner: bool,
    alternative_titles: Vec<(String, String)>,
    library: Option<(i64, String)>,
    tags: Vec<TagLabel>,
    credits: Vec<Credit>,
    related: Vec<Related>,
    similar: Vec<Related>,
    /// The name of the rank the user gave the serie.
    rank: Option<String>,
    chapters: Option<ChapterList>,
    /// The parts there are something in; the one shown is none when there is nothing at all.
    tabs: Vec<Tab>,
    panel: Option<Panel>,
}

impl SeriePage {
    /// The tab asked for, else the first there is something in.
    fn open(&mut self, asked: Option<&str>) {
        let there: Vec<Panel> = Panel::ALL
            .into_iter()
            .filter(|panel| match panel {
                Panel::Chapters => self.chapters.is_some(),
                Panel::People => !self.credits.is_empty(),
                Panel::Related => !self.related.is_empty(),
                Panel::Similar => !self.similar.is_empty(),
            })
            .collect();
        self.panel = there
            .iter()
            .copied()
            .find(|panel| Some(panel.key()) == asked)
            .or(there.first().copied());
        self.tabs = there
            .into_iter()
            .map(|panel| Tab {
                name: panel.label(self.lang).to_owned(),
                href: format!("/web/series/{}?tab={}", self.id, panel.key()),
                selected: Some(panel) == self.panel,
            })
            .collect();
    }
}

fn status_label(lang: Lang, status: Status) -> &'static str {
    match status {
        Status::Ongoing => lang.t("Ongoing"),
        Status::Completed => lang.t("Completed"),
        Status::Hiatus => lang.t("On hiatus"),
        Status::Cancelled => lang.t("Cancelled"),
    }
}

fn relation_label(lang: Lang, relation: SerieRelationType) -> &'static str {
    match relation {
        SerieRelationType::Prequel => lang.t("Prequel"),
        SerieRelationType::Sequel => lang.t("Sequel"),
        SerieRelationType::SideStory => lang.t("Side story"),
        SerieRelationType::MainStory => lang.t("Main story"),
        SerieRelationType::SpinOff => lang.t("Spin-off"),
    }
}

/// `GET /web/series/{id}`: 404 for a serie that does not exist or that the caller may not see.
pub async fn serie(
    State(state): State<AppState>,
    visit: Visit,
    Path(id): Path<i64>,
    RawQuery(raw): RawQuery,
) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    let newest_first = visit.newest_first;
    access.require(Permission::ReadSeries)?;
    let page = state
        .db
        .run(move |connection| -> Result<Option<SeriePage>, ApiError> {
            let Some(serie) = access.series(connection, &[id])?.pop() else {
                return Ok(None);
            };
            let (related, similar) = access
                .linked(connection, &serie)?
                .into_iter()
                .map(|linked| Related::of(linked, lang))
                .partition(|link| link.relation.is_some());
            Ok(Some(SeriePage {
                lang,
                live: Live::of(&[Part::Serie, Part::ChapterList]).about(id),
                id,
                status: status_label(lang, serie.status),
                updated: lang.date(serie.last_modification),
                chapter_count: serie.chapter_count.max(0) as u64,
                banner: access.banners(),
                library: access.library_of(connection, &serie)?,
                tags: access
                    .tags_of(connection, std::slice::from_ref(&serie))?
                    .remove(&id)
                    .unwrap_or_default(),
                credits: access.credits(connection, &serie)?,
                related,
                similar,
                rank: access.rank_of(connection, &serie)?,
                chapters: access
                    .chapters(connection, id)?
                    .map(|list| ChapterList::of(list, lang, newest_first)),
                title: serie.title,
                description: serie.description,
                alternative_titles: serie
                    .alternative_titles
                    .into_iter()
                    .map(|title| (title.name, title.language))
                    .collect(),
                tabs: Vec::new(),
                panel: None,
            }))
        })
        .await?;
    let mut page = page.ok_or(WebError(axum::http::StatusCode::NOT_FOUND))?;
    let asked = query::pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "tab").then_some(value));
    page.open(asked.as_deref());
    let title = page.title.clone();
    Ok(visit.page(&title, &page))
}

/// `GET /web/series/{id}/poster`: the API's, with the cookie.
pub async fn poster(
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    picture(state, user, id, headers, Image::Poster).await
}

/// `GET /web/series/{id}/banner`: the API's, with the cookie.
pub async fn banner(
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    picture(state, user, id, headers, Image::Banner).await
}

async fn picture(
    state: AppState,
    user: WebUser,
    id: i64,
    headers: HeaderMap,
    which: Image,
) -> Result<Response, WebError> {
    let mut response = image(state, user.caller, id, headers, which).await?.into_response();
    // A picture is for this user only; the browser asks again, and gets a 304 while it is current.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(response)
}
