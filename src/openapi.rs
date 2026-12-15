//! The OpenAPI document of the API, served in development only (see [`crate::routes`]).
//!
//! One stub per handler: the attribute carries the contract, the body is never run. `every_route_is_documented` keeps it in step with the routers.

#![allow(dead_code)]

use utoipa::OpenApi;
use utoipa::openapi::security::{Http, HttpAuthScheme, SecurityScheme};

#[allow(unused_imports)]
use manax_library::dto::{
    age_rating::*, chapter::*, feature::*, issue::*, library::*, permission::*, person::*, person_role::*, rank::*,
    read::*, save_point::*, search::*, serie::*, serie_link::*, setting::*, source::*, stats::*, tag::*, user::*,
    user_category::*, volume::*,
};

#[utoipa::path(
    get,
    path = "/api/libraries",
    tag = "libraries",
    description = "list",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn libraries_list() {}

#[utoipa::path(
    post,
    path = "/api/libraries",
    tag = "libraries",
    description = "Returns the id of the new library. 400 for a blank name, 409 when another library has it.",
    request_body = LibraryCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn libraries_create() {}

#[utoipa::path(
    get,
    path = "/api/libraries/{id}",
    tag = "libraries",
    description = "read",
    params(("id" = i64, Path)),
    responses((status = 200, body = LibraryDto)),
    security(("bearer" = [])),
)]
fn libraries_read() {}

#[utoipa::path(
    put,
    path = "/api/libraries/{id}",
    tag = "libraries",
    description = "400 for a blank name, 404 for a library hidden from the caller, 409 when another library has the name.",
    params(("id" = i64, Path)),
    request_body = LibraryUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn libraries_update() {}

#[utoipa::path(
    delete,
    path = "/api/libraries/{id}",
    tag = "libraries",
    description = "Its series are kept, without a library. 404 for a library hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn libraries_delete() {}

#[utoipa::path(
    get,
    path = "/api/tags",
    tag = "tags",
    description = "list",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn tags_list() {}

#[utoipa::path(
    post,
    path = "/api/tags",
    tag = "tags",
    description = "Returns the id of the new tag, unrated. 400 for a blank name, 409 when another tag has it.",
    request_body = TagCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn tags_create() {}

#[utoipa::path(
    get,
    path = "/api/tags/{id}",
    tag = "tags",
    description = "read",
    params(("id" = i64, Path)),
    responses((status = 200, body = TagDto)),
    security(("bearer" = [])),
)]
fn tags_read() {}

#[utoipa::path(
    put,
    path = "/api/tags/{id}",
    tag = "tags",
    description = "An unknown age rating leaves it unrated; a new one rerates its series, hidden ones included. 400 for a blank name, 404 for a tag hidden from the caller, 409 when another tag has the name.",
    params(("id" = i64, Path)),
    request_body = TagUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn tags_update() {}

#[utoipa::path(
    delete,
    path = "/api/tags/{id}",
    tag = "tags",
    description = "Removes it from every serie, hidden ones included, which are rerated. 404 for a tag hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn tags_delete() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/catalog",
    tag = "opds",
    description = "catalog",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_catalog() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/opensearch.xml",
    tag = "opds",
    description = "open_search",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_open_search() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/libraries",
    tag = "opds",
    description = "libraries_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_libraries_feed() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/libraries/{id}",
    tag = "opds",
    description = "library_series",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_library_series() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/persons",
    tag = "opds",
    description = "The persons of the series, one entry for each role a person has in any: its title is the name, its `manax:role` the role, and its link the series of that person in that role.",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_persons_feed() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/age-ratings",
    tag = "opds",
    description = "age_ratings_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_age_ratings_feed() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/tags",
    tag = "opds",
    description = "tags_feed",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_tags_feed() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/series",
    tag = "opds",
    description = "all_series",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_all_series() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/search",
    tag = "opds",
    description = "The address readers search from: `q` is the text, the other filters work as for the series.",
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_search() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/series/{id}",
    tag = "opds",
    description = "serie_chapters",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_serie_chapters() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/series/{id}/poster",
    tag = "opds",
    description = "poster",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_poster() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/chapters/{id}",
    tag = "opds",
    description = "One chapter as a feed of its own, for a reader that knows a chapter and needs its pages: the stream link tells how many there are, which no other part of the catalog does without listing the whole serie.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_chapter_feed() {}

#[utoipa::path(
    get,
    path = "/opds/v1.2/chapters/{id}/archive",
    tag = "opds",
    description = "The archive of the API, saved under the title of the serie: it is typed by users, so it may hold what a file name cannot.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("basic" = [])),
)]
fn opds_archive() {}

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
fn opds_page() {}

