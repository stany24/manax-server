//! The look of the web UI, the client's appearance settings: language, accent, order of the chapters and series
//! previews. Kept by the browser (the language and the order of the chapters in cookies, as the server writes the pages
//! by them, the rest in `localStorage`, read and applied by `ui.js`): the server stores none of it. The page has a second
//! tab, [`account`].

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::dto::permission::Permission;
use serde::Deserialize;

use super::dropdown::{Choice, Dropdown};
use super::lang::Lang;
use super::language::choice;
use super::login::redirect;
use super::request::{CHAPTER_ORDER_COOKIE, Ctx, MAX_AGE_RATING_COOKIE, OLDEST_FIRST};
use super::visit::Visit;
use super::{Tab, WebError, account, assets};
use crate::error::ApiError;
use crate::state::AppState;

/// The accents offered, the first by default: those of the client's `theme.rs`.
const ACCENTS: [&str; 8] = [
    "#E5484D", "#F76B15", "#FFB224", "#30A46C", "#12A594", "#3E8EF7", "#8E4EC6", "#D6409F",
];

#[derive(Template)]
#[template(path = "settings.html")]
struct Settings {
    lang: Lang,
    tabs: Vec<Tab>,
    accents: [&'static str; 8],
    newest_first: bool,
    /// The maximum age rating of the home page; none for a user who may not read the age ratings.
    max_age_rating: Option<Dropdown>,
    /// The cover of the sample.
    cover: &'static str,
}

/// A tab of the settings page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Appearance,
    Account,
}

pub fn tabs(lang: Lang, shown: Panel) -> Vec<Tab> {
    let tab = |name: &str, href: &str, panel: Panel| Tab {
        name: name.to_owned(),
        href: href.to_owned(),
        selected: panel == shown,
    };
    vec![
        tab(lang.t("Appearance"), "/web/settings", Panel::Appearance),
        tab(lang.t("Account"), "/web/settings?tab=account", Panel::Account),
    ]
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    /// `account`; anything else is the appearance.
    tab: Option<String>,
    /// Set once the password was changed.
    changed: Option<String>,
}

/// `GET /web/settings`: open to every signed-in user.
pub async fn page(
    State(state): State<AppState>,
    visit: Visit,
    Query(query): Query<SettingsQuery>,
) -> Result<Response, WebError> {
    if query.tab.as_deref() == Some("account") {
        return Ok(account::page(&state, &visit, None, query.changed.is_some()));
    }
    let (lang, access) = (visit.lang, visit.access.clone());
    let ratings = if access.holds(Permission::ReadAgeRatings) {
        let ratings = state
            .db
            .run(move |connection| Ok::<_, ApiError>(access.age_rating_limits(connection)?))
            .await?;
        Some(ratings)
    } else {
        None
    };
    let page = Settings {
        lang,
        tabs: tabs(lang, Panel::Appearance),
        accents: ACCENTS,
        newest_first: visit.newest_first,
        max_age_rating: ratings.map(|ratings| age_choice(lang, ratings, visit.max_age_rating)),
        cover: &assets::urls().icon,
    };
    Ok(visit.page(lang.t("UI settings"), &page))
}

/// "No limit", then each rating. Checked is the highest one within the maximum chosen, which leaves out the same
/// series; a maximum below them all, its rating deleted, is offered as its value.
fn age_choice(lang: Lang, ratings: Vec<(i64, String)>, chosen: Option<i64>) -> Dropdown {
    let reached = chosen.and_then(|max| ratings.iter().rposition(|(value, _)| *value <= max));
    let mut choices = vec![Choice::new("", lang.t("No limit"), chosen.is_none())];
    if let (Some(max), None) = (chosen, reached) {
        choices.push(Choice::named(max, max.to_string(), true));
    }
    choices.extend(
        ratings
            .into_iter()
            .enumerate()
            .map(|(index, (value, name))| Choice::named(value, name, reached == Some(index))),
    );
    Dropdown::new(lang.t("Maximum age rating"), "max", choices)
}

#[derive(Deserialize)]
pub struct MaxAgeRatingForm {
    /// Empty for no limit.
    max: String,
}

/// `POST /web/settings/max-age-rating`: remembers the maximum age rating of the home page, then shows the settings
/// again; 400 for what is neither empty nor a number.
pub async fn max_age_rating(ctx: Ctx, Form(form): Form<MaxAgeRatingForm>) -> Result<Response, WebError> {
    if !form.max.is_empty() && form.max.parse::<u32>().is_err() {
        return Err(WebError(StatusCode::BAD_REQUEST));
    }
    let cookie = choice(&ctx, MAX_AGE_RATING_COOKIE, &form.max);
    Ok(redirect("/web/settings", Some(cookie)))
}

#[derive(Deserialize)]
pub struct ChapterOrderForm {
    order: String,
}

/// `POST /web/settings/chapter-order`: remembers whether the serie page lists its chapters `newest` or `oldest` first,
/// then shows the settings again; 400 for another order.
pub async fn chapter_order(ctx: Ctx, Form(form): Form<ChapterOrderForm>) -> Result<Response, WebError> {
    if !["newest", OLDEST_FIRST].contains(&form.order.as_str()) {
        return Err(WebError(StatusCode::BAD_REQUEST));
    }
    let cookie = choice(&ctx, CHAPTER_ORDER_COOKIE, &form.order);
    Ok(redirect("/web/settings", Some(cookie)))
}
