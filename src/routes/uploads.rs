//! Chapters, posters and banners sent as `multipart/form-data` with the content as `file`. Clients convert to the formats and widths of the settings: what does not match is refused
//! ([`crate::images`]). Chapters are stored before the answer ([`crate::serie::content`]).

use axum::extract::multipart::MultipartRejection;
use axum::extract::multipart::{Multipart, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use axum::{Router, body::Bytes};
use chrono::{DateTime, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::chapter::{NewChapterDto, NewSpecialChapterDto};
use manax_library::dto::date;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::setting::ImageFormat;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::caller::Caller;
use crate::data_folder::{self, DataFile};
use crate::error::{ApiError, ApiResult};
use crate::hub::Audience;
use crate::images;
use crate::logging::sanitize;
use crate::schema::{chapters, persons, series};
use crate::serie::content::{self, Image};
use crate::state::AppState;
use crate::storage::serie_files;
use crate::visibility::{visible_serie_ids, visible_series};

/// What an image's request may hold over the image itself. Past it, 413 rather than the image's own error.
const FORM_MARGIN_BYTES: usize = 10 * 1024 * 1024;

/// The form of a chapter upload, of at most the size of the owner's limits.
struct ChapterForm(Multipart);

impl FromRequest<AppState> for ChapterForm {
    type Rejection = MultipartRejection;

    async fn from_request(mut request: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let megabytes = state.limits.current().max_chapter_upload_mb;
        DefaultBodyLimit::max(megabytes as usize * 1024 * 1024).apply(&mut request);
        Multipart::from_request(request, state).await.map(Self)
    }
}

/// The form of a poster or banner upload, with the largest image the owner's limits take.
struct ImageForm {
    form: Multipart,
    max_bytes: usize,
}

impl FromRequest<AppState> for ImageForm {
    type Rejection = MultipartRejection;

    async fn from_request(mut request: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let max_bytes = state.limits.current().max_image_upload_mb as usize * 1024 * 1024;
        DefaultBodyLimit::max(max_bytes + FORM_MARGIN_BYTES).apply(&mut request);
        let form = Multipart::from_request(request, state).await?;
        Ok(Self { form, max_bytes })
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/series/{id}/poster", put(set_poster))
        .route("/api/series/{id}/banner", put(set_banner))
        .route("/api/persons/{id}/poster", put(set_person_poster))
        .route("/api/chapters", post(upload_chapter))
        .route("/api/chapters/replacements", post(replace_chapter))
        .route("/api/chapters/specials", post(upload_special))
        .route("/api/chapters/specials/{id}/replacement", post(replace_special))
}

struct Upload {
    file_name: String,
    bytes: Bytes,
}

fn unreadable(error: MultipartError) -> ApiError {
    tracing::warn!("Unreadable upload: {}", sanitize(&error.body_text()));
    ApiError::for_status(error.status())
}

/// The form of an archive: its text fields that are not empty, their names in lower case, and the `file`.
async fn read_archive(mut form: Multipart) -> ApiResult<(Vec<(String, String)>, Bytes)> {
    let (mut fields, mut file) = (Vec::new(), None);
    while let Some(field) = form.next_field().await.map_err(unreadable)? {
        let name = field.name().unwrap_or_default().to_ascii_lowercase();
        if name == "file" {
            file = Some(field.bytes().await.map_err(unreadable)?);
            continue;
        }
        let value = field.text().await.map_err(unreadable)?;
        if !value.is_empty() {
            fields.push((name, value));
        }
    }
    Ok((fields, file.ok_or_else(unread)?))
}

fn unread() -> ApiError {
    ApiError::bad_request(ErrorCode::InvalidRequest)
}

fn parse_date(text: &str) -> ApiResult<DateTime<Utc>> {
    date::parse(text).map_err(|_| unread())
}

async fn read_chapter(form: Multipart) -> ApiResult<(NewChapterDto, Bytes)> {
    let (fields, file) = read_archive(form).await?;
    let mut chapter = NewChapterDto::default();
    let (mut serie_id, mut number) = (None, None);
    for (name, value) in fields {
        match name.as_str() {
            "serieid" => serie_id = Some(value.parse().map_err(|_| unread())?),
            "number" => number = Some(value.parse().map_err(|_| unread())?),
            "title" => chapter.title = Some(value),
            "creation" => chapter.creation = Some(parse_date(&value)?),
            "lastmodification" => chapter.last_modification = Some(parse_date(&value)?),
            _ => {}
        }
    }
    chapter.serie_id = serie_id.ok_or_else(unread)?;
    chapter.number = number.ok_or_else(unread)?;
    Ok((chapter, file))
}

async fn read_special(form: Multipart) -> ApiResult<(NewSpecialChapterDto, Bytes)> {
    let (fields, file) = read_archive(form).await?;
    let mut chapter = NewSpecialChapterDto::default();
    let mut serie_id = None;
    for (name, value) in fields {
        match name.as_str() {
            "serieid" => serie_id = Some(value.parse().map_err(|_| unread())?),
            "after" => chapter.after = Some(value.parse().map_err(|_| unread())?),
            "title" => chapter.title = value,
            "creation" => chapter.creation = Some(parse_date(&value)?),
            "lastmodification" => chapter.last_modification = Some(parse_date(&value)?),
            _ => {}
        }
    }
    chapter.serie_id = serie_id.ok_or_else(unread)?;
    Ok((chapter, file))
}

#[utoipa::path(
    post,
    path = "/api/chapters",
    operation_id = "uploads_upload_chapter",
    tag = "uploads",
    description = "A form: the cbz as `file`, `SerieId`, `Number`, and optionally `Title`, `Creation` and `LastModification`. 400 `InvalidChapterData` when its pages do not match the server settings, 409 when the serie has this number.",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 201)),
    security(("bearer" = [])),
)]
async fn upload_chapter(
    State(state): State<AppState>,
    caller: Caller,
    ChapterForm(form): ChapterForm,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    let (chapter, archive) = read_chapter(form).await?;
    let (serie_id, number) = (chapter.serie_id, chapter.number);
    tracing::info!("{} uploading chapter {number} to serie {serie_id}", caller.log_name());
    let visibility = caller.visibility;
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            visible_series(visibility)
                .filter(series::id.eq(serie_id))
                .select(series::id)
                .first::<i64>(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::SerieDoesNotExist))?;
            let taken = chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::number.eq(i64::from(number)))
                .select(chapters::id)
                .first::<i64>(connection)
                .optional()?;
            match taken {
                Some(_) => Err(ApiError::conflict(ErrorCode::ChapterAlreadyExists)),
                None => Ok(()),
            }
        })
        .await?;
    content::add_chapter(&state, caller.user_id(), chapter, archive).await?;
    Ok(StatusCode::CREATED)
}

