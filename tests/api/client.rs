//! The library's client against the router: routes, methods and bodies agree on both sides. One test per resource
//! module of the library's `api`, with a read and a write each.

use manax_library::ErrorCode;
use manax_library::api::ApiError;
use manax_library::api::ManaxApi;
use manax_library::dto::age_rating::AgeRatingCreateDto;
use manax_library::dto::batch::SeriesEditDto;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::feature::Feature;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::issue::IssueChapterReportedCreateDto;
use manax_library::dto::issue::IssueSerieReportedCreateDto;
use manax_library::dto::library::LibraryCreateDto;
use manax_library::dto::library::LibraryUpdateDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonCreateDto;
use manax_library::dto::person_role::PersonRoleCreateDto;
use manax_library::dto::rank::RankCreateDto;
use manax_library::dto::rank::RankDeletionAction;
use manax_library::dto::rank::UserRankCreateDto;
use manax_library::dto::read::ReadCreateDto;
use manax_library::dto::save_point::SavePointCreateDto;
use manax_library::dto::search::Search;
use manax_library::dto::serie::SerieCreateDto;
use manax_library::dto::serie::Status;
use manax_library::dto::serie_link::SerieLinkDto;
use manax_library::dto::setting::ImageFormat;
use manax_library::dto::source::SerieSourceLinkDto;
use manax_library::dto::source::SourceDefinition;
use manax_library::dto::tag::TagCreateDto;
use manax_library::dto::user::UserCreateDto;
use manax_library::dto::user::UserRole;
use manax_library::dto::user_category::UserCategoryCreateDto;
use manax_library::dto::volume::VolumeCreateDto;
use manax_library::notification::Notification;
use std::io::Write;
use std::time::Duration;

use crate::common::{PASSWORD, Server};
use crate::source_plugins::source_plugin;
use crate::uploads::picture;

async fn owner() -> (Server, ManaxApi) {
    let server = Server::start().await;
    let api = server.client("owner", PASSWORD).await;
    (server, api)
}

async fn enable(api: &ManaxApi, features: &[FeatureType]) {
    let features: Vec<Feature> = features.iter().map(|&key| Feature { key, value: true }).collect();
    api.set_features(&features).await.unwrap();
}

async fn create_serie(api: &ManaxApi) -> i64 {
    let serie = SerieCreateDto {
        title: "Serie".to_owned(),
    };
    api.create_serie(&serie).await.unwrap()
}

fn page() -> Vec<u8> {
    picture(720, 1000, ImageFormat::Webp)
}

/// Uploads chapter 1 of the serie, of two pages, and gives its id.
async fn upload_chapter(api: &ManaxApi, serie_id: i64) -> i64 {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for name in ["0.webp", "1.webp"] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&page()).unwrap();
    }
    let chapter = NewChapterDto {
        number: 1,
        serie_id,
        title: Some("First".to_owned()),
        creation: None,
        last_modification: None,
    };
    let archive = zip.finish().unwrap().into_inner();
    api.upload_chapter(&chapter, archive).await.unwrap();
    api.serie_chapter_ids(serie_id).await.unwrap()[0]
}

#[tokio::test]
async fn auth() {
    let (_server, api) = owner().await;
    assert!(api.my_permissions().await.unwrap().contains(&Permission::WriteSeries));

    let user = api.change_password(PASSWORD, "Battery-staple-2").await.unwrap();
    assert_eq!(user.username, "owner");
    let refresh = api.refresh_token().unwrap();
    api.sign_out();
    assert_eq!(api.resume(&refresh).await.unwrap().id, user.id);
    api.logout().await.unwrap();
    assert!(!api.is_signed_in());
}

#[tokio::test]
async fn series() {
    let (_server, api) = owner().await;
    let id = create_serie(&api).await;
    assert_eq!(api.serie_ids().await.unwrap(), [id]);
    assert_eq!(api.serie(id).await.unwrap().title, "Serie");
    assert_eq!(api.series(&[id]).await.unwrap()[0].id, id);
    let search = Search {
        query: "Ser".to_owned(),
        max_chapters: i32::MAX,
        ..Search::default()
    };
    assert_eq!(api.search_series(&search).await.unwrap(), [id]);

    api.upload_serie_poster(id, &page(), "poster.webp").await.unwrap();
    assert!(api.serie_poster(id).await.unwrap().is_some());

    let link = SerieLinkDto {
        directory: "/uploads/Serie".to_owned(),
        serie_id: id,
    };
    api.set_serie_link(&link).await.unwrap();
    assert_eq!(api.serie_links().await.unwrap()[0].directory, link.directory);
    let candidates = api.serie_link_candidates(&link.directory, Some(1)).await.unwrap();
    assert!(!candidates.is_empty());
    api.delete_serie_link(&link.directory).await.unwrap();
    assert!(api.serie_links().await.unwrap().is_empty());
}

