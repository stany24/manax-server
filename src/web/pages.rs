use askama::Template;
use axum::response::Response;

use super::lang::Lang;
use super::request::Ctx;
use super::session::WebUser;

#[derive(Template)]
#[template(path = "home.html")]
struct Home<'a> {
    lang: Lang,
    username: &'a str,
}

pub async fn home(ctx: Ctx, user: WebUser) -> Response {
    let lang = ctx.lang;
    super::html(
        &ctx,
        Some(user.username()),
        lang.t("Home"),
        &Home {
            lang,
            username: user.username(),
        },
    )
}
