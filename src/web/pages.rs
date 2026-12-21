//! The home page: where the user left off, and what changed last.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use manax_library::dto::action::Action;
use manax_library::dto::permission::Permission;

use super::WebError;
use super::lang::Lang;
use super::request::Ctx;
use super::series::{Card, latest};
use super::session::WebUser;
use crate::error::ApiError;
use crate::routes::reads::continue_reading_of;
use crate::serie::load_series;
use crate::state::AppState;

/// Series shown under "continue reading", as the API's default count.
const CONTINUE_READING: usize = 20;

struct Reading {
    serie_id: i64,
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
    /// A user with no `ReadSeries` sees nothing to read.
    series_allowed: bool,
    reading: Vec<Reading>,
    latest: Vec<Card>,
}

pub async fn home(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let username = user.username().to_owned();
    let caller = user.caller;
    if caller.allow(&state.features, Permission::ReadSeries).is_err() {
        let page = Home {
            lang,
            series_allowed: false,
            reading: Vec::new(),
            latest: Vec::new(),
        };
        return Ok(super::html(&ctx, Some(&username), lang.t("Home"), &page));
    }
    let continuing = caller.allow_action(&state.features, Action::ReadProgress).is_ok();
    let context = caller.read_context(&state.features);
    let (reading, latest) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let mut reading = Vec::new();
            if continuing {
                let items = continue_reading_of(connection, caller.visibility, caller.user_id(), CONTINUE_READING)?;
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
                        title: title.clone(),
                        number: item.chapter.number,
                        page: item.read.map(|read| read.page + 1),
                        pages: item.chapter.number_of_pages,
                    });
                }
            }
            Ok((reading, latest(connection, &caller, &context)?))
        })
        .await?;
    let page = Home {
        lang,
        series_allowed: true,
        reading,
        latest,
    };
    Ok(super::html(&ctx, Some(&username), lang.t("Home"), &page))
}
