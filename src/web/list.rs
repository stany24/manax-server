//! A list of series, on the page of series and on that of the categories: what its address asks for ([`Listing`]), a
//! page of it with its filters ([`Found`]) and every serie of it ([`every_id`]), for "Select all". Both are resolved
//! here, so that what is selected is what is listed.

use askama::Template;
use diesel::SqliteConnection;
use manax_library::dto::search::Search;

use super::Tab;
use super::dropdown::{Choice, Dropdown};
use super::lang::Lang;
use super::visit::Visit;
use crate::access::{Access, Card};
use crate::error::ApiResult;
use crate::query;
use crate::serie::search::{Order, OrderKey, Wanted};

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

/// The page a list is on.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// `/web/series`, every serie or those of a library.
    #[default]
    Series,
    /// `/web/categories`, those of a category of the user.
    Categories,
}

/// What a list asks for, from its query string.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    pub place: Place,
    pub query: String,
    pub library: Option<i64>,
    /// The category the address names; none for the first one.
    pub category: Option<i64>,
    pub tags: Vec<i64>,
    pub persons: Vec<i64>,
    pub sort: OrderKey,
    pub descending: bool,
    /// From 1.
    pub page: usize,
}

impl Listing {
    pub fn parse(place: Place, raw: Option<&str>) -> Self {
        let in_categories = place == Place::Categories;
        let mut listing = Self {
            place,
            page: 1,
            ..Self::default()
        };
        let mut order = None;
        for (key, value) in query::pairs(raw.unwrap_or_default()) {
            match key.as_str() {
                "q" => listing.query = value.trim().chars().take(200).collect(),
                "library" if !in_categories => listing.library = value.parse().ok(),
                "category" if in_categories => listing.category = value.parse().ok(),
                "tag" => listing.tags.extend(value.parse::<i64>().ok()),
                "person" if !in_categories => listing.persons.extend(value.parse::<i64>().ok()),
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

    /// The address of the page the list is on.
    pub fn path(&self) -> &'static str {
        match self.place {
            Place::Series => "/web/series",
            Place::Categories => "/web/categories",
        }
    }

    /// The address of a page of this list.
    pub fn link(&self, page: usize) -> String {
        let mut link = format!("{}?sort={}&order={}", self.path(), sort_key(self.sort), self.order());
        if !self.query.is_empty() {
            link.push_str(&format!("&q={}", query::encode(&self.query)));
        }
        if let Some(library) = self.library {
            link.push_str(&format!("&library={library}"));
        }
        if let Some(category) = self.category {
            link.push_str(&format!("&category={category}"));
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

    /// The same library or category and order, with nothing left out.
    fn unfiltered(&self) -> Self {
        Self {
            place: self.place,
            library: self.library,
            category: self.category,
            sort: self.sort,
            descending: self.descending,
            page: 1,
            ..Self::default()
        }
    }

    fn order(&self) -> &'static str {
        if self.descending { "desc" } else { "asc" }
    }

    /// Drops the tags and persons that are gone: they no longer filter, the browser remembers the filters.
    fn keep_known(&mut self, connection: &mut SqliteConnection, access: &Access) -> ApiResult<Known> {
        let tags = access.tags(connection)?;
        let persons = access.person_names(connection, &self.persons)?;
        self.tags.retain(|id| tags.iter().any(|(tag, _)| tag == id));
        self.persons.retain(|id| persons.contains_key(id));
        Ok(Known {
            tags,
            persons: persons.into_iter().collect(),
        })
    }

    /// `count` series of the list from the `first`, from 0; of `category` when there is one.
    fn wanted(&self, category: Option<i64>, first: i64, count: i64) -> Wanted {
        Wanted {
            search: self.search(),
            category,
            order: Order {
                key: self.sort,
                descending: self.descending,
            },
            first,
            count,
            ..Wanted::default()
        }
    }

    fn search(&self) -> Search {
        Search {
            included_libraries: self.library.into_iter().collect(),
            included_tags: self.tags.clone(),
            included_persons: self.persons.clone(),
            query: self.query.clone(),
            ..Search::default()
        }
    }
}

/// The names a list may be filtered on.
struct Known {
    /// Every tag.
    tags: Vec<(i64, String)>,
    /// Those of the persons asked for.
    persons: Vec<(i64, String)>,
}

/// Every serie of the list, its pages past the first included, in its order: the same series as [`Found`] shows page
/// by page.
pub(super) fn every_id(
    connection: &mut SqliteConnection,
    access: &Access,
    mut listing: Listing,
    category: Option<i64>,
) -> ApiResult<Vec<i64>> {
    listing.keep_known(connection, access)?;
    Ok(access.page(connection, listing.wanted(category, 0, i64::MAX))?.ids)
}

#[derive(Template)]
#[template(path = "series_results.html")]
pub(super) struct Results<'a> {
    lang: Lang,
    cards: &'a [Card],
    /// The address of the next page, when there is one.
    next: Option<String>,
    /// The page the cards end on: the id of its link to the next, which htmx names as the target.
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

/// A page of a list, with what it is filtered on.
pub(super) struct Found {
    /// Without the tags and persons that are gone.
    pub listing: Listing,
    cards: Vec<Card>,
    /// The page the cards end on.
    last: usize,
    total: usize,
    tags: Vec<Pick>,
    persons: Vec<Pick>,
}

impl Found {
    /// `pages` pages from the one the listing asks for, of the series of `category` when there is one.
    pub fn load(
        connection: &mut SqliteConnection,
        access: &Access,
        mut listing: Listing,
        category: Option<i64>,
        pages: usize,
    ) -> ApiResult<Self> {
        let known = listing.keep_known(connection, access)?;
        let first = i64::try_from((listing.page - 1).saturating_mul(PAGE_SIZE)).unwrap_or(i64::MAX);
        let page = access.page(connection, listing.wanted(category, first, (pages * PAGE_SIZE) as i64))?;
        Ok(Self {
            total: usize::try_from(page.total).unwrap_or(0),
            cards: access.cards(connection, &page.ids)?,
            last: listing.page.saturating_add(pages - 1),
            tags: named(known.tags, &listing.tags),
            persons: named(known.persons, &listing.persons),
            listing,
        })
    }

    fn chosen_tags(&self) -> usize {
        self.tags.iter().filter(|tag| tag.checked).count()
    }

    /// `swapped` when the results are answered alone, under a form already on the page.
    pub fn results(&self, lang: Lang, swapped: bool) -> Results<'_> {
        let listing = &self.listing;
        let summary = (listing.page == 1).then(|| Summary {
            chips: chips(listing, &self.tags, &self.persons),
            clear: listing.unfiltered().link(1),
            total: self.total as u64,
            chosen_tags: self.chosen_tags(),
            // Without tags the form has no button to tell.
            swapped: swapped && !self.tags.is_empty(),
        });
        Results {
            lang,
            empty: self.cards.is_empty() && listing.page == 1,
            next: (self.total > self.last.saturating_mul(PAGE_SIZE)).then(|| listing.link(self.last + 1)),
            page: self.last,
            cards: &self.cards,
            summary,
        }
    }

    pub fn filters(&self, lang: Lang) -> Filters<'_> {
        let listing = &self.listing;
        Filters {
            lang,
            listing,
            tags: &self.tags,
            chosen_tags: self.chosen_tags(),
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
        }
    }
}

/// The form over a list: search, order and tags.
#[derive(Template)]
#[template(path = "filters.html")]
pub(super) struct Filters<'a> {
    lang: Lang,
    listing: &'a Listing,
    tags: &'a [Pick],
    chosen_tags: usize,
    sort: Dropdown,
    order: Dropdown,
}

/// The part of a list a request swaps, when it is not the page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ListPart {
    /// The results, under the form.
    Results,
    /// The cards of one more page.
    More,
}

impl ListPart {
    pub fn of(visit: &Visit) -> Option<Self> {
        match visit.part.as_deref()? {
            "results" => Some(Self::Results),
            id if id.starts_with("more-") => Some(Self::More),
            _ => None,
        }
    }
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

/// By name, case ignored.
pub(super) fn by_name(mut found: Vec<(i64, String)>) -> Vec<(i64, String)> {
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
