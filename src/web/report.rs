//! Reporting an issue with a chapter from its menu on the serie page, as the client's popup: the problems the server
//! offers are loaded into the menu, and the one picked is reported. The rule is the client's (`Action::ReportIssue`);
//! the report itself is the API's ([`report_on_chapter`]).

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use manax_library::ErrorCode;
use manax_library::dto::action::Action;
use manax_library::dto::issue::{IssueChapterReportedCreateDto, IssueReportedTypeDto};

use super::WebError;
use super::lang::Lang;
use super::visit::{Visit, part};
use crate::routes::issues::{chapter_problems, report_on_chapter};
use crate::state::AppState;

#[derive(Template)]
#[template(path = "report.html")]
struct ReportPart {
    lang: Lang,
    chapter: i64,
    step: Step,
}

enum Step {
    /// The problems to pick one from.
    Pick(Vec<IssueReportedTypeDto>),
    Reported,
    /// The user reported this problem on this chapter before.
    Already,
}

/// `GET /web/chapters/{id}/report`: the problems to pick from.
pub async fn pick(State(state): State<AppState>, visit: Visit, Path(id): Path<i64>) -> Result<Response, WebError> {
    visit.user.caller.allow_action(&state.features, Action::ReportIssue)?;
    let problems = state.db.run(chapter_problems).await?;
    Ok(part(&ReportPart {
        lang: visit.lang,
        chapter: id,
        step: Step::Pick(problems),
    }))
}

/// `POST /web/chapters/{id}/report/{problem}`: 404 for a chapter hidden from the user or a problem that does not exist.
pub async fn send(
    State(state): State<AppState>,
    visit: Visit,
    Path((chapter_id, problem_id)): Path<(i64, i64)>,
) -> Result<Response, WebError> {
    let caller = &visit.user.caller;
    caller.allow_action(&state.features, Action::ReportIssue)?;
    let wanted = IssueChapterReportedCreateDto { chapter_id, problem_id };
    let step = match report_on_chapter(&state, caller, wanted).await {
        Ok(_) => Step::Reported,
        // Told in the menu, not with the page of a refusal.
        Err(error) if error.status == StatusCode::CONFLICT && error.code == ErrorCode::IssueAlreadyExists => {
            Step::Already
        }
        Err(error) => return Err(error.into()),
    };
    Ok(part(&ReportPart {
        lang: visit.lang,
        chapter: chapter_id,
        step,
    }))
}
