//! The home page: what was added last, what got a chapter last, and where the user left off.

use std::collections::HashSet;

use askama::Template;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::series::{Shown, library_tabs};
use super::visit::{self, Visit};
use super::{Tab, WebError};
use crate::access::{Access, Card, TagLabel};
use crate::error::ApiError;
use crate::query;
use crate::serie::search::{Order, OrderKey, Wanted};
use crate::state::AppState;

/// Series shown under "continue reading", as the API's default count.
const CONTINUE_READING: usize = 20;

/// Series added last that take turns at the top, as in the client.
const FEATURED: i64 = 10;

/// Series the row of new chapters gets at a time.
const LATEST: usize = 24;

struct Featured {
    id: i64,
    title: String,
    description: String,
    tags: Vec<TagLabel>,
    /// Those it credits, once each.
    persons: Vec<(i64, String)>,
}

struct Reading {
    serie_id: i64,
    chapter_id: i64,
    title: String,
    /// What the chapter is called.
    chapter: String,
    /// The page the user is on, from 1, when the chapter was opened.
    page: Option<u32>,
    pages: u32,
}

#[derive(Template)]
#[template(path = "home.html")]
struct Home {
    lang: Lang,
    live: Live,
    /// A user with no `ReadSeries` sees nothing to read.
    series_allowed: bool,
    tabs: Vec<Tab>,
    /// The sections, when they come with the page; else each is asked for on its own.
    whole: Option<Whole>,
}

struct Whole {
    featured: Vec<Featured>,
    /// Whether the featured series are shown over their banner.
    banners: bool,
    reading: Vec<Reading>,
    /// Without it, the user may not see which series got a chapter.
    latest: Option<Latest>,
}

/// A page of the row of new chapters.
struct Latest {
    cards: Vec<Card>,
    /// The page after, when there is one.
    next: Option<usize>,
}

#[derive(Template)]
#[template(path = "home_featured.html")]
struct FeaturedPart {
    lang: Lang,
    featured: Vec<Featured>,
    banners: bool,
}

#[derive(Template)]
#[template(path = "home_reading.html")]
struct ReadingPart {
    lang: Lang,
    reading: Vec<Reading>,
}

#[derive(Template)]
#[template(path = "home_latest.html")]
struct LatestPart {
    lang: Lang,
    latest: Option<Latest>,
}

/// The cards added to the row of new chapters as it is scrolled.
#[derive(Template)]
#[template(path = "home_latest_cards.html")]
struct LatestCards {
    lang: Lang,
    latest: Latest,
}

/// `GET /web`: the tabs with a placeholder per section, which then asks for itself by its `id`. `live.js` gets the
/// page whole, so nothing on screen goes back to a placeholder.
pub async fn home(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    visit: Visit,
) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    let allowed = access.holds(Permission::ReadSeries);
    match visit.part.as_deref() {
        // A section of a user who may see no series any more is gone.
        Some("home-featured") => {
            let banners = access.banners();
            let featured = state
                .db
                .run(move |connection| Ok::<_, ApiError>(featured(connection, &access)?))
                .await?;
            return Ok(visit::part(&FeaturedPart {
                lang,
                featured,
                banners,
            }));
        }
        Some("home-reading") => {
            let reading = state
                .db
                .run(move |connection| reading(connection, &access, lang))
                .await?;
            return Ok(visit::part(&ReadingPart { lang, reading }));
        }
        Some("home-latest") => {
            let latest = state
                .db
                .run(move |connection| latest(connection, &access, 1, 1))
                .await?;
            return Ok(visit::part(&LatestPart { lang, latest }));
        }
        // More of the row of new chapters.
        Some(part) if part.starts_with("latest-") => {
            let page = query::pairs(query.as_deref().unwrap_or_default())
                .into_iter()
                .find(|(key, _)| key == "page")
                .and_then(|(_, value)| value.parse().ok())
                .unwrap_or(1)
                .max(1);
            let latest = state
                .db
                .run(move |connection| latest(connection, &access, page, 1))
                .await?;
            return Ok(match latest {
                Some(latest) => visit::part(&LatestCards { lang, latest }),
                None => visit::part(&LatestPart { lang, latest: None }),
            });
        }
        _ => {}
    }
    let live = Live::of(&[Part::LibraryTabs, Part::Featured, Part::Cards, Part::ContinueReading]);
    let refresh = visit.live.is_some();
    let pages = visit.pages(LATEST);
    let banners = access.banners();
    let (libraries, whole) = if allowed {
        state
            .db
            .run(move |connection| -> Result<_, ApiError> {
                let whole = if refresh {
                    Some(Whole {
                        featured: featured(connection, &access)?,
                        banners,
                        latest: latest(connection, &access, 1, pages)?,
                        reading: reading(connection, &access, lang)?,
                    })
                } else {
                    None
                };
                Ok((access.libraries(connection)?, whole))
            })
            .await?
    } else {
        (Vec::new(), None)
    };
    let page = Home {
        lang,
        live,
        series_allowed: allowed,
        tabs: library_tabs(lang, libraries, &Shown::Home),
        whole,
    };
    Ok(visit.page(lang.t("Home"), &page))
}