#[utoipa::path(
    get,
    path = "/api/chapters",
    tag = "chapters",
    description = "The ids of every chapter the caller may see.",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn chapters_list() {}

#[utoipa::path(
    post,
    path = "/api/chapters/lookup",
    tag = "chapters",
    description = "Unknown and hidden ids are left out.",
    request_body = Vec<i64>,
    responses((status = 200, body = Vec<ChapterDto>)),
    security(("bearer" = [])),
)]
fn chapters_lookup() {}

#[utoipa::path(
    get,
    path = "/api/chapters/{id}",
    tag = "chapters",
    description = "one",
    params(("id" = i64, Path)),
    responses((status = 200, body = ChapterDto)),
    security(("bearer" = [])),
)]
fn chapters_one() {}

#[utoipa::path(
    delete,
    path = "/api/chapters/{id}",
    tag = "chapters",
    description = "With its file. 503 `ServerBusy` while the serie folder is held.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn chapters_delete() {}

#[utoipa::path(
    get,
    path = "/api/chapters/{id}/archive",
    tag = "chapters",
    description = "The cbz itself, with ranges and ETag revalidation. Rate limited per address, like the pages.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn chapters_archive() {}

#[utoipa::path(
    get,
    path = "/api/chapters/{id}/page-sizes",
    tag = "chapters",
    description = "The size of every page, in page order, so a reader can lay the chapter out before any image arrives.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<PageSizeDto>)),
    security(("bearer" = [])),
)]
fn chapters_page_sizes() {}

#[utoipa::path(
    get,
    path = "/api/chapters/{id}/pages/{number}",
    tag = "chapters",
    description = "Pages are numbered from 0, in the natural order of their file names. Rate limited per address. \
        ETag and Last-Modified are those of the chapter file: 304 when the client's copy is current.",
    params(("id" = i64, Path), ("number" = i32, Path)),
    responses((status = 200), (status = 304)),
    security(("bearer" = [])),
)]
fn chapters_page() {}

#[utoipa::path(
    post,
    path = "/api/auth/login",
    tag = "auth",
    description = "Signs in. On a server with no user yet, the first sign-in claims it: that user becomes its owner.",
    request_body = UserLoginDto,
    responses((status = 200, body = UserLoginResultDto)),
)]
fn auth_login() {}

#[utoipa::path(
    post,
    path = "/api/auth/refresh",
    tag = "auth",
    description = "refresh",
    request_body = TokenRefreshRequestDto,
    responses((status = 200, body = UserLoginResultDto)),
)]
fn auth_refresh() {}

#[utoipa::path(
    post,
    path = "/api/auth/resume",
    tag = "auth",
    description = "A refresh by a client restoring a remembered session on start-up: unlike the refreshes keeping a session going, it counts as signing in.",
    request_body = TokenRefreshRequestDto,
    responses((status = 200, body = UserLoginResultDto)),
)]
fn auth_resume() {}

#[utoipa::path(
    get,
    path = "/api/auth/claim",
    tag = "auth",
    description = "Whether the server has no user yet, so can be claimed.",
    responses((status = 200, body = bool)),
)]
fn auth_claimable() {}

#[utoipa::path(
    post,
    path = "/api/auth/claim",
    tag = "auth",
    description = "Makes the first user, the owner, of a server with no user yet.",
    request_body = UserLoginDto,
    responses((status = 200, body = UserLoginResultDto)),
)]
fn auth_claim_server() {}

#[utoipa::path(
    post,
    path = "/api/auth/logout",
    tag = "auth",
    description = "Ends this session only: the other devices of the user keep theirs.",
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn auth_logout() {}

#[utoipa::path(
    post,
    path = "/api/auth/logout-everywhere",
    tag = "auth",
    description = "For a device in the wrong hands: none of the sessions of the user survives.",
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn auth_logout_everywhere() {}

#[utoipa::path(
    put,
    path = "/api/me/password",
    tag = "auth",
    description = "Needs the current password, and counts as a sign-in attempt for the lockout, so a stolen access token cannot be used to guess it. Every session of the user ends; the caller goes on with the new pair answered.",
    request_body = UserPasswordChangeDto,
    responses((status = 200, body = UserLoginResultDto)),
    security(("bearer" = [])),
)]
fn auth_change_password() {}

#[utoipa::path(
    get,
    path = "/api/series",
    tag = "series",
    description = "list",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn series_list() {}

#[utoipa::path(
    post,
    path = "/api/series",
    tag = "series",
    description = "Returns the id of the new serie, made on the save point chosen by `storage::choose_save_point`.",
    request_body = SerieCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn series_create() {}

#[utoipa::path(
    post,
    path = "/api/series/lookup",
    tag = "series",
    description = "lookup",
    request_body = Vec<i64>,
    responses((status = 200, body = Vec<SerieDto>)),
    security(("bearer" = [])),
)]
fn series_lookup() {}

