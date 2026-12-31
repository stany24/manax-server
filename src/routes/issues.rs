//! Issues: the problems the server found by itself (`AutomaticIssues`
//! feature) and those users reported (`ReportedIssues`), on chapters and on series. Issues on content hidden from the
//! caller are neither listed, reported nor closed. Types of reported problems are seeded ([db.rs](../db.rs)).

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::{
    IssueChapterAutomaticDto, IssueChapterReportedCreateDto, IssueChapterReportedDto, IssueReportedTypeDto,
    IssueSerieAutomaticDto, IssueSerieAutomaticType, IssueSerieReportedCreateDto, IssueSerieReportedDto,
};
use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::db::Connection;
use crate::error::{ApiError, ApiResult};
use crate::hub::{Audience, Rated};
use crate::issues::missing_chapters;
use crate::schema::{
    automatic_chapter_issues, automatic_serie_issues, chapters, reported_chapter_issue_types, reported_chapter_issues,
    reported_serie_issue_types, reported_serie_issues,
};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

/// Id, date, reporter, chapter or serie and type of a report.
type Report = (i64, DateTime<Utc>, Option<i64>, i64, i64);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/issues/chapters/automatic", get(automatic_chapters))
        .route("/api/issues/series/automatic", get(automatic_series))
        .route(
            "/api/issues/chapters/reported",
            get(reported_chapters).post(report_chapter),
        )
        .route("/api/issues/series/reported", get(reported_series).post(report_serie))
        .route("/api/issues/chapters/reported/types", get(chapter_types))
        .route("/api/issues/series/reported/types", get(serie_types))
        .route(
            "/api/issues/chapters/reported/{id}",
            axum::routing::delete(close_chapter),
        )
        .route("/api/issues/series/reported/{id}", axum::routing::delete(close_serie))
}

/// The chapters of the series the caller may see.
fn visible_chapter_ids(
    visibility: Visibility,
) -> chapters::BoxedQuery<'static, diesel::sqlite::Sqlite, diesel::sql_types::BigInt> {
    chapters::table
        .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
        .select(chapters::id)
        .into_boxed()
}

/// `allow` lets either kind of issue through, so the handlers here also require the one they serve.
fn read_access(caller: &Caller, state: &AppState, feature: FeatureType) -> ApiResult<()> {
    caller.allow(&state.features, Permission::ReadAllIssues)?;
    state.features.require(feature)
}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/automatic",
    operation_id = "issues_automatic_chapters",
    tag = "issues",
    description = "The problems the server found in the chapters the caller may see, by chapter.",
    responses((status = 200, body = Vec<IssueChapterAutomaticDto>)),
    security(("bearer" = [])),
)]
async fn automatic_chapters(
    State(state): State<AppState>,
    caller: Caller,
) -> ApiResult<Json<Vec<IssueChapterAutomaticDto>>> {
    read_access(&caller, &state, FeatureType::AutomaticIssues)?;
    let visibility = caller.visibility;
    let rows: Vec<(DateTime<Utc>, i64, i32)> = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(automatic_chapter_issues::table
                .filter(automatic_chapter_issues::chapter_id.eq_any(visible_chapter_ids(visibility)))
                .order((automatic_chapter_issues::chapter_id, automatic_chapter_issues::problem))
                .select((
                    automatic_chapter_issues::created_at,
                    automatic_chapter_issues::chapter_id,
                    automatic_chapter_issues::problem,
                ))
                .load(connection)?)
        })
        .await?;
    // A problem this version does not know cannot be shown.
    let issues = rows
        .into_iter()
        .filter_map(|(created_at, chapter_id, problem)| {
            Some(IssueChapterAutomaticDto {
                created_at,
                chapter_id,
                problem: problem.try_into().ok()?,
            })
        })
        .collect();
    Ok(Json(issues))
}

