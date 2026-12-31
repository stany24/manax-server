//! The account of the signed-in user, a tab of the settings page as in the client: changing the password.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::password::SPECIAL_CHARACTERS;
use serde::Deserialize;

use super::lang::Lang;
use super::login::{redirect, session_cookie, with_retry_after};
use super::settings::{Panel, tabs};
use super::visit::Visit;
use super::{Tab, WebError};
use crate::address::ClientAddress;
use crate::auth::change_password::change_password;
use crate::auth::tokens::WebSignIn;
use crate::routes::limits;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "account.html")]
struct Account<'a> {
    lang: Lang,
    tabs: Vec<Tab>,
    username: &'a str,
    min_length: u32,
    /// The special characters of the password rule.
    special: &'static str,
    at_least: String,
    error: Option<&'static str>,
    changed: bool,
}

/// The tab, with why a change was refused or that it was made.
pub fn page(state: &AppState, visit: &Visit, error: Option<&'static str>, changed: bool) -> Response {
    let lang = visit.lang;
    let min_length = limits::current_rules(state).min_length;
    let page = Account {
        lang,
        tabs: tabs(lang, Panel::Account),
        username: visit.user.username(),
        min_length,
        special: SPECIAL_CHARACTERS,
        at_least: lang.t("At least {} characters").replace("{}", &min_length.to_string()),
        error,
        changed,
    };
    visit.page(lang.t("UI settings"), &page)
}

#[derive(Deserialize)]
pub struct PasswordForm {
    current: String,
    password: String,
    confirmation: String,
}

/// `POST /web/settings`: changes the password as the API does, which ends every session of the user, and goes on with
/// a new one. Refused, the tab again with why: 400 for a new password that breaks the rule or is not confirmed, 401
/// for a wrong current one, 429 while locked out.
pub async fn change(
    State(state): State<AppState>,
    ClientAddress(address): ClientAddress,
    visit: Visit,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let lang = visit.lang;
    let refused = |status: StatusCode, message: &'static str| {
        let mut response = page(&state, &visit, Some(message), false);
        if response.status() == StatusCode::OK {
            *response.status_mut() = status;
        }
        response
    };
    if form.password != form.confirmation {
        return Ok(refused(StatusCode::BAD_REQUEST, lang.t("The passwords do not match.")));
    }
    let user_id = visit.user.caller.user_id();
    let changed = change_password::<WebSignIn>(&state, user_id, form.current, form.password, address.to_string()).await;
    let error = match changed {
        Ok((opened, _)) => {
            let cookie = session_cookie(&opened, visit.is_secure());
            return Ok(redirect("/web/settings?tab=account&changed=true", Some(cookie)));
        }
        Err(error) => error,
    };
    let message = match error.status {
        StatusCode::BAD_REQUEST => lang.t("The new password does not meet the rules."),
        StatusCode::UNAUTHORIZED => lang.t("Wrong current password."),
        StatusCode::TOO_MANY_REQUESTS => lang.t("Too many attempts. Try again later."),
        _ => return Err(error.into()),
    };
    Ok(with_retry_after(refused(error.status, message), error.retry_after))
}
