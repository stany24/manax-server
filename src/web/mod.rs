//! The web UI, served at `/web`: server-rendered pages (askama) that htmx swaps in without reloading, for reading, not
//! administration. Off, the `WebUi` feature, every path is 404 as if it did not exist. A user signs in with a form and
//! holds a cookie session ([`session`]), accepted here and nowhere else: the API stays Bearer-only. The pages are not
//! API: they live outside `routes/`, out of `ApiDoc`.
//!
//! Every answer goes through [`guard`]: the feature gate, the CSRF check of requests that change something, the
//! security headers, and HTML pages for the refusals (a handler answers a bare status, which the guard turns into a
//! page in the layout).

mod assets;
mod categories;
pub mod lang;
mod language;
mod live;
mod login;
mod pages;
mod push;
mod ranks;
mod reader;
pub mod request;
mod series;
pub mod session;
mod settings;
mod stats;

use askama::Template;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;
use tower_http::catch_panic::CatchPanicLayer;

use self::lang::Lang;
use self::request::{Ctx, peer, session_cookie};
use crate::error::{Answered, ApiError};
use crate::state::AppState;

/// What the pages are allowed to load: this server's files only, no inline script or style, no frames.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; \
    connect-src 'self'; font-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

pub fn routes(state: AppState) -> Router<AppState> {
    let web = Router::new()
        .route("/web", get(pages::home))
        .route("/web/series", get(series::list))
        .route("/web/series/{id}", get(series::serie))
        .route("/web/series/{id}/poster", get(series::poster))
        .route("/web/series/{id}/banner", get(series::banner))
        .route("/web/chapters/{id}", get(reader::reader))
        .route("/web/chapters/{id}/layout", get(reader::layout))
        .route("/web/chapters/{id}/pages/{number}", get(reader::page))
        .route("/web/chapters/{id}/progress", post(reader::progress))
        .route("/web/chapters/{id}/mark-read", post(reader::mark_read))
        .route("/web/chapters/{id}/mark-unread", post(reader::mark_unread))
        .route("/web/chapters/{id}/mark-before", post(reader::mark_before))
        .route("/web/categories", get(categories::page))
        .route("/web/ranks", get(ranks::page))
        .route("/web/stats", get(stats::page))
        .route("/web/settings", get(settings::page))
        .route("/web/push", get(push::connect))
        .route("/web/login", get(login::page).post(login::sign_in))
        .route("/web/logout", post(login::sign_out))
        .route("/web/language", post(language::choose))
        .route("/web/static/{version}/{name}", get(assets::serve))
        .route("/web/", any(not_found))
        .route("/web/{*path}", any(not_found))
        .layer(CatchPanicLayer::custom(panicked))
        .layer(axum::middleware::from_fn_with_state(state, guard));
    Router::new().route("/", get(root)).merge(web)
}

/// The signed-in user as the layout shows them: their name, and which of the pages of their own the navigation
/// offers (each needs its feature on and its permission held, as the API route of it does).
pub struct Who {
    pub username: String,
    /// The first letter of the name, in the round beside it.
    pub initial: String,
    pub role: UserRole,
    pub categories: bool,
    pub ranks: bool,
    pub stats: bool,
}

impl Who {
    pub fn of(user: &session::WebUser, state: &AppState) -> Self {
        let may = |permission| user.caller.allow(&state.features, permission).is_ok();
        Self {
            username: user.username().to_owned(),
            initial: user
                .username()
                .chars()
                .next()
                .map(|first| first.to_uppercase().collect())
                .unwrap_or_default(),
            role: user.role,
            categories: may(Permission::ReadMyCategories),
            ranks: may(Permission::ReadRanks),
            stats: may(Permission::ReadSelfStats),
        }
    }
}

/// An underlined tab over a page, as the client's: a link to what it shows.
pub struct Tab {
    pub name: String,
    pub href: String,
    pub selected: bool,
}

/// The entry of the navigation a path is under, empty for none. `ui.js` has the same rule for the pages htmx swaps in.
fn section(path: &str) -> &'static str {
    match path {
        "/web/categories" => "categories",
        "/web/ranks" => "ranks",
        "/web/stats" => "stats",
        "/web/settings" => "settings",
        "/web" | "/web/series" => "home",
        path if path.starts_with("/web/series/") || path.starts_with("/web/chapters/") => "home",
        _ => "",
    }
}

/// A refusal of a handler: a bare status, which [`guard`] turns into a page.
#[derive(Debug, Clone, Copy)]
pub struct WebError(pub StatusCode);

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

async fn not_found() -> WebError {
    WebError(StatusCode::NOT_FOUND)
}

/// `/` leads to the web UI while it is on.
async fn root(State(state): State<AppState>) -> Response {
    if state.features.is_enabled(FeatureType::WebUi) {
        Redirect::temporary("/web").into_response()
    } else {
        gone()
    }
}

/// What a path nobody serves answers: as the API's fallback does.
fn gone() -> Response {
    ApiError::not_found(ErrorCode::EndpointDoesNotExist).into_response()
}

/// A panic in a handler: logged by the pipeline as any, answered with a page by [`guard`].
fn panicked(payload: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let mut response = crate::pipeline::panicked(payload);
    response.headers_mut().remove(header::CONTENT_TYPE);
    *response.body_mut() = axum::body::Body::empty();
    response
}

