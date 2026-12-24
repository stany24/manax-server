//! The look of the web UI, the client's appearance settings: language, accent, order of the chapters and series
//! previews. Kept by the browser (the language and the order of the chapters in cookies, as the server writes the pages
//! by them, the rest in `localStorage`, read and applied by `ui.js`): the server stores none of it.

use askama::Template;
use axum::Form;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use super::lang::Lang;
use super::language::choice;
use super::login::redirect;
use super::request::{CHAPTER_ORDER_COOKIE, Ctx, OLDEST_FIRST};
use super::visit::Visit;
use super::{WebError, assets};

/// The accents offered, the first by default: those of the client's `theme.rs`.
const ACCENTS: [&str; 8] = [
    "#E5484D", "#F76B15", "#FFB224", "#30A46C", "#12A594", "#3E8EF7", "#8E4EC6", "#D6409F",
];

#[derive(Template)]
#[template(path = "settings.html")]
struct Settings {
    lang: Lang,
    accents: [&'static str; 8],
    newest_first: bool,
    /// The cover of the sample.
    cover: &'static str,
}

/// `GET /web/settings`: open to every signed-in user.
pub async fn page(visit: Visit) -> Response {
    let lang = visit.lang;
    let page = Settings {
        lang,
        accents: ACCENTS,
        newest_first: visit.newest_first,
        cover: &assets::urls().icon,
    };
    visit.page(lang.t("UI settings"), &page)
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
