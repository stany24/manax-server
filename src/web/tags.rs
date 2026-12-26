//! Every tag the user may see, searched and sorted as in the client, each leading to its series. Read only.

use super::dropdown::{Choice, Dropdown};
use askama::Template;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use manax_library::dto::permission::Permission;

use super::WebError;
use super::lang::Lang;
use super::live::{Live, Part};
use super::visit::{Visit, part};
use crate::access::ListedTag;
use crate::error::ApiError;
use crate::query;
use crate::state::AppState;

/// The tags of the page, which a search swaps alone.
#[derive(Template)]
#[template(path = "tags_results.html")]
struct Results {
    lang: Lang,
    tags: Vec<ListedTag>,
    /// Whether there is no tag at all, searched or not.
    none: bool,
}

#[derive(Template)]
#[template(path = "tags.html")]
struct Tags {
    lang: Lang,
    live: Live,
    /// All of them, found by the search or not.
    count: usize,
    query: String,
    sort: Dropdown,
    results: Results,
}

/// `GET /web/tags`: the tags whose name holds `q`, by name or, with `sort=series`, the one of the most series first.
/// 403 without `ReadTags`, as `api/tags`.
pub async fn page(State(state): State<AppState>, visit: Visit, RawQuery(raw): RawQuery) -> Result<Response, WebError> {
    let (lang, access) = (visit.lang, visit.access.clone());
    access.require(Permission::ReadTags)?;
    let (mut search, mut by_series) = (String::new(), false);
    for (key, value) in query::pairs(raw.as_deref().unwrap_or_default()) {
        match key.as_str() {
            "q" => search = value.trim().chars().take(200).collect(),
            "sort" => by_series = value == "series",
            _ => {}
        }
    }
    let mut tags = state
        .db
        .run(move |connection| access.listed_tags(connection).map_err(ApiError::from))
        .await?;
    let count = tags.len();
    let wanted = search.to_lowercase();
    tags.retain(|tag| tag.label.name.to_lowercase().contains(&wanted));
    if by_series {
        // Stable: by name among those of as many series.
        tags.sort_by_key(|tag| std::cmp::Reverse(tag.series));
    }
    let results = Results {
        lang,
        tags,
        none: count == 0,
    };
    if visit.part.as_deref() == Some("results") {
        return Ok(part(&results));
    }
    let page = Tags {
        lang,
        live: Live::of(&[Part::TagList]),
        count,
        query: search,
        sort: Dropdown::new(
            lang.t("Sort by"),
            "sort",
            vec![
                Choice::new("name", lang.t("Name"), !by_series),
                Choice::new("series", lang.t("Series"), by_series),
            ],
        ),
        results,
    };
    Ok(visit.page(lang.t("Tags"), &page))
}
