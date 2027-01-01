//! What the signed-in user gets of the catalogue, on the web UI, in the search of the API and in OPDS. [`Access`] is the
//! one place asking whether they may: each of its loaders needs the permission and the feature its API route needs,
//! keeps to the age rating, and gives nothing rather than refuse, so that a page leaves the part out. Whoever answers
//! asks for what it shows and checks nothing but [`Access::require`], for what it is no answer without: refusing is
//! theirs to do.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use diesel::dsl::{IntoBoxed, Select, count_star, sql};
use diesel::prelude::*;
use diesel::sql_types::Text;
use diesel::sqlite::Sqlite;
use manax_library::dto::action::Action;
use manax_library::dto::chapter::{ChapterDto, ChapterPlace};
use manax_library::dto::feature::FeatureType;
use manax_library::dto::history::HistoryEntryDto;
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::RankDto;
use manax_library::dto::read::{
    ChapterProgress, ContinueReadingDto, SerieProgressDto, is_finished, reading_position, start_page,
};
use manax_library::dto::search::Search;
use manax_library::dto::serie::{SerieDto, SerieRelationType};
use manax_library::dto::stats::UserStatsDto;
use manax_library::dto::user_category::UserCategoryDto;

use crate::auth::Caller;
use crate::categories::categories_of;
use crate::db::lowercase;
use crate::error::ApiResult;
use crate::features::Features;
use crate::ranking::{my_ranks_of, scale};
use crate::reads::{continue_reading_of, history_of, page_reached, progress_of, unsigned};
use crate::schema::{
    age_ratings, every_chapter, every_read, libraries, person_roles, persons, ranks, serie_persons, serie_tags, series,
    tags, user_ranks, volumes,
};
use crate::serie::search::{self, Page, RoleCredits, Wanted};
use crate::serie::{self, find_chapter, latest_series};
use crate::serie::{load_persons, load_series, person_name};
use crate::state::AppState;
use crate::stats::self_stats_of;
use crate::visibility::{ReadContext, Visibility, visible_libraries, visible_serie_ids, visible_series, visible_tags};

#[derive(Clone)]
pub struct Access {
    caller: Caller,
    features: Arc<Features>,
    /// Whether special chapters are shown and counted.
    specials: bool,
    /// The maximum age rating of the series listed, on the home page: not part of what the user may see.
    listed_max: Option<i64>,
}

/// A serie as a picture and its title.
pub struct Cover {
    pub id: i64,
    pub title: String,
}

/// Every serie the user may see, by the rank they gave it.
#[derive(Default)]
pub struct TierList {
    /// The whole scale, best rank first.
    pub tiers: Vec<Tier>,
    pub unranked: Vec<Placed>,
}

/// A rank and the series given it, by title.
pub struct Tier {
    pub id: i64,
    pub name: String,
    pub series: Vec<Placed>,
}

/// A serie of the tier list.
pub struct Placed {
    pub id: i64,
    pub title: String,
    /// Where it is among all the series by title, whatever their rank.
    pub place: usize,
}

/// A serie in a grid, with how far the user is in it as the client marks its covers: nothing for a serie not started.
pub struct Card {
    pub id: i64,
    pub title: String,
    pub chapters: u64,
    /// The chapters left to finish; 0 when none is started or all are finished.
    pub unread: u32,
    /// The chapters finished.
    pub read: u32,
    /// Every chapter is.
    pub finished: bool,
}

/// A tag as the client shows it: its name behind a dot of its colour.
#[derive(Clone)]
pub struct TagLabel {
    pub id: i64,
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
}

/// A tag among all of them.
pub struct ListedTag {
    pub label: TagLabel,
    /// The series of the tag the user may see; `None` to one who may not see series.
    pub series: Option<u64>,
    /// The name of its age rating, to a user who may see them.
    pub age_rating: Option<String>,
}

impl ListedTag {
    /// Whether there is a serie to show for it.
    pub fn has_series(&self) -> bool {
        self.series.is_some_and(|count| count > 0)
    }
}

pub struct Library {
    pub id: i64,
    pub name: String,
    pub creation: DateTime<Utc>,
}

/// A person in a role they have in a serie the user may see.
pub struct Credited {
    pub role_id: i64,
    pub role: String,
    pub person_id: i64,
    pub name: String,
}

pub struct Credit {
    pub person_id: i64,
    pub name: String,
    pub role: String,
}

/// A person with what they made.
pub struct Person {
    pub id: i64,
    pub name: String,
    pub description: String,
    /// The roles they have in the series below, by name.
    pub roles: Vec<(i64, String)>,
    /// The series the user may see with a credit of theirs, by title, and the roles they have in each.
    pub series: Vec<(Card, Vec<i64>)>,
}

/// How far the user is in a chapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadState {
    Unread,
    /// The page reached, from 1.
    Started(u32),
    Finished,
}

/// A chapter in the list of its serie.
pub struct Chapter {
    pub id: i64,
    pub place: ChapterPlace,
    /// `None` for a special chapter, whose title stands for it.
    pub number: Option<u32>,
    pub title: Option<String>,
    pub pages: u32,
    pub added: DateTime<Utc>,
    /// `None` to a user who may not see their reads.
    pub state: Option<ReadState>,
}

/// A chapter as a catalog lists it: with its dates, and nothing of what the user read.
#[derive(Queryable)]
pub struct Listed {
    pub id: i64,
    pub serie_id: i64,
    /// Its number, or the one a special chapter comes after.
    pub place: Option<i64>,
    pub special: bool,
    pub title: Option<String>,
    pub pages: i64,
    pub creation: DateTime<Utc>,
    pub last_modification: DateTime<Utc>,
}

pub struct Volume {
    pub title: String,
    /// Its first and last chapters, by number.
    pub range: (u32, u32),
}

/// The chapter to go on with, by the library's rule.
pub struct Next {
    pub id: i64,
    /// `None` for a special chapter.
    pub number: Option<u32>,
    pub title: Option<String>,
    /// Whether the user read any of the serie.
    pub started: bool,
}

/// What a serie has to read.
pub struct Chapters {
    /// In the order they are read.
    pub chapters: Vec<Chapter>,
    /// By first chapter.
    pub volumes: Vec<Volume>,
    /// None when every chapter is read, or to a user who may not see their reads.
    pub next: Option<Next>,
    /// Whether the user may mark a chapter read or unread.
    pub marks: bool,
    /// Whether the user may report an issue with a chapter.
    pub reports: bool,
}

