//! A page asked for by a signed-in user, from the request to its answer. [`Visit`] is all a page handler takes: the
//! language, who asks and what they get of the data, and [`Visit::page`] to answer in the layout or, to htmx, alone.
//! The pages of nobody (sign-in, refusals) answer through [`page_for`].

use askama::Template;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;

use super::lang::Lang;
use super::request::{Ctx, OnScreen};
use super::session::WebUser;
use super::{assets, live};
use crate::access::Access;
use crate::state::AppState;

pub struct Visit {
    pub lang: Lang,
    /// Whether the last chapter of a serie comes first.
    pub newest_first: bool,
    /// The maximum age rating chosen for the home page.
    pub max_age_rating: Option<i64>,
    /// The `id` of the element an htmx request swaps into, when it is one of the page's own parts.
    pub part: Option<String>,
    /// Set when the page is asked for again by `live.js`.
    pub live: Option<OnScreen>,
    pub user: WebUser,
    pub access: Access,
    ctx: Ctx,
}

impl Visit {
    /// How many pages of `size` cards to answer at once: those on screen when `live.js` asks, else one.
    pub fn pages(&self, size: usize) -> usize {
        self.live.map_or(1, |shown| shown.pages(size))
    }

    /// What the home page shows: see [`Access::on_home`].
    pub fn home_access(&self) -> Access {
        self.access.clone().on_home(self.max_age_rating)
    }

    /// Whether the browser came over HTTPS, for the cookie of its session.
    pub fn is_secure(&self) -> bool {
        self.ctx.secure
    }

    pub fn page<T: Template>(&self, title: &str, content: &T) -> Response {
        page_for(&self.ctx, Some((&self.user, &self.access)), title, content)
    }
}

impl FromRequestParts<AppState> for Visit {
    /// The way to the sign-in page, as [`WebUser`]'s.
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let user = WebUser::from_request_parts(parts, state).await?;
        let ctx = Ctx::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self {
            lang: ctx.lang,
            newest_first: ctx.newest_first,
            max_age_rating: ctx.max_age_rating,
            part: ctx.target.clone().filter(|_| ctx.fragment),
            live: ctx.live,
            access: user.access(state),
            user,
            ctx,
        })
    }
}

/// The signed-in user as the layout shows them: their name, and which of the pages of their own the navigation
/// offers (each needs its feature on and its permission held, as the API route of it does).
pub(super) struct Who {
    pub(super) username: String,
    /// The first letter of the name, in the round beside it.
    pub(super) initial: String,
    pub(super) role: UserRole,
    pub(super) history: bool,
    pub(super) tags: bool,
    pub(super) persons: bool,
    pub(super) categories: bool,
    pub(super) ranks: bool,
    pub(super) stats: bool,
}

impl Who {
    pub(super) fn of(user: &WebUser, access: &Access) -> Self {
        Self {
            username: user.username().to_owned(),
            initial: user
                .username()
                .chars()
                .next()
                .map(|first| first.to_uppercase().collect())
                .unwrap_or_default(),
            role: user.role,
            history: access.reads_progress(),
            tags: access.holds(Permission::ReadTags),
            persons: access.holds(Permission::ReadPersons),
            categories: access.holds(Permission::ReadMyCategories),
            ranks: access.holds(Permission::ReadRanks),
            stats: access.holds(Permission::ReadSelfStats),
        }
    }
}

/// The entry of the navigation a path is under, empty for none. A page swapped in tells it to `ui.js`.
fn section(path: &str) -> &'static str {
    match path {
        "/web/history" => "history",
        "/web/tags" => "tags",
        "/web/persons" => "persons",
        "/web/categories" => "categories",
        "/web/ranks" => "ranks",
        "/web/stats" => "stats",
        "/web/settings" => "settings",
        "/web/more" => "more",
        "/web" | "/web/series" => "home",
        path if path.starts_with("/web/series/") || path.starts_with("/web/chapters/") => "home",
        path if path.starts_with("/web/persons/") => "persons",
        // What its buttons do answers the page.
        path if path.starts_with("/web/history/") => "history",
        _ => "",
    }
}

/// The sections the More entry of the bottom bar stays marked on: its page and those opened from it.
const UNDER_MORE: &str = "more history tags persons ranks stats settings";

#[derive(Template)]
#[template(path = "layout.html")]
struct Layout<'a> {
    lang: Lang,
    title: &'a str,
    who: Option<Who>,
    content: &'a str,
    section: &'static str,
    /// What the events of the push channel change.
    events: &'static str,
    urls: &'a assets::Urls,
    more_sections: &'static str,
}

impl Layout<'_> {
    fn is_under_more(&self) -> bool {
        self.more_sections.split(' ').any(|section| section == self.section)
    }
}

/// A page for this user, or for nobody: the content in the layout, or for an htmx request the content alone, with its
/// title, which htmx takes, and its section.
pub fn page_for<T: Template>(ctx: &Ctx, user: Option<(&WebUser, &Access)>, title: &str, content: &T) -> Response {
    let section = section(&ctx.path);
    answer(content.render().and_then(|content| {
        if ctx.fragment {
            return Ok(format!(
                "<title>{} · Manax</title>{content}<span hidden data-at=\"{section}\"></span>",
                escape(title)
            ));
        }
        Layout {
            lang: ctx.lang,
            title,
            who: user.map(|(user, access)| Who::of(user, access)),
            content: &content,
            section,
            events: live::events(),
            urls: assets::urls(),
            more_sections: UNDER_MORE,
        }
        .render()
    }))
}

/// A part of a page, swapped into it: no title, no layout.
pub fn part<T: Template>(content: &T) -> Response {
    answer(content.render())
}

fn answer(rendered: askama::Result<String>) -> Response {
    match rendered {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )],
            body,
        )
            .into_response(),
        Err(error) => {
            tracing::error!(%error, "a page could not be rendered");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
