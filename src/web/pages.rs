//! The home page: what was added last, where the user left off, and what changed last.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;

use super::access::{Access, Card, TagLabel};
use super::lang::Lang;
use super::live::{Live, Part};
use super::request::Ctx;
use super::series::{Shown, library_tabs};
use super::session::WebUser;
use super::{Tab, WebError, Who};
use crate::error::ApiError;
use crate::routes::serie_search::{Order, OrderKey, Wanted};
use crate::state::AppState;

/// Series shown under "continue reading", as the API's default count.
const CONTINUE_READING: usize = 20;

/// Series added last that take turns at the top, as in the client.
const FEATURED: i64 = 10;

/// Series shown under "latest updated".
const LATEST: i64 = 20;

struct Featured {
    id: i64,
    title: String,
    description: String,
    tags: Vec<TagLabel>,
    /// The names of its credits, once each.
    persons: String,
}

struct Reading {
    serie_id: i64,
    chapter_id: i64,
    title: String,
    number: u32,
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
    featured: Vec<Featured>,
    /// Whether the featured series are shown over their banner.
    banners: bool,
    reading: Vec<Reading>,
    latest: Vec<Card>,
}

pub async fn home(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let live = Live::of(&[Part::LibraryTabs, Part::Featured, Part::ContinueReading, Part::Cards]);
    let who = Who::of(&user, &state);
    let access = user.access(&state);
    if !access.holds(Permission::ReadSeries) {
        let page = Home {
            lang,
            live,
            series_allowed: false,
            tabs: Vec::new(),
            featured: Vec::new(),
            banners: false,
            reading: Vec::new(),
            latest: Vec::new(),
        };
        return Ok(super::html(&ctx, Some(&who), lang.t("Home"), &page));
    }
    let banners = access.banners();
    let (libraries, featured, reading, latest) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let reading = access
                .continue_reading(connection, CONTINUE_READING)?
                .into_iter()
                .map(|(item, title)| Reading {
                    serie_id: item.chapter.serie_id,
                    chapter_id: item.chapter.id,
                    title,
                    number: item.chapter.number,
                    page: item.read.map(|read| read.page + 1),
                    pages: item.chapter.number_of_pages,
                })
                .collect();
            let latest = first_by(connection, &access, OrderKey::Updated, LATEST)?;
            Ok((
                access.libraries(connection)?,
                featured(connection, &access)?,
                reading,
                access.cards(connection, &latest)?,
            ))
        })
        .await?;
    let page = Home {
        lang,
        live,
        series_allowed: true,
        tabs: library_tabs(lang, libraries, &Shown::Home),
        featured,
        banners,
        reading,
        latest,
    };
    Ok(super::html(&ctx, Some(&who), lang.t("Home"), &page))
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

/// The series added last, newest first, with their tags and the names of their credits.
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
            let mut names: Vec<&str> = Vec::new();
            for name in serie.persons.iter().filter_map(|credit| known.get(&credit.person_id)) {
                if !names.contains(&name.as_str()) {
                    names.push(name);
                }
            }
            Featured {
                id: serie.id,
                title: serie.title,
                description: serie.description,
                tags: tags.remove(&serie.id).unwrap_or_default(),
                persons: names.join(", "),
            }
        })
        .collect())
}
