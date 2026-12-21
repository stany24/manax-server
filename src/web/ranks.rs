//! The ranks the user gave: the series of each rank of the scale, highest value first as the client lists them. Read only. A rank changing is
//! told by push, so the page is live.

use std::collections::HashMap;

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::request::Ctx;
use super::series::{Card, cards};
use super::session::WebUser;
use super::{WebError, Who};
use crate::error::ApiError;
use crate::routes::ranks::{my_ranks_of, scale};
use crate::state::AppState;

struct Group {
    name: String,
    series: Vec<Card>,
}

#[derive(Template)]
#[template(path = "ranks.html")]
struct Ranks {
    lang: Lang,
    live: Live,
    groups: Vec<Group>,
}

/// `GET /web/ranks`: 403 without `ReadRanks` or with `Ranks` off, as `api/me/ranks`.
pub async fn page(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    caller
        .allow(&state.features, Permission::ReadRanks)
        .map_err(|_| WebError(StatusCode::FORBIDDEN))?;
    let context = caller.read_context(&state.features);
    let groups = state
        .db
        .run(move |connection| -> Result<Vec<Group>, ApiError> {
            let mut given: HashMap<i64, Vec<i64>> = HashMap::new();
            for rank in my_ranks_of(connection, caller.user_id(), caller.visibility)? {
                given.entry(rank.rank_id).or_default().push(rank.serie_id);
            }
            let mut groups = Vec::new();
            for rank in scale(connection)?.into_iter().rev() {
                let Some(ids) = given.remove(&rank.id) else {
                    continue;
                };
                let series = cards(connection, &context, &ids, None)?;
                if !series.is_empty() {
                    groups.push(Group {
                        name: rank.name,
                        series,
                    });
                }
            }
            Ok(groups)
        })
        .await?;
    let page = Ranks {
        lang,
        live: Live::of(&[Part::RankNames, Part::Covers]),
        groups,
    };
    Ok(super::html(&ctx, Some(&who), lang.t("Ranks"), &page))
}