#[utoipa::path(
    post,
    path = "/api/series/search",
    tag = "series",
    description = "The ids of the visible series passing every filter, by id.",
    request_body = Search,
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn series_search() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}",
    tag = "series",
    description = "one",
    params(("id" = i64, Path)),
    responses((status = 200, body = SerieDto)),
    security(("bearer" = [])),
)]
fn series_one() {}

#[utoipa::path(
    put,
    path = "/api/series/{id}",
    tag = "series",
    description = "Metadata, tags, alternative titles, a manual age rating, and while the `RelatedSeries` feature is on its relations and similar series. Tags hidden from the editor stay; credits naming an unknown person or role are dropped. Unless rated by hand, it is rerated from its tags and library, hidden from the editor or not.",
    params(("id" = i64, Path)),
    request_body = SerieUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn series_update() {}

#[utoipa::path(
    delete,
    path = "/api/series/{id}",
    tag = "series",
    description = "With its folder: chapters, poster and banner. 503 `ServerBusy` while the folder is held.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn series_delete() {}

#[utoipa::path(
    put,
    path = "/api/series/{id}/relations",
    tag = "series",
    description = "Replaces the relations of a serie and nothing else, so mirroring a relation onto the other side cannot overwrite a concurrent edit of its metadata.",
    params(("id" = i64, Path)),
    request_body = Vec<SerieRelationDto>,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn series_set_relations() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/chapters",
    tag = "series",
    description = "By number.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn series_chapter_ids() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/chapter-numbers",
    tag = "series",
    description = "By number.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn series_chapter_numbers() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/reads",
    tag = "series",
    description = "How far the caller read each chapter of the serie, one per chapter started.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<ReadDto>)),
    security(("bearer" = [])),
)]
fn series_reads() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/poster",
    tag = "series",
    description = "poster",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn series_poster() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/banner",
    tag = "series",
    description = "banner",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn series_banner() {}

#[utoipa::path(
    get,
    path = "/api/series/{id}/volumes",
    tag = "volumes",
    description = "In the order of their first chapter.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<VolumeDto>)),
    security(("bearer" = [])),
)]
fn volumes_serie_volumes() {}

#[utoipa::path(
    put,
    path = "/api/series/{id}/volumes",
    tag = "volumes",
    description = "Deletions (unknown ones skipped), partial updates and creations, all or nothing; the ranges are checked as the volumes end up, so volumes can trade ranges. Deleting needs `DeleteVolumes` too (403). 404 for a hidden serie or a volume to update that is not one of its own, 400 for a range refused.",
    params(("id" = i64, Path)),
    request_body = SerieVolumesEditDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn volumes_edit_serie_volumes() {}

#[utoipa::path(
    post,
    path = "/api/volumes",
    tag = "volumes",
    description = "Returns the id of the new volume. 404 for a hidden serie, 400 for a range refused.",
    request_body = VolumeCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn volumes_create() {}

#[utoipa::path(
    get,
    path = "/api/volumes/{id}",
    tag = "volumes",
    description = "read",
    params(("id" = i64, Path)),
    responses((status = 200, body = VolumeDto)),
    security(("bearer" = [])),
)]
fn volumes_read() {}

#[utoipa::path(
    put,
    path = "/api/volumes/{id}",
    tag = "volumes",
    description = "404 for a volume of a hidden serie, 400 for a range refused.",
    params(("id" = i64, Path)),
    request_body = VolumeUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn volumes_update() {}

#[utoipa::path(
    delete,
    path = "/api/volumes/{id}",
    tag = "volumes",
    description = "Its chapters are kept. 404 for a volume of a hidden serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn volumes_delete() {}

#[utoipa::path(
    get,
    path = "/api/me/stats",
    tag = "stats",
    description = "self_stats",
    responses((status = 200, body = UserStatsDto)),
    security(("bearer" = [])),
)]
fn stats_self_stats() {}

#[utoipa::path(
    get,
    path = "/api/stats",
    tag = "stats",
    description = "server_stats",
    responses((status = 200, body = ServerStatsDto)),
    security(("bearer" = [])),
)]
fn stats_server_stats() {}

#[utoipa::path(
    get,
    path = "/api/ranks",
    tag = "ranks",
    description = "list",
    responses((status = 200, body = Vec<RankDto>)),
    security(("bearer" = [])),
)]
fn ranks_list() {}

#[utoipa::path(
    post,
    path = "/api/ranks",
    tag = "ranks",
    description = "Returns the id of the new rank. 400 for a blank name, 409 when the name or value is taken.",
    request_body = RankCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn ranks_create() {}

