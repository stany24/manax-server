//! The series pages of the web UI: the lists with their search and filters, the serie page, and the posters and banners
//! it shows. Every page reads through what the API reads through (`load_series`, `serie_search::filtered`, the
//! visibility of the caller), and a part needs its permission and its feature as the API route of it does: without
//! one the part is left out, not refused.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ChapterProgress, SerieProgressDto, is_finished, reading_position};
use manax_library::dto::search::Search;
use manax_library::dto::serie::{SerieRelationType, Status};

use super::lang::Lang;
use super::request::{Ctx, query_pairs};
use super::session::{WebUser, encode};
use super::{Tab, WebError, Who, html, part};
use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::routes::reads::{progress_of, unsigned};
use crate::routes::serie_search::filtered;
use crate::routes::series::{Image, image};
use crate::schema::{chapters, libraries, person_roles, persons, ranks, reads, series, tags, user_ranks, volumes};
use crate::serie::load_series;
use crate::state::AppState;
use crate::visibility::{ReadContext, Visibility, visible_libraries, visible_tags};

/// Series on a page of a list.
pub const PAGE_SIZE: usize = 24;

/// How a list is ordered, as the client's sort buttons: by name, by the date of the last change, by the date of
/// creation, by the number of chapters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Name,
    Updated,
    Created,
    Chapters,
}

impl Sort {
    const ALL: [Self; 4] = [Self::Name, Self::Updated, Self::Created, Self::Chapters];

    fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Updated => "updated",
            Self::Created => "created",
            Self::Chapters => "chapters",
        }
    }

    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Name => lang.t("Name"),
            Self::Updated => lang.t("Last updated"),
            Self::Created => lang.t("Date added"),
            Self::Chapters => lang.t("Chapter count"),
        }
    }

    fn parse(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|sort| sort.key() == key)
    }

    /// Names read from A to Z, the rest from the most to the least.
    fn natural_descending(self) -> bool {
        self != Self::Name
    }
}

