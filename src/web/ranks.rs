//! The tier list: every serie under the rank the user gave it, best first as the client lists them, over those without
//! one. `ranks.js` moves them and sends the change to `batch::rank`. The scale changing is told by push, so the page is
//! live; a rank given elsewhere is not.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::WebError;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::Visit;
use crate::access::TierList;
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "ranks.html")]
struct Ranks {
    lang: Lang,
    live: Live,
    list: TierList,
    /// The ranks the user may give, best first; empty when they may give none.
    ranks: Vec<(i64, String)>,
}

/// `GET /web/ranks`: 403 without `ReadRanks` or with `Ranks` off, as `api/me/ranks`.
pub async fn page(State(state): State<AppState>, visit: Visit) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadRanks)?;
    let (list, ranks) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            Ok((access.tier_list(connection)?, access.ranks_to_give(connection)?))
        })
        .await?;
    let page = Ranks {
        lang,
        live: Live::of(&[Part::RankNames, Part::Covers]),
        list,
        ranks: ranks.into_iter().map(|rank| (rank.id, rank.name)).collect(),
    };
    Ok(visit.page(lang.t("Tier list"), &page))
}
