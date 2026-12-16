use axum::body::Body;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use axum::http::header;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::setting::SettingsDataDto;
use manax_server::db::DbError;
use manax_server::images;
use manax_server::schema::{save_points, series};
use std::path::Path;
use std::time::Duration;

use crate::common::{Answer, PASSWORD, Server};

/// A real image, red, in the given format.
pub(crate) fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    let red = image::Rgb([200, 30, 30]);
    let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(width, height, red));
    let format = match format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Webp => image::ImageFormat::WebP,
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

/// A `PUT` of the image as the `file` of a form.
pub(crate) async fn upload(server: &Server, uri: &str, token: &str, image: &[u8], only_when_absent: bool) -> Answer {
    let mut body = b"--part\r\nContent-Disposition: form-data; name=\"file\"; filename=\"image\"\r\n\r\n".to_vec();
    body.extend_from_slice(image);
    body.extend_from_slice(b"\r\n--part--\r\n");
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=part");
    if only_when_absent {
        request = request.header(header::IF_NONE_MATCH, "*");
    }
    server.send(request.body(Body::from(body)).unwrap()).await
}

pub(crate) fn stored_width(path: &Path) -> u32 {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(images::format_of(&bytes), Some(ImageFormat::Webp), "{}", path.display());
    image::load_from_memory(&bytes).unwrap().width()
}

#[tokio::test]
async fn posters_and_banners_are_uploaded_and_replaced() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let person = server.create_person(&token, "One").await;
    let first = picture(40, 60, ImageFormat::Webp);
    let second = picture(50, 60, ImageFormat::Webp);

    for (kind, exists) in [
        ("poster", ErrorCode::PosterAlreadyExists),
        ("banner", ErrorCode::BannerAlreadyExists),
    ] {
        let uri = format!("/api/series/{serie}/{kind}");
        let created = upload(&server, &uri, &token, &first, true).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.headers[header::LOCATION], uri.as_str());
        assert_eq!(stored_width(&folder.join(kind)), 40);

        upload(&server, &uri, &token, &second, true)
            .await
            .assert_refused(StatusCode::PRECONDITION_FAILED, exists);
        assert_eq!(stored_width(&folder.join(kind)), 40);
        assert_eq!(
            upload(&server, &uri, &token, &second, false).await.status,
            StatusCode::OK
        );
        // Stored as sent.
        assert_eq!(std::fs::read(folder.join(kind)).unwrap(), second);
    }

    let uri = format!("/api/persons/{person}/poster");
    let stored = server.dir.path().join("persons").join(person.to_string());
    for (image, width) in [(&first, 40), (&second, 50)] {
        assert_eq!(upload(&server, &uri, &token, image, false).await.status, StatusCode::OK);
        assert_eq!(stored_width(&stored), width);
    }

    // Neither another format nor a poster wider than the settings allow is taken.
    let wide = picture(SettingsDataDto::default().max_poster_width + 1, 10, ImageFormat::Webp);
    let png = picture(40, 60, ImageFormat::Png);
    let uri = format!("/api/series/{serie}/poster");
    for bytes in [&wide, &png] {
        upload(&server, &uri, &token, bytes, false)
            .await
            .assert_refused(StatusCode::BAD_REQUEST, ErrorCode::InvalidPosterData);
    }
}

#[tokio::test]
async fn invalid_and_unwanted_uploads_are_refused() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let person = server.create_person(&token, "One").await;
    server.add_user("nobody", PASSWORD, "Adult", &[]).await;
    let nobody = server.sign_in("nobody", PASSWORD).await.access_token;
    let image = picture(40, 60, ImageFormat::Webp);
    let too_large = vec![0; 20 * 1024 * 1024 + 1];

    for (uri, invalid) in [
        (format!("/api/series/{serie}/poster"), ErrorCode::InvalidPosterData),
        (format!("/api/series/{serie}/banner"), ErrorCode::InvalidBannerData),
        (
            format!("/api/persons/{person}/poster"),
            ErrorCode::InvalidPersonPosterData,
        ),
    ] {
        for bytes in [&b"not an image"[..], &too_large] {
            upload(&server, &uri, &token, bytes, false)
                .await
                .assert_refused(StatusCode::BAD_REQUEST, invalid);
        }
        upload(&server, &uri, &nobody, &image, false)
            .await
            .assert_refused(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission);
    }
    upload(&server, "/api/series/999/poster", &token, &image, false)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::SerieDoesNotExist);
    upload(&server, "/api/persons/999/poster", &token, &image, false)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::PersonDoesNotExist);

    // The folder of the serie held by another: try again.
    std::fs::create_dir_all(server.save_point.join(serie.to_string())).unwrap();
    let _held = server.folders.acquire(serie).await;
    upload(&server, &format!("/api/series/{serie}/poster"), &token, &image, false)
        .await
        .assert_refused(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy);
}

#[tokio::test]
async fn an_upload_waiting_for_a_folder_follows_the_serie_to_its_new_save_point() {
    let server = Server::start().await;
    let token = server.sign_in("owner", PASSWORD).await.access_token;
    let serie = server.add_serie("Serie", None).await;
    let old = server.save_point.join(serie.to_string());
    let target = server.dir.path().join("moved");
    let new = target.join(serie.to_string());
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    let image = picture(40, 60, ImageFormat::Webp);
    let uri = format!("/api/series/{serie}/poster");

    let held = server.folders.acquire(serie).await;
    let moving = async {
        // Long enough for the upload to be waiting, well under `SERIE_FOLDER_WAIT`.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let path = target.to_string_lossy().into_owned();
        server
            .db
            .run(move |connection| -> Result<usize, DbError> {
                let save_point: i64 = diesel::insert_into(save_points::table)
                    .values((save_points::path.eq(path), save_points::creation.eq(chrono::Utc::now())))
                    .returning(save_points::id)
                    .get_result(connection)?;
                Ok(diesel::update(series::table.find(serie))
                    .set(series::save_point_id.eq(save_point))
                    .execute(connection)?)
            })
            .await
            .unwrap();
        drop(held);
    };
    let (answer, ()) = tokio::join!(upload(&server, &uri, &token, &image, false), moving);

    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(std::fs::read(new.join("poster")).unwrap(), image);
    assert!(!old.join("poster").exists());
}
