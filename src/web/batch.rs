//! Selecting many series on the lists and the categories page to act on them: read marks, categories and rank, what
//! the web UI changes of the user's own. The page offers them through [`Actions`]; `select.js` sends them here and
//! takes JSON back.

use std::collections::HashSet;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use diesel::prelude::*;
use manax_library::dto::batch::{MAX_BATCH_SERIES, SeriesCategoriesDto, SeriesRankDto, SeriesReadDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::UserCategoryCreateDto;
use serde::Serialize;

use super::WebError;
use super::categories::shown;
use super::series::{Listing, Place};
use super::visit::Visit;
use crate::access::Access;
use crate::error::{ApiError, ApiResult};
use crate::query;
use crate::reads::mark_series;
use crate::routes::ranks::{rank_series, scale};
use crate::routes::user_categories::{categories_of, categorize, create_category};
use crate::state::AppState;
use crate::web::dropdown::{Choice, Dropdown};
use crate::web::lang::Lang;

/// What the caller may do to the series they select.
#[derive(Default)]
pub(super) struct Actions {
    pub reads: bool,
    /// The user's categories, in their order; none when they may not change them.
    pub categories: Option<Vec<(i64, String)>>,
    /// The ranks, best first; empty when they may not give one.
    pub ranks: Vec<(i64, String)>,
}

impl Actions {
    pub fn load(access: &Access, connection: &mut SqliteConnection) -> ApiResult<Self> {
        let reads = access.holds(Permission::WriteChapterRead);
        let categories = access.own_categories(connection)?.map(|categories| {
            categories
                .into_iter()
                .map(|category| (category.id, category.name))
                .collect()
        });
        let ranks = if access.holds(Permission::ReadRanks) && access.holds(Permission::SetMyRank) {
            scale(connection)?
                .into_iter()
                .rev()
                .map(|rank| (rank.id, rank.name))
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            reads,
            categories,
            ranks,
        })
    }

    /// Whether there is anything to select series for.
    /// The rank to give, the best one chosen at first.
    pub fn rank_choice(&self, lang: &Lang) -> Dropdown {
        let mut choices: Vec<Choice> = self
            .ranks
            .iter()
            .enumerate()
            .map(|(place, (id, name))| Choice::named(*id, name.clone(), place == 0))
            .collect();
        choices.push(Choice::new("", lang.t("No rank"), choices.is_empty()));
        Dropdown::new(lang.t("Rank"), "rank", choices)
    }

    pub fn any(&self) -> bool {
        self.reads || self.categories.is_some() || !self.ranks.is_empty()
    }
}

/// How many series were not changed.
#[derive(Serialize)]
pub struct Outcome {
    failed: usize,
}

/// The fields of the form `select.js` sends.
struct Form(Vec<(String, String)>);

impl Form {
    fn read(body: &Bytes) -> Self {
        Self(query::pairs(&String::from_utf8_lossy(body)))
    }

    fn ids<'a>(&'a self, name: &'a str) -> impl Iterator<Item = i64> + 'a {
        self.0
            .iter()
            .filter(move |(key, _)| key == name)
            .filter_map(|(_, value)| value.parse().ok())
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The series selected, in the groups a batch takes.
    fn series(&self) -> Vec<Vec<i64>> {
        let ids: Vec<i64> = self.ids("serie").collect();
        ids.chunks(MAX_BATCH_SERIES).map(<[i64]>::to_vec).collect()
    }
}

/// `POST /web/series/batch/read`: `serie`…, and `read` (`true` for read, else unread).
pub async fn read(State(state): State<AppState>, visit: Visit, body: Bytes) -> Result<Json<Outcome>, WebError> {
    let form = Form::read(&body);
    let read = form.value("read") == Some("true");
    let mut failed = 0;
    for serie_ids in form.series() {
        let mark = SeriesReadDto { serie_ids, read };
        failed += mark_series(&state, &visit.user.caller, mark).await?.failed.len();
    }
    Ok(Json(Outcome { failed }))
}

/// `POST /web/series/batch/categories`: `serie`…, `add`… and `remove`…, and `new`, the name of a category to create
/// and add them to, empty for none.
pub async fn categories(State(state): State<AppState>, visit: Visit, body: Bytes) -> Result<Json<Outcome>, WebError> {
    let form = Form::read(&body);
    let mut add: Vec<i64> = form.ids("add").collect();
    if let Some(name) = form.value("new").map(str::trim).filter(|name| !name.is_empty()) {
        let wanted = UserCategoryCreateDto { name: name.to_owned() };
        add.push(create_category(&state, &visit.user.caller, wanted).await?);
    }
    let mut failed = 0;
    for serie_ids in form.series() {
        let change = SeriesCategoriesDto {
            serie_ids,
            add_category_ids: add.clone(),
            remove_category_ids: form.ids("remove").collect(),
        };
        failed += categorize(&state, &visit.user.caller, change).await?.failed.len();
    }
    Ok(Json(Outcome { failed }))
}

/// `POST /web/series/batch/rank`: `serie`…, and `rank`, empty to drop it.
pub async fn rank(State(state): State<AppState>, visit: Visit, body: Bytes) -> Result<Json<Outcome>, WebError> {
    let form = Form::read(&body);
    let rank_id = form.value("rank").and_then(|rank| rank.parse().ok());
    let mut failed = 0;
    for serie_ids in form.series() {
        let wanted = SeriesRankDto { serie_ids, rank_id };
        failed += rank_series(&state, &visit.user.caller, wanted).await?.failed.len();
    }
    Ok(Json(Outcome { failed }))
}

/// `GET /web/series/ids`: every series of the list at this address, its pages past the first included.
pub async fn ids(
    State(state): State<AppState>,
    visit: Visit,
    RawQuery(raw): RawQuery,
) -> Result<Json<Vec<i64>>, WebError> {
    ids_of(&state, visit, Listing::parse(Place::Series, raw.as_deref())).await
}

/// `GET /web/categories/ids`: as [`ids`], for the category page at this address.
pub async fn category_ids(
    State(state): State<AppState>,
    visit: Visit,
    RawQuery(raw): RawQuery,
) -> Result<Json<Vec<i64>>, WebError> {
    visit.access.require(Permission::ReadMyCategories)?;
    ids_of(&state, visit, Listing::parse(Place::Categories, raw.as_deref())).await
}

async fn ids_of(state: &AppState, visit: Visit, mut listing: Listing) -> Result<Json<Vec<i64>>, WebError> {
    let access = visit.access;
    access.require(Permission::ReadSeries)?;
    let ids = state
        .db
        .run(move |connection| -> Result<_, ApiError> {
            // As the list: a tag or person that is gone no longer filters.
            let tags = access.tags(connection)?;
            let persons = access.person_names(connection, &listing.persons)?;
            listing.tags.retain(|id| tags.iter().any(|(tag, _)| tag == id));
            listing.persons.retain(|id| persons.contains_key(id));
            let mut ids = access.matching(connection, listing.search())?;
            if listing.place == Place::Categories {
                let categories = categories_of(connection, access.user_id(), access.visibility())?;
                let held: HashSet<i64> = shown(&categories, listing.category)
                    .map(|category| category.serie_ids.iter().copied().collect())
                    .unwrap_or_default();
                ids.retain(|id| held.contains(id));
            }
            Ok(ids)
        })
        .await?;
    Ok(Json(ids))
}