#[tokio::test]
async fn chapters() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let id = upload_chapter(&api, serie).await;

    assert_eq!(api.chapter_ids().await.unwrap(), [id]);
    assert_eq!(api.serie_chapter_numbers(serie).await.unwrap(), [1]);
    let chapter = api.chapters(&[id]).await.unwrap().remove(0);
    assert_eq!((chapter.serie_id, chapter.number_of_pages), (serie, 2));
    assert_eq!(chapter.title.as_deref(), Some("First"));
    assert_eq!(api.chapter_page_sizes(id).await.unwrap()[0].width, 720);
    assert_eq!(api.chapter_page(id, 0).await.unwrap(), page());
    assert!(!api.chapter_archive(id).await.unwrap().is_empty());
    api.delete_chapter(id).await.unwrap();
    assert!(api.chapter_ids().await.unwrap().is_empty());
}

#[tokio::test]
async fn volumes() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let volume = VolumeCreateDto {
        serie_id: serie,
        start_index: 1,
        end_index: 3,
        title: "Volume".to_owned(),
    };
    let id = api.create_volume(&volume).await.unwrap();
    assert_eq!(api.volume(id).await.unwrap().title, "Volume");
    assert_eq!(api.serie_volumes(serie).await.unwrap()[0].id, id);
}

#[tokio::test]
async fn tags() {
    let (_server, api) = owner().await;
    let tag = TagCreateDto {
        name: "Tag".to_owned(),
        color_argb: -1,
    };
    let id = api.create_tag(&tag).await.unwrap();
    assert!(api.tag_ids().await.unwrap().contains(&id));
    assert_eq!(api.tag(id).await.unwrap().name, "Tag");
}

#[tokio::test]
async fn persons() {
    let (_server, api) = owner().await;
    let person = PersonCreateDto {
        first_name: "First".to_owned(),
        last_name: "Last".to_owned(),
        pseudonym: "Pen".to_owned(),
        description: String::new(),
    };
    let id = api.create_person(&person).await.unwrap();
    assert_eq!(api.persons().await.unwrap()[0].pseudonym, "Pen");
    api.set_person_poster(id, &page(), "poster.webp").await.unwrap();
    assert!(api.person_poster(id).await.unwrap().is_some());

    let role = PersonRoleCreateDto {
        name: "Letterer".to_owned(),
    };
    let role_id = api.create_person_role(&role).await.unwrap();
    let roles = api.person_roles().await.unwrap();
    assert!(roles.iter().any(|role| role.id == role_id && role.name == "Letterer"));
}

#[tokio::test]
async fn ranks_and_age_ratings() {
    let (_server, api) = owner().await;
    enable(&api, &[FeatureType::Ranks]).await;
    let serie = create_serie(&api).await;
    let rank = RankCreateDto {
        value: 1000,
        name: "Best".to_owned(),
    };
    let id = api.create_rank(&rank).await.unwrap();
    assert!(api.ranks().await.unwrap().iter().any(|rank| rank.id == id));
    let refused = api.create_rank(&rank).await.unwrap_err();
    assert!(
        matches!(
            refused,
            ApiError::Refused {
                code: ErrorCode::RankAlreadyExists,
                ..
            }
        ),
        "{refused:?}"
    );

    let mine = UserRankCreateDto {
        serie_id: serie,
        rank_id: id,
    };
    api.set_my_rank(&mine).await.unwrap();
    assert_eq!(api.my_ranks().await.unwrap()[0].rank_id, id);
    api.delete_rank(id, RankDeletionAction::MoveBelow).await.unwrap();
    assert_ne!(api.my_ranks().await.unwrap()[0].rank_id, id);
    api.remove_my_rank(serie).await.unwrap();
    assert!(api.my_ranks().await.unwrap().is_empty());

    let rating = AgeRatingCreateDto {
        name: "Elders".to_owned(),
        value: 99,
    };
    let id = api.create_age_rating(&rating).await.unwrap();
    let ratings = api.age_ratings().await.unwrap();
    assert!(ratings.iter().any(|rating| rating.id == id && rating.value == 99));
}

