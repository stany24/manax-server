//! The OpenAPI document of the API, served in development only (see [`super::docs`]).
//!
//! Each handler carries its own `#[utoipa::path]`. `every_route_is_documented` keeps the document in step with the
//! routers, `every_operation_is_described` its texts, and the requests of the API tests its success statuses.

use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

// The OPDS poster and page share the handler of the API's, which documents its own route: their OPDS routes are
// documented by these stubs, never run.

#[utoipa::path(
    get,
    path = "/opds/v1.2/series/{id}/poster",
    tag = "opds",
    description = "The poster of the API, revalidated by ETag. 404 for a hidden serie, or one without a poster.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
#[expect(dead_code, reason = "documentation only")]
fn opds_poster() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/chapters/{id}/pages/{number}",
    tag = "opds",
    description = "Pages are numbered from 0, in the natural order of their file names. Rate limited per address. \
        ETag and Last-Modified are those of the chapter file: 304 when the client's copy is current.",
    params(("id" = i64, Path), ("number" = i32, Path)),
    responses((status = 200), (status = 304)),
    security(("basic" = [])),
)]
#[expect(dead_code, reason = "documentation only")]
fn opds_page() {}

#[derive(OpenApi)]
#[openapi(
    info(title = "Manax", description = "Manax API"),
    paths(
        super::libraries::list,
        super::libraries::create,
        super::libraries::read,
        super::libraries::update,
        super::libraries::delete,
        super::tags::list,
        super::tags::create,
        super::tags::read,
        super::tags::update,
        super::tags::delete,
        super::opds::catalog,
        super::opds::open_search,
        super::opds::libraries_feed,
        super::opds::library_series,
        super::opds::persons_feed,
        super::opds::age_ratings_feed,
        super::opds::tags_feed,
        super::opds::all_series,
        super::opds::search,
        super::opds::serie_chapters,
        opds_poster,
        super::opds::chapter_feed,
        super::opds::archive,
        opds_page,
        super::chapters::list,
        super::chapters::lookup,
        super::chapters::set_titles,
        super::chapters::update_special,
        super::chapters::one,
        super::chapters::delete,
        super::chapters::archive,
        super::chapters::page_sizes,
        super::chapters::page,
        super::auth::login,
        super::auth::refresh,
        super::auth::resume,
        super::auth::claimable,
        super::auth::claim_server,
        super::limits::read,
        super::limits::write,
        super::limits::password_rules,
        super::auth::logout,
        super::auth::logout_everywhere,
        super::auth::change_password,
        super::series::list,
        super::serie_edit::create,
        super::series::lookup,
        super::series::latest,
        super::serie_search::search,
        super::series::one,
        super::serie_edit::update,
        super::serie_edit::delete,
        super::series_batch::edit,
        super::series_batch::delete,
        super::serie_edit::set_relations,
        super::series::chapter_ids,
        super::series::chapter_numbers,
        super::series::reads,
        super::series::poster,
        super::series::banner,
        super::volumes::serie_volumes,
        super::volumes::edit_serie_volumes,
        super::volumes::create,
        super::volumes::read,
        super::volumes::update,
        super::volumes::delete,
        super::stats::self_stats,
        super::stats::server_stats,
        super::ranks::list,
        super::ranks::create,
        super::ranks::update,
        super::ranks::delete,
        super::ranks::my_ranks,
        super::ranks::set_my_rank,
        super::ranks::set_series_rank,
        super::ranks::remove_my_rank,
        super::users::user_ids,
        super::users::create,
        super::users::user,
        super::users::update,
        super::users::delete,
        super::users::reset_password,
        super::users::user_permissions,
        super::users::set_permissions,
        super::users::my_permissions,
        super::features::list,
        super::features::set_many,
        super::features::set_one,
        super::issues::automatic_chapters,
        super::issues::automatic_series,
        super::issues::reported_chapters,
        super::issues::report_chapter,
        super::issues::reported_series,
        super::issues::report_serie,
        super::issues::chapter_types,
        super::issues::serie_types,
        super::issues::close_chapter,
        super::issues::close_serie,
        super::persons::list,
        super::persons::create,
        super::persons::update,
        super::persons::delete,
        super::persons::poster,
        super::persons::list_roles,
        super::persons::create_role,
        super::persons::update_role,
        super::persons::delete_role,
        super::age_ratings::list,
        super::age_ratings::create,
        super::age_ratings::update,
        super::age_ratings::delete,
        super::notifications::connect,
        super::filesystem::list,
        super::save_points::list,
        super::save_points::create,
        super::save_points::deletions,
        super::save_points::read,
        super::save_points::delete,
        super::save_points::deletion_preview,
        super::source_plugins::list,
        super::source_plugins::create,
        super::source_plugins::update,
        super::source_plugins::remove,
        super::source_plugins::links,
        super::source_plugins::set_link,
        super::source_plugins::remove_link,
        super::user_categories::list,
        super::user_categories::create,
        super::user_categories::order,
        super::user_categories::rename,
        super::user_categories::delete,
        super::user_categories::change_series,
        super::user_categories::add_serie,
        super::user_categories::remove_serie,
        super::backup::read,
        super::backup::write,
        super::backup::remove,
        super::backup::status,
        super::settings::read,
        super::settings::write,
        super::reads::continue_reading,
        super::reads::progress,
        super::reads::read,
        super::reads::read_series,
        super::reads::read_for,
        super::reads::read_previous,
        super::reads::unread,
        super::history::list,
        super::history::remove,
        super::history::clear,
        super::serie_links::list,
        super::serie_links::set,
        super::serie_links::remove,
        super::serie_links::candidates,
        super::uploads::upload_chapter,
        super::uploads::replace_chapter,
        super::uploads::upload_special,
        super::uploads::replace_special,
        super::uploads::set_poster,
        super::uploads::set_banner,
        super::uploads::set_person_poster,
    ),
    modifiers(&Security),
)]
pub struct ApiDoc;

