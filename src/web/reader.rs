//! The chapter reader of the web UI: the reader page, the pages and the layout it loads, the progress it reports,
//! and the marks of the serie page (read, unread, read up to here). How a chapter is laid out is the library's
//! (`reading`), as in the client: the script is told, it decides nothing. Reading rules are the API's: the pages come from
//! `serve_page` under the `PagesPermit`, a report and a mark go through the functions of `routes/reads.rs`, and a
//! chapter the caller may not see is 404.

use askama::Template;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ReadCreateDto, start_page};
use manax_library::reading::{ReadingMode, spreads};
use serde::Serialize;

use super::lang::Lang;
use super::request::Ctx;
use super::series::{ChaptersPart, chapter_list};
use super::session::WebUser;
use super::{WebError, Who, html, part};
use crate::error::{ApiError, ApiResult};
use crate::query;
use crate::rate_limit::PagesPermit;
use crate::routes::chapters::{serve_page, sizes_of};
use crate::routes::reads::{forget, record, record_before, unsigned};
use crate::schema::{chapters, reads, series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

#[derive(Template)]
#[template(path = "reader.html")]
struct Reader {
    lang: Lang,
    id: i64,
    serie_id: i64,
    /// None for a user who may read chapters but not series.
    serie_title: Option<String>,
    number: i64,
    title: Option<String>,
    pages: i64,
    /// The page to open on, from 0.
    start: u32,
    /// Whether the user's progress is recorded: they may write reads.
    report: bool,
    previous: Option<i64>,
    next: Option<i64>,
}

/// `GET /web/chapters/{id}`: the reader. 404 for a chapter that does not exist or that the caller may not see.
pub async fn reader(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let lang = ctx.lang;
    let who = Who::of(&user, &state);
    let access = user.access(&state);
    access.require(Permission::ReadChapters)?;
    let page = state
        .db
        .run(move |connection| -> ApiResult<Reader> {
            let (serie_id, serie_title, number, title, pages): (i64, String, i64, Option<String>, i64) =
                chapters::table
                    .inner_join(series::table)
                    .filter(chapters::id.eq(id))
                    .filter(chapters::serie_id.eq_any(visible_serie_ids(access.visibility())))
                    .select((
                        chapters::serie_id,
                        series::title,
                        chapters::number,
                        chapters::title,
                        chapters::number_of_pages,
                    ))
                    .first(connection)
                    .optional()?
                    .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))?;
            // Where the user stopped, unless the chapter is finished: then it is read again from its start.
            let start = if access.holds(Permission::ReadChapterRead) {
                let read: Option<i64> = reads::table
                    .find((id, access.user_id()))
                    .select(reads::page)
                    .first(connection)
                    .optional()?;
                start_page(read.map(unsigned), unsigned(pages))
            } else {
                0
            };
            let previous = chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::number.lt(number))
                .order(chapters::number.desc())
                .select(chapters::id)
                .first(connection)
                .optional()?;
            let next = chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::number.gt(number))
                .order(chapters::number.asc())
                .select(chapters::id)
                .first(connection)
                .optional()?;
            Ok(Reader {
                lang,
                id,
                serie_id,
                serie_title: access.holds(Permission::ReadSeries).then_some(serie_title),
                number,
                title,
                pages,
                start,
                report: access.holds(Permission::WriteChapterRead),
                previous,
                next,
            })
        })
        .await?;
    let chapter = format!("{} {}", lang.t("Chapter"), page.number);
    let heading = match &page.serie_title {
        Some(serie) => format!("{serie} · {chapter}"),
        None => chapter,
    };
    Ok(html(&ctx, Some(&who), &heading, &page))
}

/// How the script lays a chapter out.
#[derive(Serialize)]
struct PageLayout {
    /// The size of every page, as the API's `page-sizes`.
    sizes: Vec<PageSizeDto>,
    /// The mode auto stands for, by its name in the script.
    auto: &'static str,
    /// The pages shown together in the double page modes.
    spreads: Vec<Vec<usize>>,
}

impl PageLayout {
    fn of(sizes: Vec<PageSizeDto>) -> Self {
        Self {
            auto: script_mode(ReadingMode::Auto.resolve(&sizes)),
            spreads: spreads(&sizes, false).into_iter().map(Iterator::collect).collect(),
            sizes,
        }
    }
}

