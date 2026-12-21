//! The look of the web UI, the client's appearance settings: language, accent and series previews. Kept by the browser
//! (the language in a cookie, the rest in `localStorage`, read and applied by `ui.js`): the server stores none of it.

use askama::Template;
use axum::extract::State;
use axum::response::Response;

use super::lang::Lang;
use super::request::Ctx;
use super::session::WebUser;
use super::{Who, assets};
use crate::state::AppState;

/// The accents offered, the first by default: those of the client's `theme.rs`.
const ACCENTS: [&str; 8] = [
    "#E5484D", "#F76B15", "#FFB224", "#30A46C", "#12A594", "#3E8EF7", "#8E4EC6", "#D6409F",
];

#[derive(Template)]
#[template(path = "settings.html")]
struct Settings {
    lang: Lang,
    accents: [&'static str; 8],
    /// The cover of the sample.
    cover: &'static str,
}

/// `GET /web/settings`: open to every signed-in user.
pub async fn page(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Response {
    let lang = ctx.lang;
    let page = Settings {
        lang,
        accents: ACCENTS,
        cover: &assets::urls().icon,
    };
    super::html(&ctx, Some(&Who::of(&user, &state)), lang.t("UI settings"), &page)
}