#[tokio::test]
async fn categories() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let category = UserCategoryCreateDto {
        name: "Later".to_owned(),
    };
    let id = api.create_category(&category).await.unwrap();
    api.add_serie_to_category(id, serie).await.unwrap();
    api.order_categories(&[id]).await.unwrap();
    let categories = api.my_categories().await.unwrap();
    assert_eq!(categories[0].name, "Later");
    assert_eq!(categories[0].serie_ids, [serie]);
}

#[tokio::test]
async fn issues() {
    let (_server, api) = owner().await;
    enable(&api, &[FeatureType::AutomaticIssues, FeatureType::ReportedIssues]).await;
    let serie = create_serie(&api).await;
    let chapter = upload_chapter(&api, serie).await;

    api.automatic_chapter_issues().await.unwrap();
    api.automatic_serie_issues().await.unwrap();

    let problem_id = api.reported_serie_issue_types().await.unwrap()[0].id;
    let report = IssueSerieReportedCreateDto {
        serie_id: serie,
        problem_id,
    };
    let id = api.report_serie_issue(&report).await.unwrap();
    assert_eq!(api.reported_serie_issues().await.unwrap()[0].id, id);
    api.close_serie_issue(id).await.unwrap();
    assert!(api.reported_serie_issues().await.unwrap().is_empty());

    let problem_id = api.reported_chapter_issue_types().await.unwrap()[0].id;
    let report = IssueChapterReportedCreateDto {
        chapter_id: chapter,
        problem_id,
    };
    let id = api.report_chapter_issue(&report).await.unwrap();
    assert_eq!(api.reported_chapter_issues().await.unwrap()[0].id, id);
    api.close_chapter_issue(id).await.unwrap();
    assert!(api.reported_chapter_issues().await.unwrap().is_empty());
}

#[tokio::test]
async fn reads() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let chapter = upload_chapter(&api, serie).await;
    let read = ReadCreateDto {
        chapter_id: chapter,
        page: 0,
        date: None,
        seconds: 0,
        mark: false,
    };
    api.mark_as_read(&read).await.unwrap();
    assert_eq!(api.serie_reads(serie).await.unwrap()[0].chapter_id, chapter);
    assert_eq!(api.continue_reading(5, None).await.unwrap()[0].chapter.id, chapter);
    assert_eq!(api.my_progress().await.unwrap()[0].chapters, 1);
    assert_eq!(api.my_stats().await.unwrap().chapters_total, 1);
    api.server_stats().await.unwrap();
    api.mark_previous_as_read(chapter).await.unwrap();
    let me = api.serie_reads(serie).await.unwrap()[0].user_id;
    api.mark_as_read_for(me, &read).await.unwrap();
    api.mark_as_unread(chapter).await.unwrap();
    assert!(api.serie_reads(serie).await.unwrap().is_empty());
}

