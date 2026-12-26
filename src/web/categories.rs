//! The user's categories: their own, in their order, with their series (hidden ones left out, as in the API), which
//! may be selected to change their categories ([`super::batch`]). No push event is sent for
//! categories: the page is live for the series on it, not for the categories themselves.

use askama::Template;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::batch::Actions;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::Visit;
use super::{Tab, WebError};
use crate::access::Card;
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
    actions: Actions,
}

/// `GET /web/categories`: the category asked for (`category`), else the first. 403 without `ReadMyCategories` or with
/// `UserCategories` off, as `api/me/categories`.
pub async fn page(State(state): State<AppState>, visit: Visit, RawQuery(raw): RawQuery) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadMyCategories)?;
    let asked: Option<i64> = query::pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "category").then(|| value.parse().ok())?);
    let (tabs, series, actions) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let categories = categories_of(connection, access.user_id(), access.visibility())?;
            let shown = categories
                .iter()
                .find(|category| Some(category.id) == asked)
                .or(categories.first());
            let series = match shown {
                Some(category) => Some(access.cards(connection, &category.serie_ids)?),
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
            let actions = Actions::load(&access, connection)?;
            Ok((tabs, series, actions))
        })
        .await?;
    let page = Categories {
        lang,
        live: Live::of(&[Part::Cards]),
        tabs,
        series,
        actions,
    };
    Ok(visit.page(lang.t("Categories"), &page))
}
