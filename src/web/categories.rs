//! The user's categories: their own, in their order, each a list of series searched, filtered and sorted as those of
//! [`super::series`] (hidden ones left out, as in the API), which may be selected to change their categories
//! ([`super::batch`]). No push event is sent for categories: the page is live for the series on it, not for the
//! categories themselves.

use askama::Template;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::UserCategoryDto;

use super::batch::Actions;
use super::lang::Lang;
use super::live::{Live, Part};
use super::series::{Filters, Found, ListPart, Listing, Place, Results};
use super::visit::{Visit, part};
use super::{Tab, WebError};
use crate::error::ApiError;
use crate::routes::user_categories::categories_of;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "categories.html")]
struct Categories<'a> {
    lang: Lang,
    live: Live,
    /// One per category, as in the client.
    tabs: Vec<Tab>,
    /// The series of the one shown; none without a category, or when it is empty.
    list: Option<(Filters<'a>, Results<'a>)>,
    actions: Actions,
}

/// The category asked for, else the first.
pub(super) fn shown(categories: &[UserCategoryDto], asked: Option<i64>) -> Option<&UserCategoryDto> {
    categories
        .iter()
        .find(|category| Some(category.id) == asked)
        .or(categories.first())
}

/// `GET /web/categories`: the category asked for (`category`), else the first, answered whole or in part as the list of
/// series. 403 without `ReadMyCategories` or with `UserCategories` off, as `api/me/categories`.
pub async fn page(State(state): State<AppState>, visit: Visit, RawQuery(raw): RawQuery) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadMyCategories)?;
    let listing = Listing::parse(Place::Categories, raw.as_deref());
    let alone = ListPart::of(&visit);
    let (tabs, found, actions) = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            let categories = categories_of(connection, access.user_id(), access.visibility())?;
            let shown = shown(&categories, listing.category);
            let id = shown.map(|category| category.id);
            let empty = shown.is_none_or(|category| category.serie_ids.is_empty());
            // The form asks for its results even when the category was emptied meanwhile.
            let found = if id.is_some() && (alone.is_some() || !empty) {
                Some(Found::load(connection, &access, listing, id)?)
            } else {
                None
            };
            let tabs = categories
                .into_iter()
                .map(|category| Tab {
                    href: format!("/web/categories?category={}", category.id),
                    selected: Some(category.id) == id,
                    name: category.name,
                })
                .collect();
            Ok((tabs, found, Actions::load(&access, connection)?))
        })
        .await?;
    if let (Some(alone), Some(found)) = (alone, &found) {
        return Ok(part(&found.results(lang, alone == ListPart::Results)));
    }
    let page = Categories {
        lang,
        live: Live::of(&[Part::TagChoice, Part::Cards]),
        tabs,
        list: found
            .as_ref()
            .map(|found| (found.filters(lang), found.results(lang, false))),
        actions,
    };
    Ok(visit.page(lang.t("Categories"), &page))
}