/// What a list asks for, from its query string.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    pub query: String,
    pub library: Option<i64>,
    pub tags: Vec<i64>,
    pub persons: Vec<i64>,
    pub sort: Sort,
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
        for (key, value) in query_pairs(raw.unwrap_or_default()) {
            match key.as_str() {
                "q" => listing.query = value.trim().chars().take(200).collect(),
                "library" => listing.library = value.parse().ok(),
                "tag" => listing.tags.extend(value.parse::<i64>().ok()),
                "person" => listing.persons.extend(value.parse::<i64>().ok()),
                "sort" => listing.sort = Sort::parse(&value).unwrap_or_default(),
                "order" => order = Some(value == "desc"),
                "page" => listing.page = value.parse().ok().filter(|page| *page > 0).unwrap_or(1),
                _ => {}
            }
        }
        listing.tags.sort_unstable();
        listing.tags.dedup();
        listing.persons.sort_unstable();
        listing.persons.dedup();
        listing.descending = order.unwrap_or_else(|| listing.sort.natural_descending());
        listing
    }

    /// The address of a page of this list.
    pub fn link(&self, page: usize) -> String {
        let mut link = format!("/web/series?sort={}&order={}", self.sort.key(), self.order());
        if !self.query.is_empty() {
            link.push_str(&format!("&q={}", encode(&self.query)));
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

    fn search(&self, persons: bool) -> Search {
        Search {
            included_libraries: self.library.into_iter().collect(),
            included_tags: self.tags.clone(),
            included_persons: if persons { self.persons.clone() } else { Vec::new() },
            query: self.query.clone(),
            ..Search::default()
        }
    }
}

/// Whether the user holds the permission and its features are on.
pub(super) fn may(caller: &Caller, state: &AppState, permission: Permission) -> bool {
    caller.allow(&state.features, permission).is_ok()
}

/// A serie in a grid, with how far the user is in it as the client marks its covers: nothing for a serie not started.
pub struct Card {
    pub id: i64,
    pub title: String,
    pub chapters: u64,
    /// The chapters left to finish; 0 when none is started or all are finished.
    pub unread: u32,
    /// The chapters finished.
    pub read: u32,
    /// Every chapter is.
    pub finished: bool,
}

/// The user whose progress the cards show: none without what `api/me/progress` asks.
pub(super) fn progress_reader(caller: &Caller, state: &AppState) -> Option<i64> {
    caller
        .allow_action(&state.features, Action::ReadProgress)
        .is_ok()
        .then(|| caller.user_id())
}

/// The cards of these series, in the order of the ids; the ones the caller may not see are left out. Marked with the
/// progress of `reader`.
pub(super) fn cards(
    connection: &mut SqliteConnection,
    context: &ReadContext,
    ids: &[i64],
    reader: Option<i64>,
) -> ApiResult<Vec<Card>> {
    let progress: HashMap<i64, SerieProgressDto> = match reader {
        Some(user_id) => progress_of(connection, context.visibility, user_id, Some(ids))?
            .into_iter()
            .map(|progress| (progress.serie_id, progress))
            .collect(),
        None => HashMap::new(),
    };
    let mut found: HashMap<i64, Card> = load_series(connection, context, ids)?
        .into_iter()
        .map(|serie| {
            let (read, all) = progress
                .get(&serie.id)
                .map_or((0, 0), |progress| (progress.finished, progress.chapters));
            let card = Card {
                id: serie.id,
                title: serie.title,
                chapters: serie.chapter_count.max(0) as u64,
                unread: all.saturating_sub(read),
                read,
                finished: all > 0 && read >= all,
            };
            (serie.id, card)
        })
        .collect();
    Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
}

/// The tabs over the home page and the lists, as the client's: home, every serie, then each library the caller may
/// see. `library` is the one shown, on a list.
pub(super) enum Shown {
    Home,
    List(Option<i64>),
}

pub(super) fn library_tabs(lang: Lang, libraries: Vec<(i64, String)>, shown: &Shown) -> Vec<Tab> {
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
    tabs.extend(by_name(libraries).into_iter().map(|(id, name)| Tab {
        name,
        href: format!("/web/series?library={id}"),
        selected: matches!(shown, Shown::List(Some(library)) if *library == id),
    }));
    tabs
}

/// The libraries the caller may see; none without `ReadLibraries`.
pub(super) fn library_names(
    connection: &mut SqliteConnection,
    caller: &Caller,
    allowed: bool,
) -> QueryResult<Vec<(i64, String)>> {
    if !allowed {
        return Ok(Vec::new());
    }
    visible_libraries(caller.visibility)
        .select((libraries::id, libraries::name))
        .load(connection)
}

/// A tag as the client shows it: its name behind a dot of its colour.
pub(super) struct TagLabel {
    pub id: i64,
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
}

/// The tags of these ids the caller may see, by name.
pub(super) fn tag_labels(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<Vec<TagLabel>> {
    let mut found: Vec<(i64, String, i32)> = visible_tags(visibility)
        .filter(tags::id.eq_any(ids))
        .select((tags::id, tags::name, tags::color_argb))
        .load(connection)?;
    found.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
    Ok(found
        .into_iter()
        .map(|(id, name, argb)| TagLabel {
            id,
            name,
            color: format!("#{:06x}", argb.cast_unsigned() & 0x00ff_ffff),
        })
        .collect())
}

/// The ids of the page, and how many series the list has. Sorted as asked, ties by id.
fn page_of(
    connection: &mut SqliteConnection,
    caller: &Caller,
    search: &Search,
    listing: &Listing,
) -> QueryResult<(Vec<i64>, usize)> {
    let mut rows: Vec<(i64, String, DateTime<Utc>, DateTime<Utc>)> =
        filtered(caller.visibility, search, caller.user_id())
            .select((series::id, series::title, series::creation, series::last_modification))
            .load(connection)?;
    let counts: HashMap<i64, i64> = if listing.sort == Sort::Chapters {
        chapters::table
            .group_by(chapters::serie_id)
            .select((chapters::serie_id, diesel::dsl::count_star()))
            .load::<(i64, i64)>(connection)?
            .into_iter()
            .collect()
    } else {
        HashMap::new()
    };
    rows.sort_by(|a, b| {
        let order = match listing.sort {
            Sort::Name => a.1.to_lowercase().cmp(&b.1.to_lowercase()),
            Sort::Updated => a.3.cmp(&b.3),
            Sort::Created => a.2.cmp(&b.2),
            Sort::Chapters => counts
                .get(&a.0)
                .copied()
                .unwrap_or(0)
                .cmp(&counts.get(&b.0).copied().unwrap_or(0)),
        };
        order.then(a.0.cmp(&b.0))
    });
    if listing.descending {
        rows.reverse();
    }
    let first = (listing.page - 1).saturating_mul(PAGE_SIZE);
    let total = rows.len();
    let ids = rows.into_iter().skip(first).take(PAGE_SIZE).map(|row| row.0).collect();
    Ok((ids, total))
}

/// The newest changes first: what the home page shows.
pub const LATEST: i64 = 20;

pub fn latest(
    connection: &mut SqliteConnection,
    caller: &Caller,
    context: &ReadContext,
    reader: Option<i64>,
) -> ApiResult<Vec<Card>> {
    let ids: Vec<i64> = crate::visibility::visible_series(caller.visibility)
        .order((series::last_modification.desc(), series::id.desc()))
        .select(series::id)
        .limit(LATEST)
        .load(connection)?;
    cards(connection, context, &ids, reader)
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

struct Choice {
    key: &'static str,
    label: &'static str,
    selected: bool,
}

#[derive(Template)]
#[template(path = "series.html")]
struct ListPage<'a> {
    lang: Lang,
    tabs: Vec<Tab>,
    listing: &'a Listing,
    results: &'a str,
    tags: &'a [Pick],
    chosen_tags: usize,
    sorts: Vec<Choice>,
    descending: bool,
}

/// `GET /web/series`: the series the caller may see, searched, filtered and sorted. A whole page, the content of it,
/// the results alone (the form swapping them) or the cards of one more page (the end of the list coming into view).
pub async fn list(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    RawQuery(raw): RawQuery,
) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    let listing = Listing::parse(raw.as_deref());
    if !may(&caller, &state, Permission::ReadSeries) {
        return Err(WebError(axum::http::StatusCode::FORBIDDEN));
    }
    let persons_on = may(&caller, &state, Permission::ReadPersons);
    let search = listing.search(persons_on);
    let context = caller.read_context(&state.features);
    let reader = progress_reader(&caller, &state);
    let more_target = ctx.target.as_deref().is_some_and(|id| id.starts_with("more-"));
    let (libraries_on, tags_on) = (
        may(&caller, &state, Permission::ReadLibraries),
        may(&caller, &state, Permission::ReadTags),
    );
    let (shown, total, libraries, tag_picks, person_picks) = {
        let caller = caller.clone();
        let listing = listing.clone();
        state
            .db
            .run(move |connection| -> Result<_, ApiError> {
                let (ids, total) = page_of(connection, &caller, &search, &listing)?;
                let shown = cards(connection, &context, &ids, reader)?;
                if more_target {
                    return Ok((shown, total, Vec::new(), Vec::new(), Vec::new()));
                }
                let libraries = library_names(connection, &caller, libraries_on)?;
                let tag_picks = if tags_on {
                    named(
                        visible_tags(caller.visibility)
                            .select((tags::id, tags::name))
                            .load(connection)?,
                        &listing.tags,
                    )
                } else {
                    Vec::new()
                };
                let person_picks = if persons_on && !listing.persons.is_empty() {
                    named(person_names(connection, &listing.persons)?, &listing.persons)
                } else {
                    Vec::new()
                };
                Ok((shown, total, libraries, tag_picks, person_picks))
            })
            .await?
    };
    let results_alone = ctx.fragment && ctx.target.as_deref() == Some("results");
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
    if results_alone || (ctx.fragment && more_target) {
        return Ok(part(&results));
    }
    let rendered = results.render().map_err(|error| {
        tracing::error!(%error, "a page could not be rendered");
        WebError(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
    })?;
    Ok(html(
        &ctx,
        Some(&who),
        lang.t("Series"),
        &ListPage {
            lang,
            tabs: library_tabs(lang, libraries, &Shown::List(listing.library)),
            listing: &listing,
            results: &rendered,
            tags: &tag_picks,
            chosen_tags,
            sorts: Sort::ALL
                .into_iter()
                .map(|sort| Choice {
                    key: sort.key(),
                    label: sort.label(lang),
                    selected: sort == listing.sort,
                })
                .collect(),
            descending: listing.descending,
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

/// A person as people name them: the pseudonym, else the first and last names.
fn person_name(first: &str, last: &str, pseudonym: &str) -> String {
    if pseudonym.trim().is_empty() {
        format!("{first} {last}").trim().to_owned()
    } else {
        pseudonym.trim().to_owned()
    }
}

pub(super) fn person_names(connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<Vec<(i64, String)>> {
    let found: Vec<(i64, String, String, String)> = persons::table
        .filter(persons::id.eq_any(ids))
        .select((persons::id, persons::first_name, persons::last_name, persons::pseudonym))
        .load(connection)?;
    Ok(found
        .into_iter()
        .map(|(id, first, last, pseudonym)| (id, person_name(&first, &last, &pseudonym)))
        .collect())
}

struct Credit {
    person_id: i64,
    name: String,
    role: String,
}

struct Volume {
    title: String,
    from: i64,
    to: i64,
}

struct Related {
    id: i64,
    title: String,
    /// `None` for a similar serie.
    relation: Option<&'static str>,
}

pub(super) struct ChapterRow {
    id: i64,
    number: i64,
    title: Option<String>,
    pages: u64,
    /// When it was added.
    added: String,
    /// Whether chapters come before it: they can be marked read up to it.
    follows: bool,
    /// `None` when the reads are not shown.
    state: Option<ReadState>,
}

/// Chapters in a row under the same volume, or under none.
struct ChapterGroup {
    /// None for the chapters no volume holds.
    volume: Option<Volume>,
    /// How many are read, once one is.
    progress: Option<String>,
    all_read: bool,
    rows: Vec<ChapterRow>,
}

/// The chapter to go on with, as the client's button names it.
struct Next {
    id: i64,
    number: i64,
    /// Whether the user read any of the serie.
    started: bool,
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
}

/// What of the chapters the caller may see and do.
#[derive(Clone, Copy)]
pub(super) struct ChapterParts {
    pub volumes: bool,
    pub reads: bool,
    pub marks: bool,
}

impl ChapterParts {
    pub fn of(caller: &Caller, state: &AppState) -> Self {
        Self {
            volumes: may(caller, state, Permission::ReadVolumes),
            reads: may(caller, state, Permission::ReadChapterRead),
            marks: caller.require(Permission::WriteChapterRead).is_ok(),
        }
    }
}

/// The chapters of the serie page, alone: what a mark swaps in place.
#[derive(Template)]
#[template(path = "chapters.html")]
pub(super) struct ChaptersPart {
    pub lang: Lang,
    pub list: ChapterList,
}

/// The chapters of a serie in order, under their volumes, each with how far the user is in it when that is shown.
pub(super) fn chapter_list(
    connection: &mut SqliteConnection,
    lang: Lang,
    serie_id: i64,
    user_id: i64,
    parts: ChapterParts,
) -> QueryResult<ChapterList> {
    /// A chapter, its pages, when it was added, and the page the user reached and when.
    type Row = (
        i64,
        i64,
        Option<String>,
        i64,
        DateTime<Utc>,
        Option<(i64, DateTime<Utc>)>,
    );
    let found: Vec<Row> = chapters::table
        .left_join(reads::table.on(reads::chapter_id.eq(chapters::id).and(reads::user_id.eq(user_id))))
        .filter(chapters::serie_id.eq(serie_id))
        .order(chapters::number)
        .select((
            chapters::id,
            chapters::number,
            chapters::title,
            chapters::number_of_pages,
            chapters::creation,
            (reads::page, reads::date).nullable(),
        ))
        .load(connection)?;
    let volumes: Vec<(String, i64, i64)> = if parts.volumes {
        volumes::table
            .filter(volumes::serie_id.eq(serie_id))
            .order(volumes::start_index)
            .select((volumes::title, volumes::start_index, volumes::end_index))
            .load(connection)?
    } else {
        Vec::new()
    };
    let next = if parts.reads { next_chapter(&found) } else { None };

    let mut groups: Vec<ChapterGroup> = Vec::new();
    // The volume of the last group, by its place.
    let mut current: Option<Option<usize>> = None;
    for (index, (id, number, title, pages, added, read)) in found.into_iter().enumerate() {
        let volume = volumes
            .partition_point(|volume| volume.1 <= number)
            .checked_sub(1)
            .filter(|place| number <= volumes[*place].2);
        if current != Some(volume) {
            groups.push(ChapterGroup {
                volume: volume.map(|place| {
                    let (title, from, to) = volumes[place].clone();
                    Volume { title, from, to }
                }),
                progress: None,
                all_read: false,
                rows: Vec::new(),
            });
            current = Some(volume);
        }
        let row = ChapterRow {
            id,
            number,
            title: title.filter(|title| !title.trim().is_empty()),
            pages: pages.max(0) as u64,
            added: lang.date(added),
            follows: index > 0,
            state: parts.reads.then(|| match read {
                None => ReadState::Unread,
                Some((page, _)) if is_finished(unsigned(page), unsigned(pages)) => ReadState::Finished,
                Some((page, _)) => ReadState::Started(page + 1),
            }),
        };
        if let Some(group) = groups.last_mut() {
            group.rows.push(row);
        }
    }
    for group in &mut groups {
        let (read, all) = (
            group.rows.iter().filter(|row| row.is_finished()).count(),
            group.rows.len(),
        );
        group.all_read = read == all;
        group.progress = (read > 0).then(|| {
            if group.all_read {
                lang.t("All read").to_owned()
            } else {
                lang.t("{} of {} read")
                    .replacen("{}", &read.to_string(), 1)
                    .replacen("{}", &all.to_string(), 1)
            }
        });
    }
    return Ok(ChapterList {
        groups,
        headed: !volumes.is_empty(),
        volumes: volumes.len() as u64,
        next,
        marks: parts.marks,
    });

    /// The library's rule, as the client's button follows it; none when every chapter is read.
    fn next_chapter(found: &[Row]) -> Option<Next> {
        let progress: Vec<ChapterProgress> = found
            .iter()
            .map(|(id, _, _, pages, _, read)| ChapterProgress {
                chapter_id: *id,
                number_of_pages: unsigned(*pages),
                read: read.map(|(page, date)| (unsigned(page), date)),
            })
            .collect();
        let position = reading_position(&progress);
        let id = position.next?;
        Some(Next {
            id,
            number: found.iter().find(|row| row.0 == id)?.1,
            started: position.last_read.is_some(),
        })
    }
}

impl ChapterRow {
    fn is_finished(&self) -> bool {
        matches!(self.state, Some(ReadState::Finished))
    }
}

enum ReadState {
    Unread,
    /// The page reached, from 1.
    Started(i64),
    Finished,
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
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
    RawQuery(raw): RawQuery,
) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    if !may(&caller, &state, Permission::ReadSeries) {
        return Err(WebError(axum::http::StatusCode::FORBIDDEN));
    }
    let context = caller.read_context(&state.features);
    let wants = Wants {
        library: may(&caller, &state, Permission::ReadLibraries),
        tags: may(&caller, &state, Permission::ReadTags),
        credits: may(&caller, &state, Permission::ReadPersons),
        related: state.features.is_enabled(FeatureType::RelatedSeries),
        chapters: may(&caller, &state, Permission::ReadChapters),
        parts: ChapterParts::of(&caller, &state),
        rank: may(&caller, &state, Permission::ReadRanks),
    };
    let banner = state.features.is_enabled(FeatureType::Banners);
    let user_id = caller.user_id();
    let page = state
        .db
        .run(move |connection| -> Result<Option<SeriePage>, ApiError> {
            let Some(serie) = load_series(connection, &context, &[id])?.pop() else {
                return Ok(None);
            };
            let visibility = caller.visibility;
            let library = match serie.library_id.filter(|_| wants.library) {
                Some(library) => visible_libraries(visibility)
                    .filter(libraries::id.eq(library))
                    .select((libraries::id, libraries::name))
                    .first(connection)
                    .optional()?,
                None => None,
            };
            let tag_names = if wants.tags && !serie.tag_ids.is_empty() {
                tag_labels(connection, visibility, &serie.tag_ids)?
            } else {
                Vec::new()
            };
            let credits = if wants.credits && !serie.persons.is_empty() {
                let ids: Vec<i64> = serie.persons.iter().map(|credit| credit.person_id).collect();
                let names: HashMap<i64, String> = person_names(connection, &ids)?.into_iter().collect();
                let roles: HashMap<i64, String> = person_roles::table
                    .select((person_roles::id, person_roles::name))
                    .load::<(i64, String)>(connection)?
                    .into_iter()
                    .collect();
                serie
                    .persons
                    .iter()
                    .filter_map(|credit| {
                        Some(Credit {
                            person_id: credit.person_id,
                            name: names.get(&credit.person_id)?.clone(),
                            role: roles.get(&credit.person_role_id).cloned().unwrap_or_default(),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let linked: Vec<Related> = if wants.related {
                let mut links: Vec<(i64, Option<SerieRelationType>)> = serie
                    .relations
                    .iter()
                    .map(|relation| (relation.related_serie_id, Some(relation.relation_type)))
                    .collect();
                links.extend(serie.similar_serie_ids.iter().map(|similar| (*similar, None)));
                let ids: Vec<i64> = links.iter().map(|link| link.0).collect();
                let titles: HashMap<i64, String> = load_series(connection, &context, &ids)?
                    .into_iter()
                    .map(|related| (related.id, related.title))
                    .collect();
                links
                    .into_iter()
                    .filter_map(|(id, relation)| {
                        Some(Related {
                            id,
                            title: titles.get(&id)?.clone(),
                            relation: relation.map(|relation| relation_label(lang, relation)),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let rank = if wants.rank {
                user_ranks::table
                    .inner_join(ranks::table)
                    .filter(user_ranks::user_id.eq(user_id))
                    .filter(user_ranks::serie_id.eq(id))
                    .select(ranks::name)
                    .first::<String>(connection)
                    .optional()?
            } else {
                None
            };
            let chapter_rows = if wants.chapters {
                Some(chapter_list(connection, lang, id, user_id, wants.parts)?)
            } else {
                None
            };
            let (related, similar) = linked.into_iter().partition(|link| link.relation.is_some());
            Ok(Some(SeriePage {
                lang,
                id,
                title: serie.title,
                description: serie.description,
                status: status_label(lang, serie.status),
                updated: lang.date(serie.last_modification),
                chapter_count: serie.chapter_count.max(0) as u64,
                banner,
                alternative_titles: serie
                    .alternative_titles
                    .into_iter()
                    .map(|title| (title.name, title.language))
                    .collect(),
                library,
                tags: tag_names,
                credits,
                related,
                similar,
                rank,
                chapters: chapter_rows,
                tabs: Vec::new(),
                panel: None,
            }))
        })
        .await?;
    let mut page = page.ok_or(WebError(axum::http::StatusCode::NOT_FOUND))?;
    let asked = query_pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "tab").then_some(value));
    page.open(asked.as_deref());
    let title = page.title.clone();
    Ok(html(&ctx, Some(&who), &title, &page))
}

struct Wants {
    library: bool,
    tags: bool,
    credits: bool,
    related: bool,
    chapters: bool,
    parts: ChapterParts,
    rank: bool,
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