#[utoipa::path(
    get,
    path = "/api/issues/series/automatic",
    operation_id = "issues_automatic_series",
    tag = "issues",
    description = "The problems the server found in the series the caller may see, by serie. A missing chapter comes with the ranges of the numbers missing.",
    responses((status = 200, body = Vec<IssueSerieAutomaticDto>)),
    security(("bearer" = [])),
)]
async fn automatic_series(
    State(state): State<AppState>,
    caller: Caller,
) -> ApiResult<Json<Vec<IssueSerieAutomaticDto>>> {
    read_access(&caller, &state, FeatureType::AutomaticIssues)?;
    let visibility = caller.visibility;
    type Rows = Vec<(DateTime<Utc>, i64, i32)>;
    let (rows, mut numbers): (Rows, HashMap<i64, Vec<i64>>) = state
        .db
        .run(move |connection| -> ApiResult<_> {
            let rows = automatic_serie_issues::table
                .filter(automatic_serie_issues::serie_id.eq_any(visible_serie_ids(visibility)))
                .order((automatic_serie_issues::serie_id, automatic_serie_issues::problem))
                .select((
                    automatic_serie_issues::created_at,
                    automatic_serie_issues::serie_id,
                    automatic_serie_issues::problem,
                ))
                .load(connection)?;
            let incomplete = automatic_serie_issues::table
                .filter(automatic_serie_issues::problem.eq(IssueSerieAutomaticType::MissingChapter as i32))
                .filter(automatic_serie_issues::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(automatic_serie_issues::serie_id);
            let held: Vec<(i64, i64)> = chapters::table
                .filter(chapters::serie_id.eq_any(incomplete))
                .select((chapters::serie_id, chapters::number))
                .load(connection)?;
            let mut numbers: HashMap<i64, Vec<i64>> = HashMap::new();
            for (serie_id, number) in held {
                numbers.entry(serie_id).or_default().push(number);
            }
            Ok((rows, numbers))
        })
        .await?;
    let issues = rows
        .into_iter()
        .filter_map(|(created_at, serie_id, problem)| {
            let problem = problem.try_into().ok()?;
            let missing_chapters = match problem {
                IssueSerieAutomaticType::MissingChapter => {
                    missing_chapters(numbers.remove(&serie_id).unwrap_or_default())
                }
                _ => Vec::new(),
            };
            Some(IssueSerieAutomaticDto {
                created_at,
                serie_id,
                problem,
                missing_chapters,
            })
        })
        .collect();
    Ok(Json(issues))
}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/reported",
    operation_id = "issues_reported_chapters",
    tag = "issues",
    description = "The problems users reported on the chapters the caller may see, oldest first.",
    responses((status = 200, body = Vec<IssueChapterReportedDto>)),
    security(("bearer" = [])),
)]
async fn reported_chapters(
    State(state): State<AppState>,
    caller: Caller,
) -> ApiResult<Json<Vec<IssueChapterReportedDto>>> {
    read_access(&caller, &state, FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    let rows: Vec<Report> = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(reported_chapter_issues::table
                .filter(reported_chapter_issues::chapter_id.eq_any(visible_chapter_ids(visibility)))
                .order(reported_chapter_issues::id)
                .select((
                    reported_chapter_issues::id,
                    reported_chapter_issues::created_at,
                    reported_chapter_issues::user_id,
                    reported_chapter_issues::chapter_id,
                    reported_chapter_issues::problem_id,
                ))
                .load(connection)?)
        })
        .await?;
    let issues = rows
        .into_iter()
        .map(
            |(id, created_at, user_id, chapter_id, problem_id)| IssueChapterReportedDto {
                id,
                created_at,
                user_id,
                chapter_id,
                problem_id,
            },
        )
        .collect();
    Ok(Json(issues))
}

#[utoipa::path(
    get,
    path = "/api/issues/series/reported",
    operation_id = "issues_reported_series",
    tag = "issues",
    description = "The problems users reported on the series the caller may see, oldest first.",
    responses((status = 200, body = Vec<IssueSerieReportedDto>)),
    security(("bearer" = [])),
)]
async fn reported_series(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<IssueSerieReportedDto>>> {
    read_access(&caller, &state, FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    let rows: Vec<Report> = state
        .db
        .run(move |connection| -> ApiResult<_> {
            Ok(reported_serie_issues::table
                .filter(reported_serie_issues::serie_id.eq_any(visible_serie_ids(visibility)))
                .order(reported_serie_issues::id)
                .select((
                    reported_serie_issues::id,
                    reported_serie_issues::created_at,
                    reported_serie_issues::user_id,
                    reported_serie_issues::serie_id,
                    reported_serie_issues::problem_id,
                ))
                .load(connection)?)
        })
        .await?;
    let issues = rows
        .into_iter()
        .map(
            |(id, created_at, user_id, serie_id, problem_id)| IssueSerieReportedDto {
                id,
                created_at,
                user_id,
                serie_id,
                problem_id,
            },
        )
        .collect();
    Ok(Json(issues))
}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/reported/types",
    operation_id = "issues_chapter_types",
    tag = "issues",
    description = "The problems a user may report on a chapter.",
    responses((status = 200, body = Vec<IssueReportedTypeDto>)),
    security(("bearer" = [])),
)]
async fn chapter_types(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<IssueReportedTypeDto>>> {
    read_access(&caller, &state, FeatureType::ReportedIssues)?;
    Ok(Json(state.db.run(chapter_problems).await?))
}

/// The problems a user may report on a chapter, for the API and the web UI alike.
pub(crate) fn chapter_problems(connection: &mut Connection) -> ApiResult<Vec<IssueReportedTypeDto>> {
    let rows: Vec<(i64, String)> = reported_chapter_issue_types::table
        .order(reported_chapter_issue_types::id)
        .select((reported_chapter_issue_types::id, reported_chapter_issue_types::name))
        .load(connection)?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| IssueReportedTypeDto { id, name })
        .collect())
}

