//! The series the user read, last read first, grouped by day: the entries of `api/me/history`. A click opens the chapter
//! read last. An entry is removed, or the history cleared, in place.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, SecondsFormat, Utc};
use manax_library::dto::permission::Permission;

use super::WebError;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::{Visit, part};
use crate::access::Access;
use crate::error::ApiError;
use crate::query;
use crate::routes::history::{unlist, unlist_all};
use crate::state::AppState;

/// Entries shown at once, as in the client.
const PAGE_SIZE: usize = 50;

struct Entry {
    serie_id: i64,
    chapter_id: i64,
    title: String,
    number: u32,
    /// In UTC: `ui.js` writes the day and the time again in the time zone of the browser.
    date: DateTime<Utc>,
    day: String,
    /// Whether the day is not the one of the entry above.
    starts_day: bool,
}

impl Entry {
    fn stamp(&self) -> String {
        stamp(self.date)
    }

    fn time(&self) -> String {
        self.date.format("%H:%M").to_string()
    }
}

/// Which entries are asked for.
#[derive(Clone, Copy)]
enum Span {
    /// The last ones.
    Last,
    /// The ones older than this.
    Before(DateTime<Utc>),
    /// All of them back to this one: what the page showed.
    BackTo(DateTime<Utc>),
}

/// The entries of `history_rows.html`: those of the page, or the older ones added to it.
#[derive(Template)]
#[template(path = "history_rows.html")]
struct Rows {
    lang: Lang,
    entries: Vec<Entry>,
    /// The address of the older ones, when there are any.
    older: Option<String>,
    /// Whether the user may remove an entry.
    editable: bool,
}

#[derive(Template)]
#[template(path = "history.html")]
struct History {
    lang: Lang,
    live: Live,
    rows: Rows,
}

/// A date for an address or a form, whole.
fn stamp(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn date_of(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text).ok().map(|date| date.to_utc())
}

async fn rows(state: &AppState, access: Access, lang: Lang, span: Span) -> Result<Rows, WebError> {
    let editable = access.holds(Permission::WriteChapterRead);
    let (count, before) = match span {
        Span::Last => (PAGE_SIZE, None),
        Span::Before(date) => (PAGE_SIZE, Some(date)),
        Span::BackTo(_) => (usize::MAX, None),
    };
    let mut found = state
        .db
        .run(move |connection| {
            // One more than shown, to know whether there are older ones.
            access
                .history(connection, count.saturating_add(1), before)
                .map_err(ApiError::from)
        })
        .await?;
    let shown = match span {
        Span::BackTo(oldest) => found
            .iter()
            .take_while(|(entry, _)| entry.date >= oldest)
            .count()
            .max(PAGE_SIZE),
        _ => PAGE_SIZE,
    };
    let more = found.len() > shown;
    found.truncate(shown);
    // The older entries follow the one they were asked from.
    let mut above = before.map(|date| date.date_naive());
    let entries: Vec<Entry> = found
        .into_iter()
        .map(|(entry, title)| {
            let day = entry.date.date_naive();
            Entry {
                serie_id: entry.chapter.serie_id,
                chapter_id: entry.chapter.id,
                title,
                number: entry.chapter.number,
                date: entry.date,
                day: lang.date(entry.date),
                starts_day: above.replace(day) != Some(day),
            }
        })
        .collect();
    let older = entries
        .last()
        .filter(|_| more)
        .map(|last| format!("/web/history?before={}", query::encode(&last.stamp())));
    Ok(Rows {
        lang,
        entries,
        older,
        editable,
    })
}

async fn show(state: &AppState, visit: &Visit, span: Span) -> Result<Response, WebError> {
    let lang = visit.lang;
    let page = History {
        lang,
        live: Live::of(&[Part::History]),
        rows: rows(state, visit.access.clone(), lang, span).await?,
    };
    Ok(visit.page(lang.t("History"), &page))
}

fn require_reads(access: &Access) -> Result<(), WebError> {
    if access.reads_progress() {
        Ok(())
    } else {
        Err(WebError(StatusCode::FORBIDDEN))
    }
}

/// `GET /web/history`: the last entries, or those older than `before`, alone when they are added to the page. 403
/// without the permissions of `api/me/history`.
pub async fn page(State(state): State<AppState>, visit: Visit, RawQuery(raw): RawQuery) -> Result<Response, WebError> {
    require_reads(&visit.access)?;
    let before = query::pairs(raw.as_deref().unwrap_or_default())
        .into_iter()
        .find_map(|(key, value)| (key == "before").then(|| date_of(&value))?);
    let span = before.map_or(Span::Last, Span::Before);
    if visit.part.as_deref() == Some("older") {
        return Ok(part(&rows(&state, visit.access.clone(), visit.lang, span).await?));
    }
    show(&state, &visit, span).await
}

/// `POST /web/history/{serie_id}/remove`: as `DELETE api/me/history/{serie_id}`, then the page again, as far back as
/// it was shown (`until`, once for each part of it).
pub async fn remove(
    State(state): State<AppState>,
    visit: Visit,
    Path(serie_id): Path<i64>,
    body: Bytes,
) -> Result<Response, WebError> {
    require_reads(&visit.access)?;
    visit.access.require(Permission::WriteChapterRead)?;
    let shown = query::pairs(&String::from_utf8_lossy(&body))
        .into_iter()
        .filter(|(key, _)| key == "until")
        .filter_map(|(_, value)| date_of(&value))
        .min();
    let (user, visibility) = (visit.access.user_id(), visit.access.visibility());
    state
        .db
        .run(move |connection| unlist(connection, user, visibility, serie_id).map_err(ApiError::from))
        .await?;
    show(&state, &visit, shown.map_or(Span::Last, Span::BackTo)).await
}

/// `POST /web/history/clear`: as `DELETE api/me/history`, then the page again.
pub async fn clear(State(state): State<AppState>, visit: Visit) -> Result<Response, WebError> {
    require_reads(&visit.access)?;
    visit.access.require(Permission::WriteChapterRead)?;
    let user = visit.access.user_id();
    state
        .db
        .run(move |connection| unlist_all(connection, user).map_err(ApiError::from))
        .await?;
    show(&state, &visit, Span::Last).await
}
