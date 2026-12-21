//! The user's categories: their own, in their order, with their series (hidden ones left out, as in the API). Read
//! only. No push event is sent for
//! categories: the page is live for the series on it, not for the categories themselves.

use askama::Template;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::request::Ctx;
use super::series::{Card, cards, progress_reader};
use super::session::WebUser;
use super::{Tab, WebError, Who};
use crate::error::ApiError;
use crate::query;
use crate::routes::user_categories::categories_of;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "categories.html")]
struct Categories {
    lang: Lang,
    live: Live,
    /// One per category, as in the client.
    tabs: Vec<Tab>,
    /// The series of the one shown; none without a category.
    series: Option<Vec<Card>>,
}

/// `GET /web/categories`: the category asked for (`category`), else the first. 403 without `ReadMyCategories` or with
/// `UserCategories` off, as `api/me/categories`.
pub async fn page(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    RawQuery(raw): RawQuery,
) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    caller
        .allow(&state.features, Permission::ReadMyCategories)
        .map_err(|_| WebError(StatusCode::FORBIDDEN))?;
    let asked: Option<i64> = query::pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "category").then(|| value.parse().ok())?);
    let context = caller.read_context(&state.features);
    let reader = progress_reader(&caller, &state);
    let (tabs, series) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let categories = categories_of(connection, caller.user_id(), caller.visibility)?;
            let shown = categories
                .iter()
                .find(|category| Some(category.id) == asked)
                .or(categories.first());
            let series = match shown {
                Some(category) => Some(cards(connection, &context, &category.serie_ids, reader)?),
                None => None,
            };
            let shown = shown.map(|category| category.id);
            let tabs = categories
                .into_iter()
                .map(|category| Tab {
                    href: format!("/web/categories?category={}", category.id),
                    selected: Some(category.id) == shown,
                    name: category.name,
                })
                .collect();
            Ok((tabs, series))
        })
        .await?;
    let page = Categories {
        lang,
        live: Live::of(&[Part::Cards]),
        tabs,
        series,
    };
    Ok(super::html(&ctx, Some(&who), lang.t("Categories"), &page))
}
