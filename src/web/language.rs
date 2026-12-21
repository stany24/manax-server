//! The language switch of the layout: the choice is a cookie, which comes before `Accept-Language`.

use axum::Form;
use axum::http::header::REFERER;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use super::WebError;
use super::lang::Lang;
use super::login::redirect;
use super::request::{Ctx, LANGUAGE_COOKIE, path_of};
use super::session::web_path;

/// A year.
const LIFETIME_SECONDS: u32 = 365 * 24 * 60 * 60;

#[derive(Deserialize)]
pub struct LanguageForm {
    lang: String,
}

/// Remembers the language and shows the page the user was on again; 400 for a language there is no catalogue of.
pub async fn choose(ctx: Ctx, headers: HeaderMap, Form(form): Form<LanguageForm>) -> Result<Response, WebError> {
    let lang = Lang::of_code(&form.lang).ok_or(WebError(StatusCode::BAD_REQUEST))?;
    let back = headers
        .get(REFERER)
        .and_then(|referer| referer.to_str().ok())
        .and_then(path_of)
        .and_then(web_path)
        .unwrap_or("/web");
    let secure = if ctx.secure { "; Secure" } else { "" };
    let cookie = format!(
        "{LANGUAGE_COOKIE}={}; HttpOnly; SameSite=Lax; Path=/web; Max-Age={LIFETIME_SECONDS}{secure}",
        lang.code()
    );
    Ok(redirect(back, Some(cookie)))
}