/// The chapter is the one of the serie with this number.
#[utoipa::path(
    post,
    path = "/api/chapters/replacements",
    operation_id = "uploads_replace_chapter",
    tag = "uploads",
    description = "The chapter is the one of the serie with this number.",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn replace_chapter(
    State(state): State<AppState>,
    caller: Caller,
    ChapterForm(form): ChapterForm,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    let (chapter, archive) = read_chapter(form).await?;
    let (serie_id, number) = (chapter.serie_id, chapter.number);
    tracing::info!("{} replacing chapter {number} of serie {serie_id}", caller.log_name());
    let visibility = caller.visibility;
    let chapter_id = state
        .db
        .run(move |connection| -> ApiResult<i64> {
            chapters::table
                .filter(chapters::serie_id.eq(serie_id))
                .filter(chapters::number.eq(i64::from(number)))
                .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
                .select(chapters::id)
                .first(connection)
                .optional()?
                .ok_or_else(|| ApiError::not_found(ErrorCode::ChapterDoesNotExist))
        })
        .await?;
    content::replace_chapter(&state, chapter_id, chapter, archive).await?;
    Ok(StatusCode::OK)
}

/// Adds a special chapter: a title and a place instead of a number.
#[utoipa::path(
    post,
    path = "/api/chapters/specials",
    operation_id = "uploads_upload_special",
    tag = "uploads",
    description = "A form: the cbz as `file`, `SerieId`, `Title`, and optionally `After`, the number of the chapter it comes after (none before the first one), `Creation` and `LastModification`. It goes after the special chapters already there. 400 `InvalidChapterData` for a blank title or pages that do not match the server settings, 403 `FeatureDisabled` without the `SpecialChapters` feature.",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 201)),
    security(("bearer" = [])),
)]
async fn upload_special(
    State(state): State<AppState>,
    caller: Caller,
    ChapterForm(form): ChapterForm,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    state.features.require(FeatureType::SpecialChapters)?;
    let (chapter, archive) = read_special(form).await?;
    let serie_id = chapter.serie_id;
    tracing::info!("{} uploading a special chapter to serie {serie_id}", caller.log_name());
    let visibility = caller.visibility;
    state
        .db
        .run(move |connection| serie_files::locate(connection, visibility, serie_id))
        .await?;
    content::add_special(&state, caller.user_id(), chapter, archive).await?;
    Ok(StatusCode::CREATED)
}

