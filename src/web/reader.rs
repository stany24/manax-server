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
use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::ReadCreateDto;
use manax_library::reading::{ReadingMode, spreads};
use serde::Serialize;

use super::access::OpenChapter;
use super::lang::Lang;
use super::request::Ctx;
use super::series::{ChapterList, ChaptersPart};
use super::session::WebUser;
use super::{WebError, Who, html, part};
use crate::error::ApiError;
use crate::query;
use crate::rate_limit::PagesPermit;
use crate::routes::chapters::{serve_page, sizes_of};
use crate::routes::reads::{forget, record, record_before};
use crate::state::AppState;

#[derive(Template)]
#[template(path = "reader.html")]
struct Reader {
    lang: Lang,
    chapter: OpenChapter,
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
    let chapter = state
        .db
        .run(move |connection| access.chapter(connection, id).map_err(ApiError::from))
        .await?
        .ok_or(WebError(StatusCode::NOT_FOUND))?;
    let place = format!("{} {}", lang.t("Chapter"), chapter.number);
    let heading = match &chapter.serie_title {
        Some(serie) => format!("{serie} · {place}"),
        None => place,
    };
    Ok(html(&ctx, Some(&who), &heading, &Reader { lang, chapter }))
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
    if !access.holds(Permission::ReadChapters) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    // Forgetting the read of a chapter that is not there is no error: its serie tells.
    let list = state
        .db
        .run(move |connection| access.chapters_beside(connection, id).map_err(ApiError::from))
        .await?
        .ok_or(WebError(StatusCode::NOT_FOUND))?;
    let lang = ctx.lang;
    Ok(part(&ChaptersPart {
        lang,
        list: ChapterList::of(list, lang),
    }))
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
