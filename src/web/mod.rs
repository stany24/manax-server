//! The web UI, served at `/web`: server-rendered pages (askama) that htmx swaps in without reloading, for reading, not
//! administration. Off, the `WebUi` feature, every path is 404 as if it did not exist. A user signs in with a form and
//! holds a cookie session ([`session`]), accepted here and nowhere else: the API stays Bearer-only. The pages are not
//! API: they live outside `routes/`, out of `ApiDoc`.
//!
//! Every answer goes through [`guard`]: the feature gate, the CSRF check of requests that change something, the
//! security headers, and the refusals (a handler answers a bare status, which the guard turns into a page in the
//! layout, or leaves bare where an image or a script asked). It reads the request once ([`Ctx`]) and the session at
//! most once ([`Session`]), for the handler and the refusal alike. A page handler takes a [`visit::Visit`].

mod account;
mod assets;
mod batch;
mod categories;
mod dropdown;
mod history;
pub mod lang;
mod language;
mod list;
mod live;
mod login;
mod more;
mod pages;
mod persons;
mod push;
mod ranks;
mod reader;
mod report;
pub mod request;
mod series;
pub mod session;
mod settings;
mod stats;
mod tags;
mod visit;

use askama::Template;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{any, get, post};
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use tower_http::catch_panic::CatchPanicLayer;

use self::lang::Lang;
use self::request::{Ctx, peer};
use self::session::Session;
use self::visit::page_for;
use crate::error::{Answered, ApiError};
use crate::state::AppState;

/// What the pages are allowed to load: this server's files only, no inline script or style, no frames.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; \
    connect-src 'self'; font-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// How the paths of a router are refused.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusals {
    /// By a page of the web UI: someone looks at the answer.
    Pages,
    /// By the status alone: the answer goes to an `<img>` or a script.
    Bare,
}

pub fn routes(state: AppState) -> Router<AppState> {
    let pages = Router::new()
        .route("/web", get(pages::home))
        .route("/web/series", get(series::list))
        .route("/web/series/{id}", get(series::serie))
        .route("/web/chapters/{id}", get(reader::reader))
        .route("/web/chapters/{id}/mark-read", post(reader::mark_read))
        .route("/web/chapters/{id}/mark-unread", post(reader::mark_unread))
        .route("/web/chapters/{id}/mark-before", post(reader::mark_before))
        .route("/web/chapters/{id}/report", get(report::pick))
        .route("/web/chapters/{id}/report/{problem}", post(report::send))
        .route("/web/more", get(more::page))
        .route("/web/history", get(history::page))
        .route("/web/history/clear", post(history::clear))
        .route("/web/history/{serie_id}/remove", post(history::remove))
        .route("/web/tags", get(tags::page))
        .route("/web/persons", get(persons::list))
        .route("/web/persons/{id}", get(persons::person))
        .route("/web/categories", get(categories::page))
        .route("/web/categories/ids", get(batch::category_ids))
        .route("/web/ranks", get(ranks::page))
        .route("/web/stats", get(stats::page))
        .route("/web/settings", get(settings::page).post(account::change))
        .route("/web/settings/chapter-order", post(settings::chapter_order))
        .route("/web/settings/max-age-rating", post(settings::max_age_rating))
        .route("/web/login", get(login::page).post(login::submit))
        .route("/web/logout", post(login::sign_out))
        .route("/web/language", post(language::choose))
        .route("/web/", any(not_found))
        .route("/web/{*path}", any(not_found));
    let files = Router::new()
        .route("/web/series/ids", get(batch::ids))
        .route("/web/series/batch/read", post(batch::read))
        .route("/web/series/batch/categories", post(batch::categories))
        .route("/web/series/batch/rank", post(batch::rank))
        .route("/web/series/{id}/poster", get(series::poster))
        .route("/web/series/{id}/banner", get(series::banner))
        .route("/web/persons/{id}/poster", get(persons::poster))
        .route("/web/chapters/{id}/layout", get(reader::layout))
        .route("/web/chapters/{id}/pages/{number}", get(reader::page))
        .route("/web/chapters/{id}/progress", post(reader::progress))
        .route("/web/push", get(push::connect))
        .route("/web/static/{version}/{name}", get(assets::serve));
    let guarded = |router: Router<AppState>, refusals: Refusals| {
        router
            .layer(CatchPanicLayer::custom(panicked))
            .layer(axum::middleware::from_fn_with_state((state.clone(), refusals), guard))
    };
    Router::new()
        .route("/", get(root))
        .merge(guarded(pages, Refusals::Pages))
        .merge(guarded(files, Refusals::Bare))
}

/// An underlined tab over a page, as the client's: a link to what it shows.
pub struct Tab {
    pub name: String,
    pub href: String,
    pub selected: bool,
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

async fn guard(State((state, refusals)): State<(AppState, Refusals)>, request: Request, next: Next) -> Response {
    if !state.features.is_enabled(FeatureType::WebUi) {
        return gone();
    }
    let (mut parts, body) = request.into_parts();
    let peer = peer(&mut parts).await;
    let ctx = Ctx::of(peer, parts.uri.path(), &parts.headers, &state.config.trusted_proxies);
    let session = Session::of(&parts.headers);
    let changes = !matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS);
    let mut response = if changes && !ctx.same_origin(&parts.headers) {
        tracing::warn!(
            "Refused {} {}: not from a page of this server",
            parts.method,
            crate::logging::sanitize(parts.uri.path())
        );
        StatusCode::FORBIDDEN.into_response()
    } else {
        parts.extensions.insert(ctx.clone());
        parts.extensions.insert(session.clone());
        next.run(Request::from_parts(parts, body)).await
    };

    if response.status().is_client_error() || response.status().is_server_error() {
        response = match refusals {
            Refusals::Bare => with_body(response, StatusCode::OK.into_response()),
            Refusals::Pages if is_html(response.headers()) => response,
            Refusals::Pages => {
                let page = refusal_page(&state, &ctx, &session, response.status()).await;
                with_body(response, page)
            }
        };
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

/// The refusal with the body of `other` for its own; its status and what else it says stay.
fn with_body(mut refusal: Response, other: Response) -> Response {
    let (other, body) = other.into_parts();
    refusal.headers_mut().remove(header::CONTENT_LENGTH);
    refusal.headers_mut().remove(header::CONTENT_TYPE);
    refusal.headers_mut().extend(other.headers);
    *refusal.body_mut() = body;
    refusal
}

/// The page for a refusal, in the layout and the language of the request.
async fn refusal_page(state: &AppState, ctx: &Ctx, session: &Session, status: StatusCode) -> Response {
    let user = session.user(state).await.ok().flatten();
    let access = user.map(|user| user.access(state));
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
    page_for(
        ctx,
        user.zip(access.as_ref()),
        heading,
        &ErrorPage { lang, heading, message },
    )
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    lang: Lang,
    heading: &'static str,
    message: &'static str,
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
