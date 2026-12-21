//! The user's own figures, those of `api/me/stats`. Read only.

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::request::Ctx;
use super::session::WebUser;
use super::{WebError, Who};
use crate::routes::stats::self_stats_of;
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
pub async fn page(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    caller
        .require(Permission::ReadSelfStats)
        .map_err(|_| WebError(StatusCode::FORBIDDEN))?;
    let stats = state
        .db
        .run(move |connection| self_stats_of(connection, caller.user_id(), caller.visibility))
        .await?;
    let most_ranked = stats.ranks.iter().map(|item| item.count).max().unwrap_or(0);
    let page = Stats {
        lang,
        live: Live::of(&[Part::Stats]),
        stats,
        most_ranked,
    };
    Ok(super::html(&ctx, Some(&who), lang.t("Statistics"), &page))
}