#[utoipa::path(
    get,
    path = "/api/issues/series/reported/types",
    operation_id = "issues_serie_types",
    tag = "issues",
    description = "The problems a user may report on a serie.",
    responses((status = 200, body = Vec<IssueReportedTypeDto>)),
    security(("bearer" = [])),
)]
async fn serie_types(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<IssueReportedTypeDto>>> {
    read_access(&caller, &state, FeatureType::ReportedIssues)?;
    let rows: Vec<(i64, String)> = state
        .db
        .run(|connection| -> ApiResult<_> {
            Ok(reported_serie_issue_types::table
                .order(reported_serie_issue_types::id)
                .select((reported_serie_issue_types::id, reported_serie_issue_types::name))
                .load(connection)?)
        })
        .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, name)| IssueReportedTypeDto { id, name })
            .collect(),
    ))
}

/// Returns the id of the report. 404 for a chapter hidden from the caller or a type that does not exist, 409 when the
/// caller reported this problem on this chapter already.
#[utoipa::path(
    post,
    path = "/api/issues/chapters/reported",
    operation_id = "issues_report_chapter",
    tag = "issues",
    description = "Returns the id of the report. 404 for a chapter hidden from the caller or a type that does not exist, 409 when the caller reported this problem on this chapter already.",
    request_body = IssueChapterReportedCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn report_chapter(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<IssueChapterReportedCreateDto>,
) -> ApiResult<impl IntoResponse> {
    let id = report_on_chapter(&state, &caller, wanted).await?;
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, "/api/issues/chapters/reported")],
        Json(id),
    ))
}

/// Stores the report of a chapter and tells who reads the issues, for the API and the web UI alike. Returns its id. 403
/// without `WriteIssues`, 404 for a chapter hidden from the caller or a type that does not exist, 409 when the caller
/// reported this problem on this chapter already.
pub(crate) async fn report_on_chapter(
    state: &AppState,
    caller: &Caller,
    wanted: IssueChapterReportedCreateDto,
) -> ApiResult<i64> {
    // Not `Action::ReportIssue`, the client's rule: it also needs `ReadAllIssues`, to list the problem types.
    caller.allow(&state.features, Permission::WriteIssues)?;
    state.features.require(FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    let reporter = caller.log_name();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<IssueChapterReportedDto> {
                    let found = diesel::select(diesel::dsl::exists(
                        chapters::table
                            .filter(chapters::id.eq(wanted.chapter_id))
                            .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility))),
                    ))
                    .get_result::<bool>(connection)?;
                    if !found {
                        return Err(ApiError::not_found(ErrorCode::ChapterDoesNotExist));
                    }
                    let typed = diesel::select(diesel::dsl::exists(
                        reported_chapter_issue_types::table.find(wanted.problem_id),
                    ))
                    .get_result::<bool>(connection)?;
                    if !typed {
                        return Err(ApiError::not_found(ErrorCode::IssueDoesNotExist));
                    }
                    let created_at = Utc::now();
                    let id = diesel::insert_into(reported_chapter_issues::table)
                        .values((
                            reported_chapter_issues::created_at.eq(created_at),
                            reported_chapter_issues::user_id.eq(user_id),
                            reported_chapter_issues::chapter_id.eq(wanted.chapter_id),
                            reported_chapter_issues::problem_id.eq(wanted.problem_id),
                        ))
                        .returning(reported_chapter_issues::id)
                        .get_result::<i64>(connection)
                        .map_err(ApiError::taken(ErrorCode::IssueAlreadyExists))?;
                    Ok(IssueChapterReportedDto {
                        id,
                        created_at,
                        user_id: Some(user_id),
                        chapter_id: wanted.chapter_id,
                        problem_id: wanted.problem_id,
                    })
                })
            },
            async move |state, issue| {
                let id = issue.id;
                tracing::info!(
                    "{} reported problem {} on chapter {} (issue {id})",
                    reporter,
                    issue.problem_id,
                    issue.chapter_id
                );
                state.hub.notify(
                    Audience::Rated {
                        permission: Permission::ReadAllIssues,
                        content: Rated::Chapter(issue.chapter_id),
                        hidden: None,
                    },
                    Notification::ReportedChapterIssueCreated(issue),
                );
                id
            },
        )
        .await
}

