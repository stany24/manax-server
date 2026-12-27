//! The ranks the user gave: the series of each rank of the scale, highest value first as the client lists them. Read only. A rank changing is
//! told by push, so the page is live.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::WebError;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::Visit;
use crate::access::Cover;
use crate::error::ApiError;
use crate::state::AppState;

struct Group {
    name: String,
    series: Vec<Cover>,
}

#[derive(Template)]
#[template(path = "ranks.html")]
struct Ranks {
    lang: Lang,
    live: Live,
    groups: Vec<Group>,
}

/// `GET /web/ranks`: 403 without `ReadRanks` or with `Ranks` off, as `api/me/ranks`.
pub async fn page(State(state): State<AppState>, visit: Visit) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadRanks)?;
    let groups = state
        .db
        .run(move |connection| -> Result<_, ApiError> { Ok(access.ranked(connection)?) })
        .await?
        .into_iter()
        .map(|(name, series)| Group { name, series })
        .collect();
    let page = Ranks {
        lang,
        live: Live::of(&[Part::RankNames, Part::Covers]),
        groups,
    };
    Ok(visit.page(lang.t("Ranks"), &page))
}
