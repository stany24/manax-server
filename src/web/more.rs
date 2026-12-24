//! `/web/more`: on a phone, what the navigation has no room for, and the account.

use askama::Template;
use axum::response::Response;

use super::lang::Lang;
use super::visit::{Visit, Who};

#[derive(Template)]
#[template(path = "more.html")]
struct More {
    lang: Lang,
    who: Who,
}

/// `GET /web/more`: open to every signed-in user, with the links the navigation offers them.
pub async fn page(visit: Visit) -> Response {
    let page = More {
        lang: visit.lang,
        who: visit.who(),
    };
    visit.page(visit.lang.t("More"), &page)
}