struct Security;

impl utoipa::Modify for Security {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme("bearer", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)));
        components.add_security_scheme("basic", SecurityScheme::Http(Http::new(HttpAuthScheme::Basic)));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// Every `.route("path", get(..).post(..))` in the sources, as `METHOD path`.
    fn routed() -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src/routes")).unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with("openapi.rs") {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            let Some((_, routes)) = text.split_once("pub fn routes()") else {
                continue;
            };
            let routes = routes.split("\n}\n").next().unwrap();
            for route in routes.split(".route(").skip(1) {
                let (path, handlers) = route.split_once(',').unwrap();
                let path = path.trim().trim_matches('"');
                let path = if path == "notification::PATH" {
                    "/notificationHub"
                } else {
                    path
                };
                let handlers = &handlers[..handlers.find("\n        )").or(handlers.rfind(')')).unwrap()];
                for method in ["get", "post", "put", "delete"] {
                    let mut rest = handlers;
                    while let Some(at) = rest.find(&format!("{method}(")) {
                        let before = rest[..at].chars().next_back();
                        if before.is_none_or(|c| !c.is_alphanumeric() && c != '_') {
                            found.insert(format!("{} {path}", method.to_uppercase()));
                        }
                        rest = &rest[at + method.len()..];
                    }
                }
            }
        }
        found
    }

    #[test]
    fn every_route_is_documented() {
        let document = ApiDoc::openapi();
        let mut documented = BTreeSet::new();
        for (path, item) in &document.paths.paths {
            for (method, present) in [
                ("GET", item.get.is_some()),
                ("POST", item.post.is_some()),
                ("PUT", item.put.is_some()),
                ("DELETE", item.delete.is_some()),
            ] {
                if present {
                    documented.insert(format!("{method} {path}"));
                }
            }
        }
        assert_eq!(routed(), documented);
    }

    #[test]
    fn every_operation_is_described() {
        let document = ApiDoc::openapi();
        for (path, item) in &document.paths.paths {
            for operation in [&item.get, &item.post, &item.put, &item.delete].into_iter().flatten() {
                let description = operation.description.as_deref().unwrap_or_default();
                // The name of the handler is no description.
                assert!(description.contains(' '), "{path}: {description:?}");
            }
        }
    }
}
