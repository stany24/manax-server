//! The user's categories: their own, in their order, with their series (hidden ones left out, as in the API). Read
//! only. No push event is sent for categories, so the page is not live.

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::request::Ctx;
use super::series::{Card, cards};
use super::session::WebUser;
use super::{WebError, Who};
use crate::error::ApiError;
use crate::routes::user_categories::categories_of;
use crate::state::AppState;

struct Category {
    name: String,
    series: Vec<Card>,
}

#[derive(Template)]
#[template(path = "categories.html")]
struct Categories {
    lang: Lang,
    categories: Vec<Category>,
}

/// `GET /web/categories`: 403 without `ReadMyCategories` or with `UserCategories` off, as `api/me/categories`.
pub async fn page(ctx: Ctx, State(state): State<AppState>, user: WebUser) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let caller = user.caller;
    caller
        .allow(&state.features, Permission::ReadMyCategories)
        .map_err(|_| WebError(StatusCode::FORBIDDEN))?;
    let context = caller.read_context(&state.features);
    let categories = state
        .db
        .run(move |connection| -> Result<Vec<Category>, ApiError> {
            categories_of(connection, caller.user_id(), caller.visibility)?
                .into_iter()
                .map(|category| {
                    Ok(Category {
                        name: category.name,
                        series: cards(connection, &context, &category.serie_ids)?,
                    })
                })
                .collect()
        })
        .await?;
    let page = Categories { lang, categories };
    Ok(super::html(&ctx, Some(&who), lang.t("Categories"), &page))
}
