//! The home page: what was added last, where the user left off, and what changed last.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use diesel::prelude::*;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::request::Ctx;
use super::series::{
    Card, Shown, TagLabel, cards, first_by, library_names, library_tabs, may, person_names, progress_reader, tag_labels,
};
use super::session::WebUser;
use super::{Tab, WebError, Who};
use crate::auth::Caller;
use crate::error::ApiError;
use crate::routes::reads::continue_reading_of;
use crate::routes::serie_search::OrderKey;
use crate::serie::load_series;
use crate::state::AppState;
use crate::visibility::ReadContext;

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
    let caller = user.caller;
    if caller.allow(&state.features, Permission::ReadSeries).is_err() {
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
    let reader = progress_reader(&caller, &state);
    let (libraries_on, tags_on, persons_on) = (
        may(&caller, &state, Permission::ReadLibraries),
        may(&caller, &state, Permission::ReadTags),
        may(&caller, &state, Permission::ReadPersons),
    );
    let context = caller.read_context(&state.features);
    let (libraries, featured, reading, latest) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let mut reading = Vec::new();
            if let Some(user_id) = reader {
                let items = continue_reading_of(connection, caller.visibility, user_id, CONTINUE_READING)?;
                let ids: Vec<i64> = items.iter().map(|item| item.chapter.serie_id).collect();
                let titles: std::collections::HashMap<i64, String> = load_series(connection, &context, &ids)?
                    .into_iter()
                    .map(|serie| (serie.id, serie.title))
                    .collect();
                for item in items {
                    let Some(title) = titles.get(&item.chapter.serie_id) else {
                        continue;
                    };
                    reading.push(Reading {
                        serie_id: item.chapter.serie_id,
                        chapter_id: item.chapter.id,
                        title: title.clone(),
                        number: item.chapter.number,
                        page: item.read.map(|read| read.page + 1),
                        pages: item.chapter.number_of_pages,
                    });
                }
            }
            let latest = first_by(connection, &caller, OrderKey::Updated, LATEST)?;
            Ok((
                library_names(connection, &caller, libraries_on)?,
                featured(connection, &caller, &context, tags_on, persons_on)?,
                reading,
                cards(connection, &context, &latest, reader)?,
            ))
        })
        .await?;
    let page = Home {
        lang,
        live,
        series_allowed: true,
        tabs: library_tabs(lang, libraries, &Shown::Home),
        featured,
        banners: state.features.is_enabled(FeatureType::Banners),
        reading,
        latest,
    };
    Ok(super::html(&ctx, Some(&who), lang.t("Home"), &page))
}

/// The series added last, newest first, with their tags and the names of their credits when the caller may see them.
fn featured(
    connection: &mut SqliteConnection,
    caller: &Caller,
    context: &ReadContext,
    tags: bool,
    persons: bool,
) -> QueryResult<Vec<Featured>> {
    let ids = first_by(connection, caller, OrderKey::Created, FEATURED)?;
    let mut found = load_series(connection, context, &ids)?;
    found.sort_by_key(|serie| ids.iter().position(|id| *id == serie.id));
    found
        .into_iter()
        .map(|serie| {
            let mut names: Vec<String> = Vec::new();
            if persons {
                let credited: Vec<i64> = serie.persons.iter().map(|credit| credit.person_id).collect();
                let known = person_names(connection, &credited)?;
                for id in credited {
                    if let Some((_, name)) = known.iter().find(|(person, _)| *person == id)
                        && !names.contains(name)
                    {
                        names.push(name.clone());
                    }
                }
            }
            Ok(Featured {
                id: serie.id,
                title: serie.title,
                description: serie.description,
                tags: if tags {
                    tag_labels(connection, caller.visibility, &serie.tag_ids)?
                } else {
                    Vec::new()
                },
                persons: names.join(", "),
            })
        })
        .collect()
}