fn reading(connection: &mut SqliteConnection, access: &Access, lang: Lang) -> Result<Vec<Reading>, ApiError> {
    Ok(access
        .continue_reading(connection, CONTINUE_READING)?
        .into_iter()
        .map(|(item, title)| Reading {
            serie_id: item.chapter.serie_id,
            chapter_id: item.chapter.id,
            title,
            chapter: lang.chapter(lang.t("Ch."), item.chapter.number, item.chapter.title.as_deref()),
            page: item.read.map(|read| read.page + 1),
            pages: item.chapter.number_of_pages,
        })
        .collect())
}

/// `pages` pages from `page`, itself from 1, of the series that got a chapter last.
fn latest(
    connection: &mut SqliteConnection,
    access: &Access,
    page: usize,
    pages: usize,
) -> Result<Option<Latest>, ApiError> {
    if !access.holds(Permission::ReadChapters) {
        return Ok(None);
    }
    let first = i64::try_from((page - 1).saturating_mul(LATEST)).unwrap_or(i64::MAX);
    // One more than shown tells whether there is a page after.
    let count = pages * LATEST;
    let mut ids = access.latest_series(connection, first, count as i64 + 1)?;
    let next = (ids.len() > count).then(|| page + pages);
    ids.truncate(count);
    let cards = access.cards(connection, &ids)?;
    Ok(Some(Latest { cards, next }))
}

/// The first series of a list of them all, the greatest first.
fn first_by(connection: &mut SqliteConnection, access: &Access, key: OrderKey, count: i64) -> QueryResult<Vec<i64>> {
    let wanted = Wanted {
        order: Order { key, descending: true },
        count,
        ..Wanted::default()
    };
    Ok(access.page(connection, wanted)?.ids)
}

/// The series added last, newest first, with their tags and the persons they credit.
fn featured(connection: &mut SqliteConnection, access: &Access) -> QueryResult<Vec<Featured>> {
    let ids = first_by(connection, access, OrderKey::Created, FEATURED)?;
    let series = access.series(connection, &ids)?;
    let mut tags = access.tags_of(connection, &series)?;
    let credited: Vec<i64> = series
        .iter()
        .flat_map(|serie| serie.persons.iter().map(|credit| credit.person_id))
        .collect();
    let known = access.person_names(connection, &credited)?;
    Ok(series
        .into_iter()
        .map(|serie| {
            let mut seen = HashSet::new();
            let persons = serie
                .persons
                .iter()
                .map(|credit| credit.person_id)
                .filter(|id| seen.insert(*id))
                .filter_map(|id| Some((id, known.get(&id)?.clone())))
                .collect();
            Featured {
                id: serie.id,
                title: serie.title,
                description: serie.description,
                tags: tags.remove(&serie.id).unwrap_or_default(),
                persons,
            }
        })
        .collect())
}