#[utoipa::path(
    put,
    path = "/api/ranks/{id}",
    tag = "ranks",
    description = "404 for an unknown rank, 400 for a blank name, 409 when the name or value is taken.",
    params(("id" = i64, Path)),
    request_body = RankUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn ranks_update() {}

#[utoipa::path(
    delete,
    path = "/api/ranks/{id}",
    tag = "ranks",
    description = "What becomes of the series users gave the rank: removed from their ranking, or moved to the rank just above or below by value, in one transaction. 404 for an unknown rank, 400 `NoRankToMoveTo` when there is none to move to.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn ranks_delete() {}

#[utoipa::path(
    get,
    path = "/api/me/ranks",
    tag = "ranks",
    description = "The ranks the caller gave series they may see.",
    responses((status = 200, body = Vec<UserRankDto>)),
    security(("bearer" = [])),
)]
fn ranks_my_ranks() {}

#[utoipa::path(
    post,
    path = "/api/me/ranks",
    tag = "ranks",
    description = "Replaces the rank the caller gave the serie, if any. 404 for an unknown or hidden serie, or an unknown rank.",
    request_body = UserRankCreateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn ranks_set_my_rank() {}

#[utoipa::path(
    delete,
    path = "/api/me/ranks/{serie_id}",
    tag = "ranks",
    description = "Drops the rank the caller gave the serie; nothing to drop is no error. 404 for an unknown or hidden serie.",
    params(("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn ranks_remove_my_rank() {}

#[utoipa::path(
    get,
    path = "/api/users",
    tag = "users",
    description = "user_ids",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn users_user_ids() {}

#[utoipa::path(
    post,
    path = "/api/users",
    tag = "users",
    description = "Answers the id of the new user, who gets the default permissions of their role.",
    request_body = UserCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn users_create() {}

#[utoipa::path(
    get,
    path = "/api/users/{id}",
    tag = "users",
    description = "user",
    params(("id" = i64, Path)),
    responses((status = 200, body = UserDto)),
    security(("bearer" = [])),
)]
fn users_user() {}

#[utoipa::path(
    put,
    path = "/api/users/{id}",
    tag = "users",
    description = "The username, role and, while the age rating feature is on, age rating. A new age rating drops the user's access tokens.",
    params(("id" = i64, Path)),
    request_body = UserUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn users_update() {}

#[utoipa::path(
    delete,
    path = "/api/users/{id}",
    tag = "users",
    description = "delete",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn users_delete() {}

#[utoipa::path(
    post,
    path = "/api/users/{id}/password-reset",
    tag = "users",
    description = "Answers the new password, generated, as plain text. Every session of the user ends.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn users_reset_password() {}

#[utoipa::path(
    get,
    path = "/api/users/{id}/permissions",
    tag = "users",
    description = "user_permissions",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<Permission>)),
    security(("bearer" = [])),
)]
fn users_user_permissions() {}

#[utoipa::path(
    put,
    path = "/api/users/{id}/permissions",
    tag = "users",
    description = "Replaces the permissions of a user. `WritePermissions` is never given this way. The user's access tokens are dropped, so their next request refreshes them with the new permissions.",
    params(("id" = i64, Path)),
    request_body = Vec<i32>,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn users_set_permissions() {}

#[utoipa::path(
    get,
    path = "/api/me/permissions",
    tag = "users",
    description = "my_permissions",
    responses((status = 200, body = Vec<Permission>)),
    security(("bearer" = [])),
)]
fn users_my_permissions() {}

#[utoipa::path(
    get,
    path = "/api/features",
    tag = "features",
    description = "list",
    responses((status = 200, body = Vec<Feature>)),
    security(("bearer" = [])),
)]
fn features_list() {}

#[utoipa::path(
    put,
    path = "/api/features",
    tag = "features",
    description = "None is changed when a key is no feature. Read by hand: a number that is no feature is `InvalidFeatureData`, not the framework's unreadable body.",
    request_body = Vec<serde_json::Value>,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn features_set_many() {}

#[utoipa::path(
    put,
    path = "/api/features/{key}",
    tag = "features",
    description = "The key is the feature's number or its name.",
    params(("key" = i32, Path)),
    request_body = bool,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn features_set_one() {}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/automatic",
    tag = "issues",
    description = "automatic_chapters",
    responses((status = 200, body = Vec<IssueChapterAutomaticDto>)),
    security(("bearer" = [])),
)]
fn issues_automatic_chapters() {}

#[utoipa::path(
    get,
    path = "/api/issues/series/automatic",
    tag = "issues",
    description = "automatic_series",
    responses((status = 200, body = Vec<IssueSerieAutomaticDto>)),
    security(("bearer" = [])),
)]
fn issues_automatic_series() {}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/reported",
    tag = "issues",
    description = "reported_chapters",
    responses((status = 200, body = Vec<IssueChapterReportedDto>)),
    security(("bearer" = [])),
)]
fn issues_reported_chapters() {}