#[tokio::test]
async fn history() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let chapter = upload_chapter(&api, serie).await;
    let read = ReadCreateDto {
        chapter_id: chapter,
        page: 0,
        date: None,
        seconds: 5,
        mark: false,
    };
    api.mark_as_read(&read).await.unwrap();
    let entries = api.history(20, None).await.unwrap();
    assert_eq!(entries[0].chapter.id, chapter);
    assert!(api.history(20, Some(entries[0].date)).await.unwrap().is_empty());
    api.remove_from_history(serie).await.unwrap();
    api.clear_history().await.unwrap();
    assert!(api.history(20, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn users() {
    let (_server, api) = owner().await;
    let user = UserCreateDto {
        role: UserRole::User,
        username: "reader".to_owned(),
        password: PASSWORD.to_owned(),
        age_rating_id: api.age_ratings().await.unwrap()[0].id,
    };
    let id = api.create_user(&user).await.unwrap();
    assert!(api.user_ids().await.unwrap().contains(&id));
    assert_eq!(api.user(id).await.unwrap().username, "reader");
    api.set_user_permissions(id, &[Permission::ReadSeries]).await.unwrap();
    assert_eq!(api.user_permissions(id).await.unwrap(), [Permission::ReadSeries]);
    assert!(!api.reset_password(id).await.unwrap().is_empty());
    api.delete_user(id).await.unwrap();
    assert!(!api.user_ids().await.unwrap().contains(&id));
}

#[tokio::test]
async fn libraries() {
    let (_server, api) = owner().await;
    let library = LibraryCreateDto {
        name: "Library".to_owned(),
        age_rating_id: None,
    };
    let id = api.create_library(&library).await.unwrap();
    assert_eq!(api.library_ids().await.unwrap(), [id]);
    let update = LibraryUpdateDto {
        name: "Renamed".to_owned(),
        age_rating_id: None,
    };
    api.update_library(id, &update).await.unwrap();
    assert_eq!(api.library(id).await.unwrap().name, "Renamed");
}

#[tokio::test]
async fn settings() {
    let (_server, api) = owner().await;
    enable(&api, &[FeatureType::Ranks]).await;
    let features = api.features().await.unwrap();
    assert!(features.iter().any(|f| f.key == FeatureType::Ranks && f.value));

    let mut settings = api.server_settings().await.unwrap();
    settings.max_description_length = 500;
    api.set_server_settings(&settings).await.unwrap();
    assert_eq!(api.server_settings().await.unwrap().max_description_length, 500);
}

#[tokio::test]
async fn save_points() {
    let (server, api) = owner().await;
    let folder = server.dir.path().join("other");
    std::fs::create_dir(&folder).unwrap();
    let folder = folder.to_string_lossy().into_owned();
    let listing = api.directories(&server.dir.path().to_string_lossy()).await.unwrap();
    assert!(listing.directories.iter().any(|directory| directory.path == folder));

    let save_point = SavePointCreateDto { path: folder.clone() };
    let id = api.create_save_point(&save_point).await.unwrap();
    assert!(api.save_point_ids().await.unwrap().contains(&id));
    assert_eq!(api.save_point(id).await.unwrap().path, folder);
    assert_eq!(api.save_point_deletion_preview(id).await.unwrap().series_count, 0);
    api.delete_save_point(id).await.unwrap();
    api.save_point_deletions().await.unwrap();
}

#[tokio::test]
async fn sources() {
    let (_server, api) = owner().await;
    let serie = create_serie(&api).await;
    let definition: SourceDefinition = serde_json::from_value(source_plugin("example")).unwrap();
    let id = api.create_source_plugin(&definition).await.unwrap();
    let plugins = api.source_plugins().await.unwrap();
    assert!(plugins.iter().any(|p| p.id == id && p.definition.key == "example"));

    let link = SerieSourceLinkDto {
        serie_id: serie,
        external_id: "42".to_owned(),
    };
    api.set_source_link(id, &link).await.unwrap();
    assert_eq!(api.source_links(id).await.unwrap()[0].external_id, "42");
    api.delete_source_link(id, serie).await.unwrap();
    assert!(api.source_links(id).await.unwrap().is_empty());
    api.delete_source_plugin(id).await.unwrap();
}

#[tokio::test]
async fn notifications() {
    let (_server, api) = owner().await;
    let api = std::sync::Arc::new(api);
    let (sender, mut events) = tokio::sync::mpsc::channel(16);
    let receiver = api.clone();
    let receiving = tokio::spawn(async move { receiver.receive_notifications(sender).await });

    // An event raised before the channel is open is lost: create libraries until one is heard of.
    let mut heard = None;
    for attempt in 0..50 {
        let library = LibraryCreateDto {
            name: format!("Library {attempt}"),
            age_rating_id: None,
        };
        api.create_library(&library).await.unwrap();
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
            if let Notification::LibraryCreated(library) = event {
                heard = Some(library.name);
            }
        }
        if heard.is_some() {
            break;
        }
    }
    assert!(heard.is_some_and(|name| name.starts_with("Library ")));
    receiving.abort();
}

#[tokio::test]
async fn batches() {
    let server = Server::start().await;
    let api = server.client("owner", PASSWORD).await;
    let serie = server.add_serie("Serie", None).await;
    server.add_pages(serie, 1, 2).await;
    let failed = api.mark_series(&[serie, 999], true).await.unwrap();
    assert_eq!(failed.len(), 1);
    let edit = SeriesEditDto {
        serie_ids: vec![serie],
        status: Some(Status::Hiatus),
        ..SeriesEditDto::default()
    };
    assert!(api.edit_series(&edit).await.unwrap().is_empty());
    assert_eq!(api.serie(serie).await.unwrap().status, Status::Hiatus);
    assert!(api.delete_series(&[serie]).await.unwrap().is_empty());
}