/// Replaces the file of a special chapter, its title and place kept.
#[utoipa::path(
    post,
    path = "/api/chapters/specials/{id}/replacement",
    operation_id = "uploads_replace_special",
    tag = "uploads",
    description = "The cbz as the `file` of a form. The title and the place are kept. 403 `FeatureDisabled` without the `SpecialChapters` feature.",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn replace_special(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    ChapterForm(form): ChapterForm,
) -> ApiResult<StatusCode> {
    caller.require(Permission::UploadChapter)?;
    state.features.require(FeatureType::SpecialChapters)?;
    let (_, archive) = read_archive(form).await?;
    tracing::info!("{} replacing special chapter {id}", caller.log_name());
    content::replace_special(&state, &caller, id, archive).await?;
    Ok(StatusCode::OK)
}

/// The `file` field of the form, refused with `invalid` when there is none or it is too large.
async fn read_file(ImageForm { mut form, max_bytes }: ImageForm, invalid: ErrorCode) -> ApiResult<Upload> {
    while let Some(field) = form.next_field().await.map_err(unreadable)? {
        if !field.name().is_some_and(|name| name.eq_ignore_ascii_case("file")) {
            continue;
        }
        let file_name = sanitize(field.file_name().unwrap_or_default());
        let bytes = field.bytes().await.map_err(unreadable)?;
        if bytes.len() > max_bytes {
            break;
        }
        return Ok(Upload { file_name, bytes });
    }
    Err(ApiError::bad_request(invalid))
}

/// The image as it was sent, when it has the format and is no wider than the settings ask.
fn check(upload: Upload, format: ImageFormat, max_width: Option<u32>, invalid: ErrorCode) -> ApiResult<Bytes> {
    let Upload { file_name, bytes } = upload;
    match images::check(&bytes, format, max_width) {
        Ok(_) => Ok(bytes),
        Err(error) => {
            tracing::warn!(%error, "the image {} was refused", LogName::file(file_name));
            Err(ApiError::bad_request(invalid))
        }
    }
}

fn invalid(image: Image) -> ErrorCode {
    match image {
        Image::Poster => ErrorCode::InvalidPosterData,
        Image::Banner => ErrorCode::InvalidBannerData,
    }
}