#[utoipa::path(
    post,
    path = "/api/issues/chapters/reported",
    tag = "issues",
    description = "Returns the id of the report. 404 for a chapter hidden from the caller or a type that does not exist, 409 when the caller reported this problem on this chapter already.",
    request_body = IssueChapterReportedCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn issues_report_chapter() {}

#[utoipa::path(
    get,
    path = "/api/issues/series/reported",
    tag = "issues",
    description = "reported_series",
    responses((status = 200, body = Vec<IssueSerieReportedDto>)),
    security(("bearer" = [])),
)]
fn issues_reported_series() {}

#[utoipa::path(
    post,
    path = "/api/issues/series/reported",
    tag = "issues",
    description = "Returns the id of the report. 404 for a serie hidden from the caller or a type that does not exist, 409 when the caller reported this problem on this serie already.",
    request_body = IssueSerieReportedCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn issues_report_serie() {}

#[utoipa::path(
    get,
    path = "/api/issues/chapters/reported/types",
    tag = "issues",
    description = "chapter_types",
    responses((status = 200, body = Vec<IssueReportedTypeDto>)),
    security(("bearer" = [])),
)]
fn issues_chapter_types() {}

#[utoipa::path(
    get,
    path = "/api/issues/series/reported/types",
    tag = "issues",
    description = "serie_types",
    responses((status = 200, body = Vec<IssueReportedTypeDto>)),
    security(("bearer" = [])),
)]
fn issues_serie_types() {}

#[utoipa::path(
    delete,
    path = "/api/issues/chapters/reported/{id}",
    tag = "issues",
    description = "404 for a report on a chapter hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn issues_close_chapter() {}

#[utoipa::path(
    delete,
    path = "/api/issues/series/reported/{id}",
    tag = "issues",
    description = "404 for a report on a serie hidden from the caller.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn issues_close_serie() {}

#[utoipa::path(
    get,
    path = "/api/persons",
    tag = "persons",
    description = "list",
    responses((status = 200, body = Vec<PersonDto>)),
    security(("bearer" = [])),
)]
fn persons_list() {}

#[utoipa::path(
    post,
    path = "/api/persons",
    tag = "persons",
    description = "Returns the id of the new person. 400 when the names and pseudonym are all blank, 409 when another person has the same three.",
    request_body = PersonCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn persons_create() {}

#[utoipa::path(
    put,
    path = "/api/persons/{id}",
    tag = "persons",
    description = "400 when the names and pseudonym are all blank, 409 when another person has the same three.",
    params(("id" = i64, Path)),
    request_body = PersonUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn persons_update() {}

#[utoipa::path(
    delete,
    path = "/api/persons/{id}",
    tag = "persons",
    description = "With their poster; their credits go from every serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn persons_delete() {}

#[utoipa::path(
    get,
    path = "/api/persons/{id}/poster",
    tag = "persons",
    description = "Revalidated by ETag. 404 `PersonHasNoPoster` when none was set.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn persons_poster() {}

#[utoipa::path(
    get,
    path = "/api/person-roles",
    tag = "persons",
    description = "list_roles",
    responses((status = 200, body = Vec<PersonRoleDto>)),
    security(("bearer" = [])),
)]
fn persons_list_roles() {}

#[utoipa::path(
    post,
    path = "/api/person-roles",
    tag = "persons",
    description = "Returns the id of the new person role. 400 for a blank name, 409 when another person role has it.",
    request_body = PersonRoleCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn persons_create_role() {}

#[utoipa::path(
    put,
    path = "/api/person-roles/{id}",
    tag = "persons",
    description = "Renames it. 400 for a blank name, 409 when another person role has it.",
    params(("id" = i64, Path)),
    request_body = PersonRoleUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn persons_update_role() {}

#[utoipa::path(
    delete,
    path = "/api/person-roles/{id}",
    tag = "persons",
    description = "The credits given in it go from every serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn persons_delete_role() {}

#[utoipa::path(
    get,
    path = "/api/age-ratings",
    tag = "age_ratings",
    description = "list",
    responses((status = 200, body = Vec<AgeRatingDto>)),
    security(("bearer" = [])),
)]
fn age_ratings_list() {}

#[utoipa::path(
    post,
    path = "/api/age-ratings",
    tag = "age_ratings",
    description = "Returns the id of the new age rating. 400 for a blank name or a value below 0.",
    request_body = AgeRatingCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn age_ratings_create() {}

#[utoipa::path(
    put,
    path = "/api/age-ratings/{id}",
    tag = "age_ratings",
    description = "A new value rerates every serie rated through its tags or library, hidden ones included. 404 for an unknown rating, 400 for a blank name or a value below 0.",
    params(("id" = i64, Path)),
    request_body = AgeRatingUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn age_ratings_update() {}