/// Returns the id of the report. 404 for a serie hidden from the caller or a type that does not exist, 409 when the
/// caller reported this problem on this serie already.
#[utoipa::path(
    post,
    path = "/api/issues/series/reported",
    operation_id = "issues_report_serie",
    tag = "issues",
    description = "Returns the id of the report. 404 for a serie hidden from the caller or a type that does not exist, 409 when the caller reported this problem on this serie already.",
    request_body = IssueSerieReportedCreateDto,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn report_serie(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<IssueSerieReportedCreateDto>,
) -> ApiResult<impl IntoResponse> {
    // Not `Action::ReportIssue`, the client's rule: it also needs `ReadAllIssues`, to list the problem types.
    caller.allow(&state.features, Permission::WriteIssues)?;
    state.features.require(FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    let user_id = caller.user_id();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<IssueSerieReportedDto> {
                    let found = diesel::select(diesel::dsl::exists(
                        crate::visibility::visible_series(visibility)
                            .filter(crate::schema::series::id.eq(wanted.serie_id)),
                    ))
                    .get_result::<bool>(connection)?;
                    if !found {
                        return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                    }
                    let typed = diesel::select(diesel::dsl::exists(
                        reported_serie_issue_types::table.find(wanted.problem_id),
                    ))
                    .get_result::<bool>(connection)?;
                    if !typed {
                        return Err(ApiError::not_found(ErrorCode::IssueDoesNotExist));
                    }
                    let created_at = Utc::now();
                    let id = diesel::insert_into(reported_serie_issues::table)
                        .values((
                            reported_serie_issues::created_at.eq(created_at),
                            reported_serie_issues::user_id.eq(user_id),
                            reported_serie_issues::serie_id.eq(wanted.serie_id),
                            reported_serie_issues::problem_id.eq(wanted.problem_id),
                        ))
                        .returning(reported_serie_issues::id)
                        .get_result::<i64>(connection)
                        .map_err(ApiError::taken(ErrorCode::IssueAlreadyExists))?;
                    Ok(IssueSerieReportedDto {
                        id,
                        created_at,
                        user_id: Some(user_id),
                        serie_id: wanted.serie_id,
                        problem_id: wanted.problem_id,
                    })
                })
            },
            async move |state, issue| {
                let id = issue.id;
                tracing::info!(
                    "{} reported problem {} on serie {} (issue {id})",
                    caller.log_name(),
                    issue.problem_id,
                    issue.serie_id
                );
                state.hub.notify(
                    Audience::Rated {
                        permission: Permission::ReadAllIssues,
                        content: Rated::Serie(issue.serie_id),
                        hidden: None,
                    },
                    Notification::ReportedSerieIssueCreated(issue),
                );
                (
                    StatusCode::CREATED,
                    [(header::LOCATION, "/api/issues/series/reported".to_owned())],
                    Json(id),
                )
            },
        )
        .await
}

/// 404 for a report on a chapter hidden from the caller.
#[utoipa::path(
    delete,
    path = "/api/issues/chapters/reported/{id}",
    operation_id = "issues_close_chapter",
    tag = "issues",
    description = "404 for a report on a chapter hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn close_chapter(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::DeleteIssues)?;
    state.features.require(FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| -> ApiResult<()> {
                let deleted = diesel::delete(
                    reported_chapter_issues::table
                        .find(id)
                        .filter(reported_chapter_issues::chapter_id.eq_any(visible_chapter_ids(visibility))),
                )
                .execute(connection)?;
                if deleted == 0 {
                    return Err(ApiError::not_found(ErrorCode::IssueDoesNotExist));
                }
                Ok(())
            },
            async move |state, ()| {
                tracing::info!("{} closed the reported issue {id} of a chapter", caller.log_name());
                state.hub.notify(
                    Audience::Permission(Permission::ReadAllIssues),
                    Notification::ReportedChapterIssueDeleted(id),
                );
                StatusCode::NO_CONTENT
            },
        )
        .await
}

/// 404 for a report on a serie hidden from the caller.
#[utoipa::path(
    delete,
    path = "/api/issues/series/reported/{id}",
    operation_id = "issues_close_serie",
    tag = "issues",
    description = "404 for a report on a serie hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn close_serie(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::DeleteIssues)?;
    state.features.require(FeatureType::ReportedIssues)?;
    let visibility = caller.visibility;
    state
        .change(
            move |connection| -> ApiResult<()> {
                let deleted = diesel::delete(
                    reported_serie_issues::table
                        .find(id)
                        .filter(reported_serie_issues::serie_id.eq_any(visible_serie_ids(visibility))),
                )
                .execute(connection)?;
                if deleted == 0 {
                    return Err(ApiError::not_found(ErrorCode::IssueDoesNotExist));
                }
                Ok(())
            },
            async move |state, ()| {
                tracing::info!("{} closed the reported issue {id} of a serie", caller.log_name());
                state.hub.notify(
                    Audience::Permission(Permission::ReadAllIssues),
                    Notification::ReportedSerieIssueDeleted(id),
                );
                StatusCode::NO_CONTENT
            },
        )
        .await
}