/// A reading mode as the script names it; the nearest one for those it does not have.
fn script_mode(mode: ReadingMode) -> &'static str {
    match mode {
        ReadingMode::PagedLeftToRight | ReadingMode::PagedVertical => "ltr",
        ReadingMode::PagedRightToLeft => "rtl",
        ReadingMode::LongStrip | ReadingMode::LongStripGaps | ReadingMode::Auto => "strip",
    }
}

/// `GET /web/chapters/{id}/layout`: what the script needs before any page arrives.
pub async fn layout(State(state): State<AppState>, user: WebUser, Path(id): Path<i64>) -> Result<Response, ApiError> {
    user.caller.allow(&state.features, Permission::ReadChapters)?;
    Ok(Json(PageLayout::of(sizes_of(&state, &user.caller, id).await?)).into_response())
}

/// `GET /web/chapters/{id}/pages/{number}`: the API's page, with the cookie. A 429 keeps its `Retry-After`, which the
/// reader waits for.
pub async fn page(
    _: PagesPermit,
    State(state): State<AppState>,
    user: WebUser,
    Path((id, number)): Path<(i64, usize)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    user.caller.allow(&state.features, Permission::ReadChapters)?;
    let mut response = serve_page(&state, &user.caller, id, number, headers).await?;
    // A page is for this user only; the browser asks again, and gets a 304 while its copy is current.
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    Ok(response)
}

/// The most a report may carry: a page, then the seconds read.
const MAX_REPORT: usize = 256;

/// `POST /web/chapters/{id}/progress`: the page reached and the seconds read since the last report, as
/// `POST api/me/reads` takes them. A form, so that `sendBeacon` can send it as the page closes.
pub async fn progress(
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
    body: Bytes,
) -> Result<StatusCode, WebError> {
    user.caller.require(Permission::WriteChapterRead)?;
    if body.len() > MAX_REPORT {
        return Err(WebError(StatusCode::BAD_REQUEST));
    }
    let text = std::str::from_utf8(&body).map_err(|_| WebError(StatusCode::BAD_REQUEST))?;
    let (mut page, mut seconds) = (None, 0);
    for (key, value) in query::pairs(text) {
        match key.as_str() {
            "page" => page = value.parse::<u32>().ok(),
            "seconds" => seconds = value.parse::<u32>().map_err(|_| WebError(StatusCode::BAD_REQUEST))?,
            _ => {}
        }
    }
    let page = page.ok_or(WebError(StatusCode::BAD_REQUEST))?;
    let create = ReadCreateDto {
        chapter_id: id,
        page,
        date: None,
        seconds,
        mark: false,
    };
    record(&state, user.caller.visibility, user.caller.user_id(), create).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What a mark does to the chapters of a serie.
#[derive(Clone, Copy)]
pub enum Mark {
    Read,
    Unread,
    Before,
}

/// `POST /web/chapters/{id}/mark-…`: marks, then answers the chapter list of the serie, which the page swaps in place;
/// nothing (204) to a user who may not read chapters.
async fn mark(ctx: Ctx, state: AppState, user: WebUser, id: i64, how: Mark) -> Result<Response, WebError> {
    let access = user.access(&state);
    access.require(Permission::WriteChapterRead)?;
    let (visibility, user_id) = (access.visibility(), access.user_id());
    match how {
        Mark::Read => {
            // Past the last page is the last page: the chapter is finished. Marked, not read: no history.
            let create = ReadCreateDto {
                chapter_id: id,
                page: u32::MAX,
                date: None,
                seconds: 0,
                mark: true,
            };
            record(&state, visibility, user_id, create).await?;
        }
        Mark::Unread => forget(&state, visibility, user_id, id).await?,
        Mark::Before => record_before(&state, visibility, user_id, id).await?,
    }
    // A chapter that is not read is a chapter that may be gone: its serie is looked up as the API looks it up.
    let lang = ctx.lang;
    let list = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let serie_id = chapter_serie(connection, visibility, id)?;
            Ok(chapter_list(connection, &access, lang, serie_id)?)
        })
        .await?;
    Ok(match list {
        Some(list) => part(&ChaptersPart { lang, list }),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

fn chapter_serie(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> ApiResult<i64> {
    chapters::table
        .find(id)
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .select(chapters::serie_id)
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
}

pub async fn mark_read(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    mark(ctx, state, user, id, Mark::Read).await
}

pub async fn mark_unread(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    mark(ctx, state, user, id, Mark::Unread).await
}

pub async fn mark_before(
    ctx: Ctx,
    State(state): State<AppState>,
    user: WebUser,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    mark(ctx, state, user, id, Mark::Before).await
}