#[utoipa::path(
    delete,
    path = "/api/age-ratings/{id}",
    tag = "age_ratings",
    description = "404 for an unknown rating, 409 `AgeRatingInUse` while a user, serie, tag or library has it.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn age_ratings_delete() {}

#[utoipa::path(
    get,
    path = "/notificationHub",
    tag = "notifications",
    description = "connect",
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn notifications_connect() {}

#[utoipa::path(
    post,
    path = "/api/filesystem",
    tag = "save_points",
    description = "The folders in a folder of the server, hidden ones left out; an empty path for the root. 400 when the path is relative or cannot be read.",
    request_body = DirectoryRequestDto,
    responses((status = 200, body = DirectoryListingDto)),
    security(("bearer" = [])),
)]
fn filesystem_list() {}

#[utoipa::path(
    get,
    path = "/api/save-points",
    tag = "save_points",
    description = "list",
    responses((status = 200, body = Vec<i64>)),
    security(("bearer" = [])),
)]
fn save_points_list() {}

#[utoipa::path(
    post,
    path = "/api/save-points",
    tag = "save_points",
    description = "400 when the folder does not exist or the path is relative (it would depend on the server's working folder), 409 when it is a save point already or lies inside or around one.",
    request_body = SavePointCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn save_points_create() {}

#[utoipa::path(
    get,
    path = "/api/save-points/deletions",
    tag = "save_points",
    description = "The deletions running, so that a client which missed their notifications can catch up.",
    responses((status = 200, body = Vec<SavePointDeletionDto>)),
    security(("bearer" = [])),
)]
fn save_points_deletions() {}

#[utoipa::path(
    get,
    path = "/api/save-points/{id}",
    tag = "save_points",
    description = "read",
    params(("id" = i64, Path)),
    responses((status = 200, body = SavePointDto)),
    security(("bearer" = [])),
)]
fn save_points_read() {}

#[utoipa::path(
    delete,
    path = "/api/save-points/{id}",
    tag = "save_points",
    description = "Starts moving the series of the save point to the others, after which it is deleted. A 202 means started: the progress and the outcome are notified. 400 with the reason when refused, 409 while another deletion runs.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn save_points_delete() {}

#[utoipa::path(
    get,
    path = "/api/save-points/{id}/deletion-preview",
    tag = "save_points",
    description = "What deleting the save point would move, and why it would be refused if it would. Starts nothing.",
    params(("id" = i64, Path)),
    responses((status = 200, body = SavePointDeletionPreviewDto)),
    security(("bearer" = [])),
)]
fn save_points_deletion_preview() {}

#[utoipa::path(
    get,
    path = "/api/source-plugins",
    tag = "source_plugins",
    description = "The source plugins by id. Owner only.",
    responses((status = 200, body = Vec<SourcePluginDto>)),
    security(("bearer" = [])),
)]
fn source_plugins_list() {}

#[utoipa::path(
    post,
    path = "/api/source-plugins",
    tag = "source_plugins",
    description = "Returns the id of the new plugin. 400 for one that does not check, 409 when its key is taken. Owner only.",
    request_body = SourceDefinition,
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
fn source_plugins_create() {}

#[utoipa::path(
    put,
    path = "/api/source-plugins/{id}",
    tag = "source_plugins",
    description = "Replaces the plugin; its matches stay. 404, 400 for one that does not check, 409 when its key is taken. Owner only.",
    params(("id" = i64, Path)),
    request_body = SourceDefinition,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn source_plugins_update() {}

#[utoipa::path(
    delete,
    path = "/api/source-plugins/{id}",
    tag = "source_plugins",
    description = "Deletes the plugin with its matches. Owner only.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn source_plugins_delete() {}

#[utoipa::path(
    get,
    path = "/api/source-plugins/{id}/links",
    tag = "source_plugins",
    description = "The source entry of each serie matched with the plugin, hidden series left out. Owner only.",
    params(("id" = i64, Path)),
    responses((status = 200, body = Vec<SerieSourceLinkDto>)),
    security(("bearer" = [])),
)]
fn source_plugins_links() {}

#[utoipa::path(
    put,
    path = "/api/source-plugins/{id}/links",
    tag = "source_plugins",
    description = "Matches the serie to the entry, replacing its match. 404 for the plugin or a hidden serie, 400 for a blank or too long id. Owner only.",
    params(("id" = i64, Path)),
    request_body = SerieSourceLinkDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn source_plugins_set_link() {}

#[utoipa::path(
    delete,
    path = "/api/source-plugins/{id}/links/{serie_id}",
    tag = "source_plugins",
    description = "Forgets the match of the serie; nothing happens without one. Owner only.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn source_plugins_remove_link() {}