async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !state.features.is_enabled(FeatureType::WebUi) {
        return gone();
    }
    let (mut parts, body) = request.into_parts();
    let peer = peer(&mut parts).await;
    let ctx = Ctx::of(peer, parts.uri.path(), &parts.headers, &state.config.trusted_proxies);
    let cookie = session_cookie(&parts.headers);
    let changes = !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS);
    let mut response = if changes && !ctx.same_origin(&parts.headers) {
        tracing::warn!(
            "Refused {} {}: not from a page of this server",
            parts.method,
            crate::logging::sanitize(parts.uri.path())
        );
        StatusCode::FORBIDDEN.into_response()
    } else {
        next.run(Request::from_parts(parts, body)).await
    };

    let failed = response.status().is_client_error() || response.status().is_server_error();
    if failed && !is_html(response.headers()) {
        response = refusal_page(&state, &ctx, cookie.as_deref(), response).await;
    }
    if failed {
        // The pipeline leaves what is marked as answered: its own refusals are JSON.
        response.extensions_mut().insert(Answered);
    }
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        // One URL is a page and its fragment; both are about the user.
        headers.insert(header::VARY, HeaderValue::from_static("HX-Request, Accept-Language"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

fn is_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/html"))
}

/// The page for a refusal, in the layout and the language of the request; the status stays.
async fn refusal_page(state: &AppState, ctx: &Ctx, cookie: Option<&str>, mut response: Response) -> Response {
    let status = response.status();
    let user = match cookie {
        Some(token) => session::find(state, token).await.ok().flatten(),
        None => None,
    };
    let who = user.as_ref().map(|user| Who::of(user, state));
    let lang = ctx.lang;
    let (heading, message) = match status {
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
            (lang.t("Forbidden"), lang.t("You may not open this page."))
        }
        StatusCode::NOT_FOUND => (
            lang.t("Page not found"),
            lang.t("This page does not exist, or you may not see it."),
        ),
        StatusCode::TOO_MANY_REQUESTS => (lang.t("Too many requests"), lang.t("Try again in a moment.")),
        status if status.is_server_error() => (
            lang.t("Something went wrong"),
            lang.t("The server could not answer. Try again later."),
        ),
        _ => (lang.t("Request refused"), lang.t("The request could not be used.")),
    };
    let page = html(ctx, who.as_ref(), heading, &ErrorPage { lang, heading, message });
    let (page, body) = page.into_parts();
    response.headers_mut().remove(header::CONTENT_LENGTH);
    response.headers_mut().remove(header::CONTENT_TYPE);
    response.headers_mut().extend(page.headers);
    response.extensions_mut().insert(Answered);
    let mut response = Response::from_parts(response.into_parts().0, body);
    *response.status_mut() = status;
    response
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    lang: Lang,
    heading: &'static str,
    message: &'static str,
}

#[derive(Template)]
#[template(path = "layout.html")]
struct Layout<'a> {
    lang: Lang,
    title: &'a str,
    who: Option<&'a Who>,
    content: &'a str,
    section: &'static str,
    /// What the events of the push channel change.
    events: &'static str,
    urls: &'a assets::Urls,
}

/// A page: the content in the layout, or the content alone (with its title, which htmx takes) for an htmx request.
pub fn html<T: Template>(ctx: &Ctx, who: Option<&Who>, title: &str, content: &T) -> Response {
    let rendered = content.render().and_then(|content| {
        if ctx.fragment {
            Ok(format!("<title>{} · Manax</title>{content}", escape(title)))
        } else {
            Layout {
                lang: ctx.lang,
                title,
                who,
                content: &content,
                section: section(&ctx.path),
                events: live::events(),
                urls: assets::urls(),
            }
            .render()
        }
    });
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

/// A part of a page, swapped into it: no title, no layout.
pub fn part<T: Template>(content: &T) -> Response {
    match content.render() {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::lang::CATALOGUES;

    /// The English texts the templates and the code of the web UI ask a translation of: `.t("…")` and
    /// `.plural("…", …)`.
    fn asked() -> BTreeSet<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<_> = std::fs::read_dir(root.join("templates"))
            .unwrap()
            .map(|file| file.unwrap().path())
            .collect();
        files.extend(
            std::fs::read_dir(root.join("src/web"))
                .unwrap()
                .map(|file| file.unwrap().path())
                // The language's own tests ask for texts nobody translated.
                .filter(|path| path.extension().is_some_and(|e| e == "rs") && !path.ends_with("lang.rs")),
        );
        let mut texts = BTreeSet::new();
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            // The tests of this file are not asking either.
            let source = source.split("#[cfg(test)]").next().unwrap();
            for opener in [".t(\"", ".plural(\""] {
                for part in source.split(opener).skip(1) {
                    let text = part.split('"').next().unwrap();
                    texts.insert(text.replace("\\\"", "\""));
                }
            }
        }
        texts
    }

    #[test]
    fn every_text_the_pages_ask_for_is_in_every_catalogue() {
        let asked = asked();
        assert!(asked.len() > 10, "the scan found {} texts", asked.len());
        assert!(!CATALOGUES.is_empty());
        for catalogue in CATALOGUES {
            for text in &asked {
                assert!(
                    catalogue
                        .entries
                        .binary_search_by(|(id, _)| (*id).cmp(text.as_str()))
                        .is_ok(),
                    "{}: no translation of {text:?}",
                    catalogue.code
                );
            }
        }
    }

    #[test]
    fn no_catalogue_keeps_a_text_nobody_asks_for() {
        let asked = asked();
        for catalogue in CATALOGUES {
            for (text, _) in catalogue.entries {
                assert!(asked.contains(*text), "{}: {text:?} is not used", catalogue.code);
            }
        }
    }
}