/// A chapter to read, and where it is in its serie.
pub struct OpenChapter {
    pub id: i64,
    pub serie_id: i64,
    /// None for a user who may read chapters but not series.
    pub serie_title: Option<String>,
    /// `None` for a special chapter, whose title stands for it.
    pub number: Option<u32>,
    pub title: Option<String>,
    pub pages: u32,
    /// The page to open on, from 0: where the user stopped, by the library's rule.
    pub start: u32,
    /// The chapters before and after it, by id.
    pub previous: Option<i64>,
    pub next: Option<i64>,
    /// Whether the user's progress is recorded.
    pub report: bool,
}

/// A serie another one names.
pub struct Linked {
    pub cover: Cover,
    /// `None` for a similar serie.
    pub relation: Option<SerieRelationType>,
}

impl TagLabel {
    fn new(id: i64, name: String, argb: i32) -> Self {
        Self {
            id,
            name,
            color: format!("#{:06x}", argb.cast_unsigned() & 0x00ff_ffff),
        }
    }
}

type ListedColumns = (
    every_chapter::id,
    every_chapter::serie_id,
    every_chapter::place,
    every_chapter::special,
    every_chapter::title,
    every_chapter::number_of_pages,
    every_chapter::creation,
    every_chapter::last_modification,
);
type ListedQuery = IntoBoxed<'static, Select<every_chapter::table, ListedColumns>, Sqlite>;

impl Access {
    pub fn of(caller: Caller, state: &AppState) -> Self {
        Self {
            caller,
            features: state.features.clone(),
            specials: state.features.specials(),
            listed_max: None,
        }
    }

    /// The access of the home page: its rows leave out the series rated above `max`, the maximum the user picked, if
    /// they may read the age ratings. The lists of series and the other pages keep all the user may see.
    pub fn on_home(mut self, max: Option<i64>) -> Self {
        if self.holds(Permission::ReadAgeRatings) {
            self.listed_max = max;
        }
        self
    }

    /// The series the lists show.
    fn listed(&self) -> Visibility {
        self.visibility().at_most(self.listed_max)
    }

    fn user_id(&self) -> i64 {
        self.caller.user_id()
    }

    fn visibility(&self) -> Visibility {
        self.caller.visibility
    }

    /// Whether the user holds the permission and its features are on.
    pub fn holds(&self, permission: Permission) -> bool {
        self.caller.allow(&self.features, permission).is_ok()
    }

    /// 403 without the permission, or with its features off.
    pub fn require(&self, permission: Permission) -> ApiResult<()> {
        self.caller.allow(&self.features, permission)
    }

    /// Whether series are shown with their banner.
    pub fn banners(&self) -> bool {
        self.holds(Permission::ReadSeries) && self.features.is_enabled(FeatureType::Banners)
    }