#[utoipa::path(
    get,
    path = "/api/me/categories",
    tag = "user_categories",
    description = "The caller's categories in their order, each with its series in the order they were added, hidden ones left out.",
    responses((status = 200, body = Vec<UserCategoryDto>)),
    security(("bearer" = [])),
)]
fn user_categories_list() {}

#[utoipa::path(
    post,
    path = "/api/me/categories",
    tag = "user_categories",
    description = "Returns the id of the new category, placed after the others. 400 for a blank or too long name, 409 when taken.",
    request_body = UserCategoryCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn user_categories_create() {}

#[utoipa::path(
    put,
    path = "/api/me/categories/order",
    tag = "user_categories",
    description = "Takes the ids of all the caller's categories, each once, in their new order. 400 for any other list.",
    request_body = Vec<i64>,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn user_categories_order() {}

#[utoipa::path(
    put,
    path = "/api/me/categories/{id}",
    tag = "user_categories",
    description = "404 for a category that is not the caller's, 400 for a blank or too long name, 409 when taken.",
    params(("id" = i64, Path)),
    request_body = UserCategoryUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn user_categories_rename() {}

#[utoipa::path(
    delete,
    path = "/api/me/categories/{id}",
    tag = "user_categories",
    description = "The series stay where they are: only their place in the category goes, hidden ones too.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn user_categories_delete() {}

#[utoipa::path(
    put,
    path = "/api/me/categories/{id}/series/{serie_id}",
    tag = "user_categories",
    description = "Does nothing when the serie is in it. 404 for a category that is not the caller's, or a serie that does not exist or is hidden from them.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn user_categories_add_serie() {}

#[utoipa::path(
    delete,
    path = "/api/me/categories/{id}/series/{serie_id}",
    tag = "user_categories",
    description = "Does nothing when the serie is not in it. 404 for a category that is not the caller's. A serie hidden from the caller stays, as it stays out of the list.",
    params(("id" = i64, Path), ("serie_id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn user_categories_remove_serie() {}

#[utoipa::path(
    get,
    path = "/api/settings",
    tag = "settings",
    description = "read",
    responses((status = 200, body = SettingsDataDto)),
    security(("bearer" = [])),
)]
fn settings_read() {}

#[utoipa::path(
    put,
    path = "/api/settings",
    tag = "settings",
    description = "write",
    request_body = SettingsDataDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn settings_write() {}

#[utoipa::path(
    get,
    path = "/api/me/continue-reading",
    tag = "reads",
    description = "The series the caller is reading, last read first, each with the first unfinished chapter numbered at or after the one read last. Where the caller is in a serie is the chapter read last, even an earlier one read again; of chapters marked together (same date) the furthest. A serie with nothing left to read from there is finished.",
    responses((status = 200, body = Vec<ContinueReadingDto>)),
    security(("bearer" = [])),
)]
fn reads_continue_reading() {}

#[utoipa::path(
    get,
    path = "/api/me/progress",
    tag = "reads",
    description = "How far the caller is in each visible serie they started (a chapter read, even one page): its chapters, and how many of them are finished. Series without a read are left out.",
    responses((status = 200, body = Vec<SerieProgressDto>)),
    security(("bearer" = [])),
)]
fn reads_progress() {}

#[utoipa::path(
    post,
    path = "/api/me/reads",
    tag = "reads",
    description = "Replaces the page reached before, unless the chapter was already finished. A date later than now is now.",
    request_body = ReadCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn reads_read() {}

#[utoipa::path(
    post,
    path = "/api/me/reads/before/{id}",
    tag = "reads",
    description = "Finishes every chapter of the serie numbered before this one. Finished ones keep the date they were read on.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn reads_read_previous() {}

#[utoipa::path(
    delete,
    path = "/api/me/reads/{id}",
    tag = "reads",
    description = "Forgets how far the caller read the chapter. Nothing to do is not an error.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn reads_unread() {}

#[utoipa::path(
    get,
    path = "/api/serie-links",
    tag = "serie_links",
    description = "list",
    responses((status = 200, body = Vec<SerieLinkDto>)),
    security(("bearer" = [])),
)]
fn serie_links_list() {}

#[utoipa::path(
    put,
    path = "/api/serie-links",
    tag = "serie_links",
    description = "Creates the link of the folder or re-points it.",
    request_body = SerieLinkDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn serie_links_set() {}

#[utoipa::path(
    delete,
    path = "/api/serie-links",
    tag = "serie_links",
    description = "remove",
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn serie_links_remove() {}

