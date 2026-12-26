//! The More page: what the bottom bar of touch screens and narrow windows has no room for.

use askama::Template;
use axum::response::Response;
use manax_library::dto::user::UserRole;

use super::lang::Lang;
use super::visit::{Visit, Who};

#[derive(Template)]
#[template(path = "more.html")]
struct More {
    lang: Lang,
    who: Who,
}

/// `GET /web/more`: open to every signed-in user, its entries as the sidebar's.
pub async fn page(visit: Visit) -> Response {
    let lang = visit.lang;
    let page = More {
        lang,
        who: Who::of(&visit.user, &visit.access),
    };
    visit.page(lang.t("More"), &page)
}
