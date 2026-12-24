//! The people who made the series: all of them by name, and a page each with their series, by role. Read only.

use askama::Template;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::lang::Lang;
use super::live::{Live, Part};
use super::session::WebUser;
use super::visit::Visit;
use super::{Tab, WebError};
use crate::access::Card;
use crate::error::ApiError;
use crate::query;
use crate::routes::persons::person_poster;
use crate::state::AppState;

#[derive(Template)]
#[template(path = "persons.html")]
struct Persons {
    lang: Lang,
    live: Live,
    /// By name.
    persons: Vec<(i64, String)>,
}

/// `GET /web/persons`: 403 without `ReadPersons` or with `Persons` off, as `api/persons`.
pub async fn list(State(state): State<AppState>, visit: Visit) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadPersons)?;
    let persons = state
        .db
        .run(move |connection| access.persons(connection).map_err(ApiError::from))
        .await?;
    let page = Persons {
        lang,
        live: Live::of(&[Part::People]),
        persons,
    };
    Ok(visit.page(lang.t("People"), &page))
}

#[derive(Template)]
#[template(path = "person.html")]
struct PersonPage {
    lang: Lang,
    live: Live,
    id: i64,
    name: String,
    description: String,
    /// All roles, then each they have; none for a person without series.
    roles: Vec<Tab>,
    /// Those of the role chosen; `None` to a user who may not see series.
    series: Option<Vec<Card>>,
}

/// `GET /web/persons/{id}`: the person with their series, all or, with `role`, those they have it in; a role they do
/// not have is all of them. 404 when there is none.
pub async fn person(
    State(state): State<AppState>,
    visit: Visit,
    Path(id): Path<i64>,
    RawQuery(raw): RawQuery,
) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadPersons)?;
    let series_allowed = access.holds(Permission::ReadSeries);
    let person = state
        .db
        .run(move |connection| access.person(connection, id))
        .await?
        .ok_or(WebError(StatusCode::NOT_FOUND))?;
    let chosen = query::pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "role").then(|| value.parse::<i64>().ok())?)
        .filter(|chosen| person.roles.iter().any(|(role, _)| role == chosen));
    let mut roles: Vec<Tab> = Vec::new();
    if !person.roles.is_empty() {
        roles.push(Tab {
            name: lang.t("All roles").to_owned(),
            href: format!("/web/persons/{id}"),
            selected: chosen.is_none(),
        });
    }
    roles.extend(person.roles.into_iter().map(|(role, name)| Tab {
        name,
        href: format!("/web/persons/{id}?role={role}"),
        selected: chosen == Some(role),
    }));
    let series = person
        .series
        .into_iter()
        .filter(|(_, held)| chosen.is_none_or(|chosen| held.contains(&chosen)))
        .map(|(card, _)| card)
        .collect();
    let page = PersonPage {
        lang,
        live: Live::of(&[Part::People, Part::Cards]),
        id: person.id,
        name: person.name,
        description: person.description,
        roles,
        series: series_allowed.then_some(series),
    };
    Ok(visit.page(&page.name, &page))
}

/// `GET /web/persons/{id}/poster`: the API's, with the cookie.
pub async fn poster(
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    let mut response = person_poster(state, user.caller, id, headers).await?;
    // As the pictures of the series.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(response)
}
