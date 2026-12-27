//! The user's own figures, those of `api/me/stats`. Read only.

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use super::WebError;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::Visit;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "stats.html")]
struct Stats {
    lang: Lang,
    live: Live,
    stats: manax_library::dto::stats::UserStatsDto,
    /// The series of the rank given most, the full length of a bar.
    most_ranked: i32,
}

/// `GET /web/stats`: 403 without `ReadSelfStats`, as `api/me/stats`.
pub async fn page(State(state): State<AppState>, visit: Visit) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    let stats = state
        .db
        .run(move |connection| access.stats(connection))
        .await?
        .ok_or(WebError(StatusCode::FORBIDDEN))?;
    let most_ranked = stats.ranks.iter().map(|item| item.count).max().unwrap_or(0);
    let page = Stats {
        lang,
        live: Live::of(&[Part::Stats]),
        stats,
        most_ranked,
    };
    Ok(visit.page(lang.t("Statistics"), &page))
}