#[utoipa::path(
    get,
    path = "/api/serie-links/candidates",
    tag = "serie_links",
    description = "Series the folder could be linked to: by its name and, with `firstChapter`, by which series end just before it. Series matching by name come first, then by the chapter, then by title.",
    responses((status = 200, body = Vec<SerieLinkCandidateDto>)),
    security(("bearer" = [])),
)]
fn serie_links_candidates() {}

#[utoipa::path(
    post,
    path = "/api/chapters",
    tag = "uploads",
    description = "upload_chapter",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 201)),
    security(("bearer" = [])),
)]
fn uploads_upload_chapter() {}

#[utoipa::path(
    post,
    path = "/api/chapters/replacements",
    tag = "uploads",
    description = "The chapter is the one of the serie with this number.",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn uploads_replace_chapter() {}

#[utoipa::path(
    put,
    path = "/api/series/{id}/poster",
    tag = "uploads",
    description = "set_poster",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn uploads_set_poster() {}

#[utoipa::path(
    put,
    path = "/api/series/{id}/banner",
    tag = "uploads",
    description = "set_banner",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200)),
    security(("bearer" = [])),
)]
fn uploads_set_banner() {}

#[utoipa::path(
    put,
    path = "/api/persons/{id}/poster",
    tag = "uploads",
    description = "set_person_poster",
    params(("id" = i64, Path)),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 204)),
    security(("bearer" = [])),
)]
fn uploads_set_person_poster() {}

#[derive(OpenApi)]
#[openapi(
    info(title = "Manax", description = "Manax API"),
    paths(
        libraries_list,
        libraries_create,
        libraries_read,
        libraries_update,
        libraries_delete,
        tags_list,
        tags_create,
        tags_read,
        tags_update,
        tags_delete,
        opds_catalog,
        opds_open_search,
        opds_libraries_feed,
        opds_library_series,
        opds_persons_feed,
        opds_age_ratings_feed,
        opds_tags_feed,
        opds_all_series,
        opds_search,
        opds_serie_chapters,
        opds_poster,
        opds_chapter_feed,
        opds_archive,
        opds_page,
        chapters_list,
        chapters_lookup,
        chapters_one,
        chapters_delete,
        chapters_archive,
        chapters_page_sizes,
        chapters_page,
        auth_login,
        auth_refresh,
        auth_resume,
        auth_claimable,
        auth_claim_server,
        auth_logout,
        auth_logout_everywhere,
        auth_change_password,
        series_list,
        series_create,
        series_lookup,
        series_search,
        series_one,
        series_update,
        series_delete,
        series_set_relations,
        series_chapter_ids,
        series_chapter_numbers,
        series_reads,
        series_poster,
        series_banner,
        volumes_serie_volumes,
        volumes_edit_serie_volumes,
        volumes_create,
        volumes_read,
        volumes_update,
        volumes_delete,
        stats_self_stats,
        stats_server_stats,
        ranks_list,
        ranks_create,
        ranks_update,
        ranks_delete,
        ranks_my_ranks,
        ranks_set_my_rank,
        ranks_remove_my_rank,
        users_user_ids,
        users_create,
        users_user,
        users_update,
        users_delete,
        users_reset_password,
        users_user_permissions,
        users_set_permissions,
        users_my_permissions,
        features_list,
        features_set_many,
        features_set_one,
        issues_automatic_chapters,
        issues_automatic_series,
        issues_reported_chapters,
        issues_report_chapter,
        issues_reported_series,
        issues_report_serie,
        issues_chapter_types,
        issues_serie_types,
        issues_close_chapter,
        issues_close_serie,
        persons_list,
        persons_create,
        persons_update,
        persons_delete,
        persons_poster,
        persons_list_roles,
        persons_create_role,
        persons_update_role,
        persons_delete_role,
        age_ratings_list,
        age_ratings_create,
        age_ratings_update,
        age_ratings_delete,
        notifications_connect,
        filesystem_list,
        save_points_list,
        save_points_create,
        save_points_deletions,
        save_points_read,
        save_points_delete,
        save_points_deletion_preview,
        user_categories_list,
        user_categories_create,
        user_categories_order,
        user_categories_rename,
        user_categories_delete,
        user_categories_add_serie,
        user_categories_remove_serie,
        source_plugins_list,
        source_plugins_create,
        source_plugins_update,
        source_plugins_delete,
        source_plugins_links,
        source_plugins_set_link,
        source_plugins_remove_link,
        settings_read,
        settings_write,
        reads_continue_reading,
        reads_progress,
        reads_read,
        reads_read_previous,
        reads_unread,
        serie_links_list,
        serie_links_set,
        serie_links_remove,
        serie_links_candidates,
        uploads_upload_chapter,
        uploads_replace_chapter,
        uploads_set_poster,
        uploads_set_banner,
        uploads_set_person_poster,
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
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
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
}