#[utoipa::path(
    put,
    path = "/api/series/{id}/poster",
    operation_id = "uploads_set_poster",
    tag = "uploads",
    description = "The `file` of a form, in the format and width of the server settings. 201 for the first, 200 for one replaced; 412 for the latter with `If-None-Match: *`.",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200), (status = 201)),
    security(("bearer" = [])),
)]
async fn set_poster(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
    form: ImageForm,
) -> ApiResult<Response> {
    set_serie_image(state, caller, id, headers, form, Image::Poster).await
}

#[utoipa::path(
    put,
    path = "/api/series/{id}/banner",
    operation_id = "uploads_set_banner",
    tag = "uploads",
    description = "The `file` of a form, in the format and width of the server settings. 201 for the first, 200 for one replaced; 412 for the latter with `If-None-Match: *`.",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200), (status = 201)),
    security(("bearer" = [])),
)]
async fn set_banner(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
    form: ImageForm,
) -> ApiResult<Response> {
    set_serie_image(state, caller, id, headers, form, Image::Banner).await
}

/// 201 when the serie had none, 200 when replaced. 503 while its folder is in use.
async fn set_serie_image(
    state: AppState,
    caller: Caller,
    id: i64,
    headers: HeaderMap,
    form: ImageForm,
    image: Image,
) -> ApiResult<Response> {
    caller.require(Permission::UploadChapter)?;
    if let Image::Banner = image {
        state.features.require(FeatureType::Banners)?;
    }
    let upload = read_file(form, invalid(image)).await?;
    let only_when_absent = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes().trim_ascii() == b"*");
    let visibility = caller.visibility;
    // Checked before the folder is held, then again once it is.
    let serie = state
        .db
        .run(move |connection| serie_files::locate(connection, visibility, id))
        .await?;
    image.check_absent(&serie, only_when_absent)?;
    let settings = state.settings.current();
    let (format, max_width) = match image {
        Image::Poster => (settings.poster_format, Some(settings.max_poster_width)),
        Image::Banner => (settings.banner_format, Some(settings.max_banner_width)),
    };
    let checked = check(upload, format, max_width, invalid(image))?;
    let created = content::set_image(&state, &caller, id, image, checked, only_when_absent).await?;
    Ok(if created {
        let location = format!("/api/series/{id}/{}", image.name());
        (StatusCode::CREATED, [(header::LOCATION, location)]).into_response()
    } else {
        StatusCode::OK.into_response()
    })
}

async fn find_person(state: &AppState, id: i64) -> ApiResult<()> {
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            persons::table
                .find(id)
                .select(persons::id)
                .first::<i64>(connection)
                .optional()?
                .map(drop)
                .ok_or_else(|| ApiError::not_found(ErrorCode::PersonDoesNotExist))
        })
        .await
}

#[utoipa::path(
    put,
    path = "/api/persons/{id}/poster",
    operation_id = "uploads_set_person_poster",
    tag = "uploads",
    description = "The `file` of a form, in the poster format and width of the server settings; it replaces the poster there.",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn set_person_poster(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    form: ImageForm,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WritePersons)?;
    let upload = read_file(form, ErrorCode::InvalidPersonPosterData).await?;
    find_person(&state, id).await?;
    let settings = state.settings.current();
    let checked = check(
        upload,
        settings.poster_format,
        Some(settings.max_poster_width),
        ErrorCode::InvalidPersonPosterData,
    )?;

    let work = state.clone();
    state
        .to_the_end(async move {
            let state = work;
            let file = DataFile::PersonPoster(id);
            let open = data_folder::open(&state, file).await?;
            // Deleted meanwhile: its poster would be left behind.
            find_person(&state, id).await?;
            tokio::task::spawn_blocking(move || open.write(&checked).map_err(|error| data_folder::failed(file, error)))
                .await??;
            tracing::info!("{} set the poster of person {id}", caller.log_name());
            state.hub.notify(
                Audience::Permission(Permission::ReadPersons),
                Notification::PersonPosterUpdated(id),
            );
            Ok(StatusCode::OK)
        })
        .await
}