    /// These series, in the order of the ids.
    pub fn series(&self, connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<Vec<SerieDto>> {
        if !self.holds(Permission::ReadSeries) {
            return Ok(Vec::new());
        }
        let context = ReadContext {
            specials: self.specials,
            ..self.caller.read_context(&self.features)
        };
        let mut found: HashMap<i64, SerieDto> = load_series(connection, &context, ids)?
            .into_iter()
            .map(|serie| (serie.id, serie))
            .collect();
        Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
    }

    /// The covers of these series, in the order of the ids.
    pub fn covers(&self, connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<Vec<Cover>> {
        Ok(self
            .series(connection, ids)?
            .into_iter()
            .map(|serie| Cover {
                id: serie.id,
                title: serie.title,
            })
            .collect())
    }

    /// The cards of these series, in the order of the ids, marked with the progress of the user when they may see it.
    pub fn cards(&self, connection: &mut SqliteConnection, ids: &[i64]) -> ApiResult<Vec<Card>> {
        let progress: HashMap<i64, SerieProgressDto> = if self.reads_progress() {
            progress_of(connection, self.visibility(), self.specials, self.user_id(), Some(ids))?
                .into_iter()
                .map(|progress| (progress.serie_id, progress))
                .collect()
        } else {
            HashMap::new()
        };
        Ok(self
            .series(connection, ids)?
            .into_iter()
            .map(|serie| {
                let (read, all) = progress
                    .get(&serie.id)
                    .map_or((0, 0), |progress| (progress.finished, progress.chapters));
                Card {
                    id: serie.id,
                    title: serie.title,
                    chapters: serie.chapter_count.max(0) as u64,
                    unread: all.saturating_sub(read),
                    read,
                    finished: all > 0 && read >= all,
                }
            })
            .collect())
    }

    /// Whether the user may see how far they are and what they read, as `api/me/progress` and `api/me/history`.
    pub fn reads_progress(&self) -> bool {
        self.caller.allow_action(&self.features, Action::ReadProgress).is_ok()
    }

    /// Drops the filters on what the caller may not read, by its permission or its feature: they would tell which series
    /// hold it. The list is then as without them.
    pub(crate) fn keep_allowed(&self, search: &mut Search, credits: &mut RoleCredits) {
        if !self.holds(Permission::ReadLibraries) {
            search.included_libraries.clear();
            search.excluded_libraries.clear();
        }
        if !self.holds(Permission::ReadTags) {
            search.included_tags.clear();
            search.excluded_tags.clear();
        }
        if !self.holds(Permission::ReadPersons) {
            search.included_persons.clear();
            search.excluded_persons.clear();
            *credits = RoleCredits::default();
        }
        if !self.holds(Permission::ReadAgeRatings) {
            search.included_age_ratings.clear();
            search.excluded_age_ratings.clear();
        }
        if !self.holds(Permission::ReadRanks) {
            search.included_ranks.clear();
            search.excluded_ranks.clear();
        }
        if !self.reads_progress() {
            search.included_read_statuses.clear();
        }
    }

    /// The ids of the series passing the search, by id, filtered only on what the user may read.
    pub fn matching(&self, connection: &mut SqliteConnection, mut search: Search) -> QueryResult<Vec<i64>> {
        if !self.holds(Permission::ReadSeries) {
            return Ok(Vec::new());
        }
        self.keep_allowed(&mut search, &mut RoleCredits::default());
        search::matching(connection, self.visibility(), self.specials, &search, self.user_id())
    }

    /// A page of a list of series, filtered only on what the user may read.
    pub(crate) fn page(&self, connection: &mut SqliteConnection, mut wanted: Wanted) -> QueryResult<Page> {
        if !self.holds(Permission::ReadSeries) {
            return Ok(Page {
                ids: Vec::new(),
                total: 0,
            });
        }
        self.keep_allowed(&mut wanted.search, &mut wanted.credits);
        search::page(connection, self.listed(), self.specials, self.user_id(), &wanted)
    }

    /// The series that got a chapter last, the newest first, from the place `first` (from 0); none without
    /// `ReadSeries` and `ReadChapters`, as `api/series/latest-chapters`.
    pub fn latest_series(&self, connection: &mut SqliteConnection, first: i64, count: i64) -> QueryResult<Vec<i64>> {
        if !self.holds(Permission::ReadSeries) || !self.holds(Permission::ReadChapters) {
            return Ok(Vec::new());
        }
        latest_series(connection, self.listed(), first, count)
    }

    /// Where the user left off, latest first, each with the title of its serie.
    pub fn continue_reading(
        &self,
        connection: &mut SqliteConnection,
        count: usize,
    ) -> ApiResult<Vec<(ContinueReadingDto, String)>> {
        if !self.reads_progress() {
            return Ok(Vec::new());
        }
        let items = continue_reading_of(connection, self.listed(), self.specials, self.user_id(), count)?;
        let ids: Vec<i64> = items.iter().map(|item| item.chapter.serie_id).collect();
        let titles = self.titles(connection, &ids)?;
        Ok(items
            .into_iter()
            .filter_map(|item| {
                let title = titles.get(&item.chapter.serie_id)?.clone();
                Some((item, title))
            })
            .collect())
    }

    /// The last `count` series the user read, last first, each with the chapter read last and its title; `before` gives
    /// the older ones.
    pub fn history(
        &self,
        connection: &mut SqliteConnection,
        count: usize,
        before: Option<DateTime<Utc>>,
    ) -> QueryResult<Vec<(HistoryEntryDto, String)>> {
        if !self.reads_progress() {
            return Ok(Vec::new());
        }
        let entries = history_of(
            connection,
            self.user_id(),
            self.visibility(),
            self.specials,
            count,
            before,
        )?;
        let ids: Vec<i64> = entries.iter().map(|entry| entry.chapter.serie_id).collect();
        let titles = self.titles(connection, &ids)?;
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let title = titles.get(&entry.chapter.serie_id)?.clone();
                Some((entry, title))
            })
            .collect())
    }

    fn titles(&self, connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<HashMap<i64, String>> {
        Ok(self
            .covers(connection, ids)?
            .into_iter()
            .map(|cover| (cover.id, cover.title))
            .collect())
    }

    /// The series related to this one, then those similar to it, with the `RelatedSeries` feature.
    pub fn linked(&self, connection: &mut SqliteConnection, serie: &SerieDto) -> QueryResult<Vec<Linked>> {
        if !self.features.is_enabled(FeatureType::RelatedSeries) {
            return Ok(Vec::new());
        }
        let related = serie
            .relations
            .iter()
            .map(|relation| (relation.related_serie_id, Some(relation.relation_type)));
        let similar = serie.similar_serie_ids.iter().map(|similar| (*similar, None));
        let links: Vec<(i64, Option<SerieRelationType>)> = related.chain(similar).collect();
        let ids: Vec<i64> = links.iter().map(|link| link.0).collect();
        let titles = self.titles(connection, &ids)?;
        Ok(links
            .into_iter()
            .filter_map(|(id, relation)| {
                let title = titles.get(&id)?.clone();
                Some(Linked {
                    cover: Cover { id, title },
                    relation,
                })
            })
            .collect())
    }

    /// The chapters of a serie in order, with its volumes and how far the user is in each; none of a serie they may not
    /// see.
    pub fn chapters(&self, connection: &mut SqliteConnection, serie_id: i64) -> QueryResult<Option<Chapters>> {
        if !self.holds(Permission::ReadChapters) {
            return Ok(None);
        }
        let shows_reads = self.holds(Permission::ReadChapterRead);
        let found: Vec<serie::Chapter> = every_chapter::table
            .filter(every_chapter::serie_id.eq(serie_id))
            .filter(every_chapter::special.le(self.specials))
            .filter(every_chapter::serie_id.eq_any(visible_serie_ids(self.visibility())))
            .order((every_chapter::place, every_chapter::position))
            .select(serie::Chapter::as_select())
            .load(connection)?;
        let found: Vec<ChapterDto> = found.into_iter().map(serie::Chapter::into_dto).collect();
        let reads: HashMap<i64, (u32, DateTime<Utc>)> = if shows_reads {
            every_read::table
                .filter(every_read::serie_id.eq(serie_id))
                .filter(every_read::user_id.eq(self.user_id()))
                .select((every_read::chapter_id, every_read::page, every_read::date))
                .load::<(i64, i64, DateTime<Utc>)>(connection)?
                .into_iter()
                .map(|(id, page, date)| (id, (unsigned(page), date)))
                .collect()
        } else {
            HashMap::new()
        };
        let volumes: Vec<(String, i64, i64)> = if self.holds(Permission::ReadVolumes) {
            volumes::table
                .filter(volumes::serie_id.eq(serie_id))
                .filter(volumes::serie_id.eq_any(visible_serie_ids(self.visibility())))
                .order(volumes::start_index)
                .select((volumes::title, volumes::start_index, volumes::end_index))
                .load(connection)?
        } else {
            Vec::new()
        };
        let next = if shows_reads {
            let progress: Vec<ChapterProgress> = found
                .iter()
                .map(|chapter| ChapterProgress {
                    chapter_id: chapter.id,
                    number_of_pages: chapter.number_of_pages,
                    read: reads.get(&chapter.id).copied(),
                })
                .collect();
            let position = reading_position(&progress);
            position.next.and_then(|id| {
                let chapter = found.iter().find(|chapter| chapter.id == id)?;
                Some(Next {
                    id,
                    number: chapter.number,
                    title: chapter.title.clone(),
                    started: position.last_read.is_some(),
                })
            })
        } else {
            None
        };
        Ok(Some(Chapters {
            chapters: found
                .into_iter()
                .map(|chapter| Chapter {
                    id: chapter.id,
                    place: chapter.place(),
                    number: chapter.number,
                    pages: chapter.number_of_pages,
                    added: chapter.creation,
                    state: shows_reads.then(|| match reads.get(&chapter.id) {
                        None => ReadState::Unread,
                        Some((page, _)) if is_finished(*page, chapter.number_of_pages) => ReadState::Finished,
                        Some((page, _)) => ReadState::Started(page + 1),
                    }),
                    title: chapter.title,
                })
                .collect(),
            volumes: volumes
                .into_iter()
                .map(|(title, start, end)| Volume {
                    title,
                    range: (unsigned(start), unsigned(end)),
                })
                .collect(),
            next,
            marks: self.holds(Permission::WriteChapterRead),
            reports: self.caller.allow_action(&self.features, Action::ReportIssue).is_ok(),
        }))
    }

    /// The chapters of the serie this one is in; `None` when there is no such chapter for the user.
    pub fn chapters_beside(&self, connection: &mut SqliteConnection, id: i64) -> QueryResult<Option<Chapters>> {
        let serie_id = find_chapter(connection, self.visibility(), self.specials, id)?.map(|chapter| chapter.serie_id);
        match serie_id {
            Some(serie_id) => self.chapters(connection, serie_id),
            None => Ok(None),
        }
    }

    /// The chapter to open; `None` when there is no such chapter for the user.
    pub fn chapter(&self, connection: &mut SqliteConnection, id: i64) -> QueryResult<Option<OpenChapter>> {
        if !self.holds(Permission::ReadChapters) {
            return Ok(None);
        }
        let Some(found) = find_chapter(connection, self.visibility(), self.specials, id)? else {
            return Ok(None);
        };
        let found = found.into_dto();
        let serie_title: String = series::table
            .find(found.serie_id)
            .select(series::title)
            .first(connection)?;
        let read = if self.holds(Permission::ReadChapterRead) {
            page_reached(connection, self.user_id(), id)?
        } else {
            None
        };
        let order: Vec<i64> = every_chapter::table
            .filter(every_chapter::serie_id.eq(found.serie_id))
            .filter(every_chapter::special.le(self.specials))
            .order((every_chapter::place, every_chapter::position))
            .select(every_chapter::id)
            .load(connection)?;
        let index = order.iter().position(|other| *other == id);
        let beside = |index: Option<usize>| index.and_then(|index| order.get(index)).copied();
        Ok(Some(OpenChapter {
            id,
            serie_id: found.serie_id,
            serie_title: self.holds(Permission::ReadSeries).then_some(serie_title),
            number: found.number,
            title: found.title,
            pages: found.number_of_pages,
            start: start_page(read, found.number_of_pages),
            previous: beside(index.and_then(|index| index.checked_sub(1))),
            next: beside(index.map(|index| index + 1)),
            report: self.holds(Permission::WriteChapterRead),
        }))
    }

    /// `count` chapters of the serie from the `first`, from 0, in the order they are read; none of a serie they may not see.
    pub fn listed_chapters(
        &self,
        connection: &mut SqliteConnection,
        serie_id: i64,
        first: i64,
        count: i64,
    ) -> QueryResult<Vec<Listed>> {
        if !self.holds(Permission::ReadChapters) {
            return Ok(Vec::new());
        }
        self.visible_chapters()
            .filter(every_chapter::serie_id.eq(serie_id))
            .order((every_chapter::place, every_chapter::position))
            .offset(first)
            .limit(count)
            .load(connection)
    }

    /// One chapter as [`listed_chapters`](Self::listed_chapters) lists it; `None` when there is no such chapter for the
    /// user.
    pub fn listed_chapter(&self, connection: &mut SqliteConnection, id: i64) -> QueryResult<Option<Listed>> {
        if !self.holds(Permission::ReadChapters) {
            return Ok(None);
        }
        self.visible_chapters()
            .filter(every_chapter::id.eq(id))
            .first(connection)
            .optional()
    }

    fn visible_chapters(&self) -> ListedQuery {
        every_chapter::table
            .filter(every_chapter::special.le(self.specials))
            .filter(every_chapter::serie_id.eq_any(visible_serie_ids(self.visibility())))
            .select((
                every_chapter::id,
                every_chapter::serie_id,
                every_chapter::place,
                every_chapter::special,
                every_chapter::title,
                every_chapter::number_of_pages,
                every_chapter::creation,
                every_chapter::last_modification,
            ))
            .into_boxed()
    }

    /// Every library, by name.
    pub fn libraries(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<Library>> {
        if !self.holds(Permission::ReadLibraries) {
            return Ok(Vec::new());
        }
        let found: Vec<(i64, String, DateTime<Utc>)> = visible_libraries(self.visibility())
            .select((libraries::id, libraries::name, libraries::creation))
            .order((sql::<Text>("name COLLATE NOCASE"), libraries::id))
            .load(connection)?;
        Ok(found
            .into_iter()
            .map(|(id, name, creation)| Library { id, name, creation })
            .collect())
    }

    /// The name of a library; `None` when there is no such library for the user.
    pub fn library(&self, connection: &mut SqliteConnection, id: i64) -> QueryResult<Option<String>> {
        if !self.holds(Permission::ReadLibraries) {
            return Ok(None);
        }
        visible_libraries(self.visibility())
            .filter(libraries::id.eq(id))
            .select(libraries::name)
            .first(connection)
            .optional()
    }

    /// The library of the serie, with its name.
    pub fn library_of(
        &self,
        connection: &mut SqliteConnection,
        serie: &SerieDto,
    ) -> QueryResult<Option<(i64, String)>> {
        let Some(id) = serie.library_id else { return Ok(None) };
        Ok(self.library(connection, id)?.map(|name| (id, name)))
    }

    /// The names of every tag, by name.
    pub fn tags(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadTags) {
            return Ok(Vec::new());
        }
        visible_tags(self.visibility())
            .select((tags::id, tags::name))
            .order((sql::<Text>("name COLLATE NOCASE"), tags::id))
            .load(connection)
    }

    /// Every tag, by name, with its series.
    pub fn listed_tags(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<ListedTag>> {
        if !self.holds(Permission::ReadTags) {
            return Ok(Vec::new());
        }
        let found: Vec<(i64, String, i32, Option<i64>)> = visible_tags(self.visibility())
            .select((tags::id, tags::name, tags::color_argb, tags::age_rating_id))
            .load(connection)?;
        let series: Option<HashMap<i64, i64>> = if self.holds(Permission::ReadSeries) {
            let counted: Vec<(i64, i64)> = serie_tags::table
                .filter(serie_tags::serie_id.eq_any(visible_serie_ids(self.visibility())))
                .group_by(serie_tags::tag_id)
                .select((serie_tags::tag_id, count_star()))
                .load(connection)?;
            Some(counted.into_iter().collect())
        } else {
            None
        };
        let ratings: HashMap<i64, String> = self.age_ratings(connection)?.into_iter().collect();
        let mut listed: Vec<ListedTag> = found
            .into_iter()
            .map(|(id, name, argb, rating)| ListedTag {
                series: series
                    .as_ref()
                    .map(|series| series.get(&id).map_or(0, |count| count.unsigned_abs())),
                age_rating: rating.and_then(|rating| ratings.get(&rating).cloned()),
                label: TagLabel::new(id, name, argb),
            })
            .collect();
        listed.sort_by_cached_key(|tag| (tag.label.name.to_lowercase(), tag.label.id));
        Ok(listed)
    }

    /// The names of the age ratings, lowest first.
    pub fn age_ratings(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadAgeRatings) {
            return Ok(Vec::new());
        }
        age_ratings::table
            .order((age_ratings::value, age_ratings::id))
            .select((age_ratings::id, age_ratings::name))
            .load(connection)
    }

    /// The value and name of each age rating up to the user's own, lowest first.
    pub fn age_rating_limits(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadAgeRatings) {
            return Ok(Vec::new());
        }
        let limit = match self.visibility() {
            Visibility::Everything => i64::MAX,
            Visibility::UpTo(limit) => limit,
        };
        age_ratings::table
            .filter(age_ratings::value.le(limit))
            .order((age_ratings::value, age_ratings::id))
            .select((age_ratings::value, age_ratings::name))
            .load(connection)
    }

    /// The persons of the series the user may see, once for each role they have in any, by role then name. Nobody is
    /// there for a hidden serie alone.
    pub fn credited(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<Credited>> {
        if !self.holds(Permission::ReadPersons) {
            return Ok(Vec::new());
        }
        let found: Vec<(i64, String, i64, String, String, String)> = serie_persons::table
            .inner_join(persons::table)
            .inner_join(person_roles::table)
            .filter(serie_persons::serie_id.eq_any(visible_serie_ids(self.visibility())))
            .select((
                person_roles::id,
                person_roles::name,
                persons::id,
                persons::first_name,
                persons::last_name,
                persons::pseudonym,
            ))
            .distinct()
            .load(connection)?;
        let mut credited: Vec<Credited> = found
            .into_iter()
            .map(|(role_id, role, person_id, first, last, pseudonym)| Credited {
                role_id,
                role,
                person_id,
                name: person_name(&first, &last, &pseudonym),
            })
            .collect();
        credited.sort_by_cached_key(|one| (one.role.to_lowercase(), one.name.to_lowercase(), one.person_id));
        Ok(credited)
    }

    /// The tags of each of these series, by name.
    pub fn tags_of(
        &self,
        connection: &mut SqliteConnection,
        series: &[SerieDto],
    ) -> QueryResult<HashMap<i64, Vec<TagLabel>>> {
        let ids: HashSet<i64> = series.iter().flat_map(|serie| serie.tag_ids.iter().copied()).collect();
        if ids.is_empty() || !self.holds(Permission::ReadTags) {
            return Ok(HashMap::new());
        }
        let mut found: Vec<(i64, String, i32)> = visible_tags(self.visibility())
            .filter(tags::id.eq_any(ids))
            .select((tags::id, tags::name, tags::color_argb))
            .load(connection)?;
        found.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
        let labels: Vec<TagLabel> = found
            .into_iter()
            .map(|(id, name, argb)| TagLabel::new(id, name, argb))
            .collect();
        Ok(series
            .iter()
            .map(|serie| {
                let own = labels.iter().filter(|label| serie.tag_ids.contains(&label.id));
                (serie.id, own.cloned().collect())
            })
            .collect())
    }

    /// The names of these persons.
    pub fn person_names(&self, connection: &mut SqliteConnection, ids: &[i64]) -> QueryResult<HashMap<i64, String>> {
        if ids.is_empty() || !self.holds(Permission::ReadPersons) {
            return Ok(HashMap::new());
        }
        let found: Vec<(i64, String, String, String)> = persons::table
            .filter(persons::id.eq_any(ids))
            .select((persons::id, persons::first_name, persons::last_name, persons::pseudonym))
            .load(connection)?;
        Ok(found
            .into_iter()
            .map(|(id, first, last, pseudonym)| (id, person_name(&first, &last, &pseudonym)))
            .collect())
    }

    /// The names of every person, credited or not, by name.
    pub fn persons(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadPersons) {
            return Ok(Vec::new());
        }
        let found: Vec<(i64, String, String, String)> = persons::table
            .select((persons::id, persons::first_name, persons::last_name, persons::pseudonym))
            .load(connection)?;
        let mut named: Vec<(i64, String)> = found
            .into_iter()
            .map(|(id, first, last, pseudonym)| (id, person_name(&first, &last, &pseudonym)))
            .collect();
        named.sort_by_cached_key(|(id, name)| (name.to_lowercase(), *id));
        Ok(named)
    }

    /// One person; `None` when there is no such person for the user. Without the series, none is named, nor a role.
    pub fn person(&self, connection: &mut SqliteConnection, id: i64) -> ApiResult<Option<Person>> {
        if !self.holds(Permission::ReadPersons) {
            return Ok(None);
        }
        let Some(person) = load_persons(connection, self.visibility(), Some(&[id]))?.pop() else {
            return Ok(None);
        };
        let mut credits: HashMap<i64, Vec<i64>> = HashMap::new();
        for credit in &person.series {
            credits.entry(credit.serie_id).or_default().push(credit.person_role_id);
        }
        let mut series: Vec<(Card, Vec<i64>)> = self
            .cards(connection, &person.serie_ids)?
            .into_iter()
            .map(|card| {
                let roles = credits.remove(&card.id).unwrap_or_default();
                (card, roles)
            })
            .collect();
        series.sort_by_cached_key(|(card, _)| (card.title.to_lowercase(), card.id));
        let held: HashSet<i64> = series.iter().flat_map(|(_, roles)| roles.iter().copied()).collect();
        let mut roles: Vec<(i64, String)> = person_roles::table
            .filter(person_roles::id.eq_any(held))
            .select((person_roles::id, person_roles::name))
            .load(connection)?;
        roles.sort_by_cached_key(|(id, name)| (name.to_lowercase(), *id));
        Ok(Some(Person {
            id,
            name: person_name(&person.first_name, &person.last_name, &person.pseudonym),
            description: person.description,
            roles,
            series,
        }))
    }

    /// Who made the serie, and as what.
    pub fn credits(&self, connection: &mut SqliteConnection, serie: &SerieDto) -> QueryResult<Vec<Credit>> {
        let ids: Vec<i64> = serie.persons.iter().map(|credit| credit.person_id).collect();
        let names = self.person_names(connection, &ids)?;
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let roles: HashMap<i64, String> = person_roles::table
            .select((person_roles::id, person_roles::name))
            .load::<(i64, String)>(connection)?
            .into_iter()
            .collect();
        Ok(serie
            .persons
            .iter()
            .filter_map(|credit| {
                Some(Credit {
                    person_id: credit.person_id,
                    name: names.get(&credit.person_id)?.clone(),
                    role: roles.get(&credit.person_role_id).cloned().unwrap_or_default(),
                })
            })
            .collect())
    }

    /// The figures of what the user read; `None` when they may not see them.
    pub fn stats(&self, connection: &mut SqliteConnection) -> ApiResult<Option<UserStatsDto>> {
        if !self.holds(Permission::ReadSelfStats) {
            return Ok(None);
        }
        self_stats_of(connection, self.user_id(), self.visibility(), self.specials).map(Some)
    }

    /// The user's categories in their order, each with the series they may see.
    pub fn categories(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<UserCategoryDto>> {
        if !self.holds(Permission::ReadMyCategories) {
            return Ok(Vec::new());
        }
        categories_of(connection, self.user_id(), self.visibility())
    }

    /// The user's categories in their order, when they may change what is in them.
    pub fn own_categories(&self, connection: &mut SqliteConnection) -> QueryResult<Option<Vec<UserCategoryDto>>> {
        if !(self.holds(Permission::ReadMyCategories) && self.holds(Permission::WriteMyCategories)) {
            return Ok(None);
        }
        self.categories(connection).map(Some)
    }

    /// The scale from the best, to give a rank from; none when they may not give one.
    pub fn ranks_to_give(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<RankDto>> {
        if !(self.holds(Permission::ReadRanks) && self.holds(Permission::SetMyRank)) {
            return Ok(Vec::new());
        }
        let mut ranks = scale(connection)?;
        ranks.reverse();
        Ok(ranks)
    }

    /// The series under the ranks the user gave them; none without `ReadSeries`, no rank without `ReadRanks`.
    pub fn tier_list(&self, connection: &mut SqliteConnection) -> QueryResult<TierList> {
        if !self.holds(Permission::ReadRanks) {
            return Ok(TierList::default());
        }
        let mut tiers: Vec<Tier> = scale(connection)?
            .into_iter()
            .rev()
            .map(|rank| Tier {
                id: rank.id,
                name: rank.name,
                series: Vec::new(),
            })
            .collect();
        let mut unranked = Vec::new();
        if self.holds(Permission::ReadSeries) {
            let given: HashMap<i64, i64> = my_ranks_of(connection, self.user_id(), self.visibility())?
                .into_iter()
                .map(|rank| (rank.serie_id, rank.rank_id))
                .collect();
            // Every serie at once: no more of each is read than shown.
            let titles: Vec<(i64, String)> = visible_series(self.visibility())
                .order((lowercase(series::title).asc(), series::id))
                .select((series::id, series::title))
                .load(connection)?;
            for (place, (id, title)) in titles.into_iter().enumerate() {
                let rank = given.get(&id);
                let tier = tiers.iter_mut().find(|tier| Some(&tier.id) == rank);
                tier.map_or(&mut unranked, |tier| &mut tier.series)
                    .push(Placed { id, title, place });
            }
        }
        Ok(TierList { tiers, unranked })
    }

    /// The rank the user gave the serie: its id and name.
    pub fn rank_of(&self, connection: &mut SqliteConnection, serie: &SerieDto) -> QueryResult<Option<(i64, String)>> {
        if !self.holds(Permission::ReadRanks) {
            return Ok(None);
        }
        user_ranks::table
            .inner_join(ranks::table)
            .filter(user_ranks::user_id.eq(self.user_id()))
            .filter(user_ranks::serie_id.eq(serie.id))
            .select((ranks::id, ranks::name))
            .first(connection)
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use diesel::connection::SimpleConnection;
    use manax_library::dto::feature::Feature;

    use super::*;
    use crate::auth::tokens::AccessToken;
    use crate::db::{Connection, Database};
    use crate::error::ApiError;
    use crate::schema::{chapters, reads};

    fn add_chapter(connection: &mut Connection, id: i64, serie: i64, number: i64, pages: i64) -> QueryResult<usize> {
        diesel::insert_into(chapters::table)
            .values((
                chapters::id.eq(id),
                chapters::serie_id.eq(serie),
                chapters::number.eq(number),
                chapters::number_of_pages.eq(pages),
                chapters::creation.eq(Utc::now()),
                chapters::last_modification.eq(Utc::now()),
                chapters::min_page_width.eq(0),
            ))
            .execute(connection)
    }

    /// User 1 reached the page, from 0.
    fn add_read(connection: &mut Connection, chapter: i64, page: i64) -> QueryResult<usize> {
        diesel::insert_into(reads::table)
            .values((
                reads::chapter_id.eq(chapter),
                reads::user_id.eq(1),
                reads::page.eq(page),
                reads::date.eq(Utc::now()),
            ))
            .execute(connection)
    }

    struct Fixture {
        db: Database,
        features: Arc<Features>,
        _folder: tempfile::TempDir,
    }

    impl Fixture {
        /// Every feature on. Serie 1 has all there is, and is related to 2; serie 3 is rated 18. User 1 finished the one
        /// chapter of serie 1, and serie 3 has a chapter of its own, 3.
        async fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let fixture = Self {
                db: Database::open(&folder.path().join("manax.db")).unwrap(),
                features: Arc::new(Features::load(folder.path()).unwrap()),
                _folder: folder,
            };
            fixture.set_features(true);
            fixture
                .run(|connection| {
                    connection.batch_execute(
                        "INSERT INTO users (id, username, password_hash, role, creation, age_rating_id)
                         VALUES (1, 'ann', '', 1, '2026-01-01 00:00:00', 1);
                         INSERT INTO age_ratings (id, name, value) VALUES (118, 'Up to 18', 118);
                         INSERT INTO save_points (id, path, creation) VALUES (1, '/save', '2026-01-01 00:00:00');
                         INSERT INTO libraries (id, name, creation) VALUES (1, 'Shelf', '2026-01-01 00:00:00');
                         INSERT INTO series
                            (id, save_point_id, library_id, age_rating_id, title, status, creation, last_modification)
                         VALUES (1, 1, 1, NULL, 'One', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
                                (2, 1, NULL, NULL, 'Two', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
                                (3, 1, NULL, 118, 'Three', 0, '2026-01-01 00:00:00', '2026-01-01 00:00:00');
                         INSERT INTO serie_relations (serie_id, related_serie_id, relation_type) VALUES (1, 2, 1);
                         INSERT INTO tags (id, name, color_argb) VALUES (1, 'fun', -1);
                         INSERT INTO serie_tags (serie_id, tag_id) VALUES (1, 1);
                         INSERT INTO persons (id, first_name, last_name, pseudonym, description)
                         VALUES (1, 'Ada', 'Lovelace', '', '');
                         INSERT INTO serie_persons (serie_id, person_id, person_role_id) VALUES (1, 1, 1);
                         INSERT INTO volumes (serie_id, start_index, end_index, title)
                         VALUES (1, 1, 2, 'Book'), (3, 1, 2, 'Hidden');
                         INSERT INTO user_ranks (user_id, serie_id, rank_id) VALUES (1, 1, 1);",
                    )?;
                    add_chapter(connection, 1, 1, 1, 1)?;
                    add_chapter(connection, 3, 3, 1, 1)?;
                    add_read(connection, 1, 0)?;
                    Ok(())
                })
                .await;
            fixture
        }

        fn set_features(&self, value: bool) {
            let all: Vec<Feature> = FeatureType::ALL
                .iter()
                .map(|key| Feature { key: *key, value })
                .collect();
            self.features.set(&all).unwrap();
        }

        async fn run<T: Send + 'static>(
            &self,
            work: impl FnOnce(&mut Connection) -> ApiResult<T> + Send + 'static,
        ) -> T {
            self.db.run::<T, ApiError, _>(work).await.unwrap()
        }

        /// What user 1 gets with these permissions.
        fn access(&self, permissions: &[Permission]) -> Access {
            Access {
                caller: Caller {
                    token: AccessToken {
                        user_id: 1,
                        session_id: 1,
                        username: "ann".to_owned(),
                        permissions: Arc::new(permissions.iter().copied().collect()),
                        expiry: Utc::now(),
                    },
                    visibility: Visibility::UpTo(12),
                },
                features: self.features.clone(),
                specials: self.features.specials(),
                listed_max: None,
            }
        }

        /// What a user of these permissions gets on the pages, by name.
        async fn shown(&self, permissions: &[Permission]) -> Vec<&'static str> {
            let access = self.access(permissions);
            // The serie as someone who reads everything has it: each loader stands for itself.
            let serie = self
                .run(|connection| {
                    let context = crate::visibility::ReadContext {
                        visibility: Visibility::Everything,
                        credits: true,
                        specials: true,
                    };
                    Ok(load_series(connection, &context, &[1])?.remove(0))
                })
                .await;
            self.run(move |connection| {
                let cards = access.cards(connection, &[3, 1])?;
                assert!(cards.iter().all(|card| card.id == 1), "3 is rated above the user");
                let listed = access.page(
                    connection,
                    Wanted {
                        count: 10,
                        ..Wanted::default()
                    },
                )?;
                assert!(!listed.ids.contains(&3));
                let serie_tags = access.tags_of(connection, std::slice::from_ref(&serie))?;
                let list = access.chapters(connection, 1)?;
                let list = list.as_ref();
                let open = access.chapter(connection, 1)?;
                let parts = [
                    ("series", !access.series(connection, &[1])?.is_empty()),
                    ("covers", !access.covers(connection, &[1])?.is_empty()),
                    ("cards", !cards.is_empty()),
                    ("progress", cards.iter().any(|card| card.finished)),
                    ("list", !listed.ids.is_empty()),
                    ("banners", access.banners()),
                    ("linked", !access.linked(connection, &serie)?.is_empty()),
                    ("libraries", !access.libraries(connection)?.is_empty()),
                    ("library", access.library_of(connection, &serie)?.is_some()),
                    ("tags", !access.tags(connection)?.is_empty()),
                    ("age ratings", !access.age_ratings(connection)?.is_empty()),
                    ("persons", !access.credited(connection)?.is_empty()),
                    ("serie tags", serie_tags.values().any(|tags| !tags.is_empty())),
                    ("credits", !access.credits(connection, &serie)?.is_empty()),
                    ("rank", access.rank_of(connection, &serie)?.is_some()),
                    ("chapters", list.is_some_and(|list| !list.chapters.is_empty())),
                    ("volumes", list.is_some_and(|list| !list.volumes.is_empty())),
                    (
                        "reads",
                        list.is_some_and(|list| list.chapters.iter().any(|chapter| chapter.state.is_some())),
                    ),
                    ("marks", list.is_some_and(|list| list.marks)),
                    ("issues", list.is_some_and(|list| list.reports)),
                    ("listed", !access.listed_chapters(connection, 1, 0, 10)?.is_empty()),
                    ("listed alone", access.listed_chapter(connection, 1)?.is_some()),
                    ("reader", open.is_some()),
                    (
                        "reader title",
                        open.as_ref().is_some_and(|open| open.serie_title.is_some()),
                    ),
                    ("reports", open.as_ref().is_some_and(|open| open.report)),
                ];
                Ok(parts.into_iter().filter(|part| part.1).map(|part| part.0).collect())
            })
            .await
        }
    }

    #[tokio::test]
    async fn each_part_needs_its_own_permission() {
        use Permission::*;
        let fixture = Fixture::new().await;
        let series = ["series", "covers", "cards", "list", "banners", "linked"];
        assert!(fixture.shown(&[]).await.is_empty());
        assert_eq!(fixture.shown(&[ReadSeries]).await, series);
        assert_eq!(fixture.shown(&[ReadLibraries]).await, ["libraries", "library"]);
        assert_eq!(fixture.shown(&[ReadTags]).await, ["tags", "serie tags"]);
        assert_eq!(fixture.shown(&[ReadAgeRatings]).await, ["age ratings"]);
        assert_eq!(fixture.shown(&[ReadPersons]).await, ["persons", "credits"]);
        assert_eq!(fixture.shown(&[ReadRanks]).await, ["rank"]);
        assert_eq!(
            fixture.shown(&[ReadChapters]).await,
            ["chapters", "listed", "listed alone", "reader"]
        );
        assert_eq!(
            fixture.shown(&[ReadChapters, ReadVolumes]).await,
            ["chapters", "volumes", "listed", "listed alone", "reader"]
        );
        assert_eq!(
            fixture.shown(&[ReadChapters, WriteChapterRead]).await,
            ["chapters", "marks", "listed", "listed alone", "reader", "reports"]
        );
        // The problems to pick from are listed with `ReadAllIssues`.
        assert_eq!(
            fixture.shown(&[ReadChapters, ReadAllIssues, WriteIssues]).await,
            ["chapters", "issues", "listed", "listed alone", "reader"]
        );
        assert_eq!(
            fixture.shown(&[ReadChapters, WriteIssues]).await,
            ["chapters", "listed", "listed alone", "reader"]
        );
        // Nothing of the chapters without the chapters.
        assert!(
            fixture
                .shown(&[ReadVolumes, ReadChapterRead, WriteChapterRead])
                .await
                .is_empty()
        );
        // Progress is told on the cards, which are series.
        assert_eq!(
            fixture.shown(&[ReadChapters, ReadChapterRead]).await,
            ["chapters", "reads", "listed", "listed alone", "reader"]
        );
        assert_eq!(fixture.shown(&[ReadSeries, ReadChapterRead]).await, series);
        let marked = fixture.shown(&[ReadSeries, ReadChapters, ReadChapterRead]).await;
        assert!(marked.contains(&"progress"));
    }

    #[tokio::test]
    async fn a_part_whose_feature_is_off_is_left_out_whatever_the_permissions() {
        let fixture = Fixture::new().await;
        assert_eq!(fixture.shown(Permission::ALL).await.len(), 25);
        fixture.set_features(false);
        let shown = fixture.shown(Permission::ALL).await;
        for off in [
            "banners",
            "linked",
            "age ratings",
            "persons",
            "credits",
            "rank",
            "volumes",
            "issues",
        ] {
            assert!(!shown.contains(&off), "{off}");
        }
        assert_eq!(shown.len(), 17);
    }

    #[tokio::test]
    async fn a_list_is_filtered_only_on_what_the_user_may_read() {
        use Permission::*;
        let fixture = Fixture::new().await;
        /// The kinds of filter left of one of each.
        fn kept(access: &Access) -> Vec<&'static str> {
            let mut search = Search {
                included_libraries: vec![1],
                excluded_tags: vec![1],
                excluded_persons: vec![1],
                included_age_ratings: vec![1],
                excluded_ranks: vec![1],
                ..Search::default()
            };
            let mut credits = RoleCredits {
                included: vec![(1, 1)],
                excluded: Vec::new(),
            };
            access.keep_allowed(&mut search, &mut credits);
            [
                ("libraries", search.included_libraries.is_empty()),
                ("tags", search.excluded_tags.is_empty()),
                ("persons", search.excluded_persons.is_empty()),
                ("roles", credits.included.is_empty()),
                ("age ratings", search.included_age_ratings.is_empty()),
                ("ranks", search.excluded_ranks.is_empty()),
                ("reads", search.included_read_statuses.is_empty()),
            ]
            .into_iter()
            .filter(|filter| !filter.1)
            .map(|filter| filter.0)
            .collect()
        }
        let of = |permissions: &[Permission]| kept(&fixture.access(permissions));
        assert!(of(&[ReadSeries]).is_empty());
        assert_eq!(of(&[ReadLibraries]), ["libraries"]);
        assert_eq!(of(&[ReadTags]), ["tags"]);
        assert_eq!(of(&[ReadPersons]), ["persons", "roles"]);
        assert_eq!(of(&[ReadAgeRatings]), ["age ratings"]);
        assert_eq!(of(&[ReadRanks]), ["ranks"]);
        assert!(of(&[ReadChapterRead]).is_empty() && of(&[ReadChapters]).is_empty());
        assert_eq!(of(&[ReadChapters, ReadChapterRead]), ["reads"]);
        fixture.set_features(false);
        assert_eq!(of(Permission::ALL), ["libraries", "tags", "reads"]);
    }

    #[tokio::test]
    async fn chapters_rated_above_the_user_are_not_there() {
        let fixture = Fixture::new().await;
        let access = fixture.access(Permission::ALL);
        fixture
            .run(move |connection| {
                let hidden = access.chapters(connection, 3)?.unwrap();
                assert!(hidden.chapters.is_empty() && hidden.volumes.is_empty() && hidden.next.is_none());
                assert!(access.chapters_beside(connection, 3)?.is_none());
                assert!(access.chapter(connection, 3)?.is_none());
                assert!(access.listed_chapters(connection, 3, 0, 10)?.is_empty());
                assert!(access.listed_chapter(connection, 3)?.is_none());
                assert!(access.chapter(connection, 99)?.is_none());
                assert_eq!(access.chapters_beside(connection, 1)?.unwrap().chapters.len(), 1);
                Ok(())
            })
            .await;
    }

    #[tokio::test]
    async fn chapters_tell_how_far_the_user_is_and_what_comes_next() {
        let fixture = Fixture::new().await;
        let access = fixture.access(Permission::ALL);
        fixture
            .run(move |connection| {
                // Chapter 1, of one page, is finished.
                let finished = access.chapters(connection, 1)?.unwrap();
                assert!(finished.next.is_none(), "nothing is left to read");

                add_chapter(connection, 11, 1, 3, 5)?;
                add_chapter(connection, 12, 1, 2, 5)?;
                add_read(connection, 12, 2)?;
                let list = access.chapters(connection, 1)?.unwrap();
                let states: Vec<_> = list
                    .chapters
                    .iter()
                    .map(|chapter| (chapter.number.unwrap(), chapter.state.unwrap()))
                    .collect();
                assert_eq!(
                    states,
                    [
                        (1, ReadState::Finished),
                        (2, ReadState::Started(3)),
                        (3, ReadState::Unread)
                    ]
                );
                let next = list.next.unwrap();
                assert_eq!((next.id, next.number, next.started), (12, Some(2), true));

                let place = |open: OpenChapter| (open.previous, open.start, open.next);
                assert_eq!(place(access.chapter(connection, 1)?.unwrap()), (None, 0, Some(12)));
                assert_eq!(place(access.chapter(connection, 12)?.unwrap()), (Some(1), 2, Some(11)));
                assert_eq!(place(access.chapter(connection, 11)?.unwrap()), (Some(12), 0, None));
                Ok(())
            })
            .await;
        // Where the user stopped is not told to who may not see their reads.
        let access = fixture.access(&[Permission::ReadChapters]);
        fixture
            .run(move |connection| {
                assert_eq!(access.chapter(connection, 12)?.unwrap().start, 0);
                assert!(access.chapters(connection, 1)?.unwrap().next.is_none());
                Ok(())
            })
            .await;
    }
}
