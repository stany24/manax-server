//! What the signed-in user gets of the data on a page. [`Access`] is the one place asking whether they may: each of its
//! loaders needs the permission and the feature its API route needs, keeps to the age rating, and gives nothing rather
//! than refuse, so that a page leaves the part out. A page asks for what it shows and checks nothing but
//! [`Access::require`], for what it is no page without.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use diesel::prelude::*;
use manax_library::dto::action::Action;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::read::{ContinueReadingDto, SerieProgressDto};
use manax_library::dto::serie::{SerieDto, SerieRelationType};

use super::WebError;
use crate::auth::Caller;
use crate::error::ApiResult;
use crate::features::Features;
use crate::routes::reads::{continue_reading_of, progress_of};
use crate::routes::serie_search::{self, Page, Wanted};
use crate::schema::{libraries, person_roles, persons, ranks, tags, user_ranks};
use crate::serie::{load_series, person_name};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_libraries, visible_tags};

#[derive(Clone)]
pub struct Access {
    caller: Caller,
    features: Arc<Features>,
}

/// A serie as a picture and its title.
pub struct Cover {
    pub id: i64,
    pub title: String,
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

pub struct Credit {
    pub person_id: i64,
    pub name: String,
    pub role: String,
}

/// A serie another one names.
pub struct Linked {
    pub cover: Cover,
    /// `None` for a similar serie.
    pub relation: Option<SerieRelationType>,
}

impl Access {
    pub fn of(caller: Caller, state: &AppState) -> Self {
        Self {
            caller,
            features: state.features.clone(),
        }
    }

    pub fn user_id(&self) -> i64 {
        self.caller.user_id()
    }

    pub fn visibility(&self) -> Visibility {
        self.caller.visibility
    }

    /// Whether the user holds the permission and its features are on.
    pub fn holds(&self, permission: Permission) -> bool {
        self.caller.allow(&self.features, permission).is_ok()
    }

    /// 403 without the permission, or with its features off.
    pub fn require(&self, permission: Permission) -> Result<(), WebError> {
        Ok(self.caller.allow(&self.features, permission)?)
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
        let context = self.caller.read_context(&self.features);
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
            progress_of(connection, self.visibility(), self.user_id(), Some(ids))?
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

    /// Whether the user may see how far they are, as `api/me/progress`.
    fn reads_progress(&self) -> bool {
        self.caller.allow_action(&self.features, Action::ReadProgress).is_ok()
    }

    /// A page of a list of series. Persons filter it only for who may see them.
    pub(crate) fn page(&self, connection: &mut SqliteConnection, mut wanted: Wanted) -> QueryResult<Page> {
        if !self.holds(Permission::ReadSeries) {
            return Ok(Page {
                ids: Vec::new(),
                total: 0,
            });
        }
        if !self.holds(Permission::ReadPersons) {
            wanted.search.included_persons.clear();
            wanted.search.excluded_persons.clear();
        }
        serie_search::page(connection, self.visibility(), self.user_id(), &wanted)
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
        let items = continue_reading_of(connection, self.visibility(), self.user_id(), count)?;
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

    /// The names of every library.
    pub fn libraries(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadLibraries) {
            return Ok(Vec::new());
        }
        visible_libraries(self.visibility())
            .select((libraries::id, libraries::name))
            .load(connection)
    }

    /// The library of the serie, with its name.
    pub fn library_of(
        &self,
        connection: &mut SqliteConnection,
        serie: &SerieDto,
    ) -> QueryResult<Option<(i64, String)>> {
        match serie.library_id {
            Some(library) if self.holds(Permission::ReadLibraries) => visible_libraries(self.visibility())
                .filter(libraries::id.eq(library))
                .select((libraries::id, libraries::name))
                .first(connection)
                .optional(),
            _ => Ok(None),
        }
    }

    /// The names of every tag.
    pub fn tags(&self, connection: &mut SqliteConnection) -> QueryResult<Vec<(i64, String)>> {
        if !self.holds(Permission::ReadTags) {
            return Ok(Vec::new());
        }
        visible_tags(self.visibility())
            .select((tags::id, tags::name))
            .load(connection)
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
            .map(|(id, name, argb)| TagLabel {
                id,
                name,
                color: format!("#{:06x}", argb.cast_unsigned() & 0x00ff_ffff),
            })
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

    /// The name of the rank the user gave the serie.
    pub fn rank_of(&self, connection: &mut SqliteConnection, serie: &SerieDto) -> QueryResult<Option<String>> {
        if !self.holds(Permission::ReadRanks) {
            return Ok(None);
        }
        user_ranks::table
            .inner_join(ranks::table)
            .filter(user_ranks::user_id.eq(self.user_id()))
            .filter(user_ranks::serie_id.eq(serie.id))
            .select(ranks::name)
            .first(connection)
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use diesel::connection::SimpleConnection;
    use manax_library::dto::feature::Feature;

    use super::*;
    use crate::auth::tokens::AccessToken;
    use crate::db::{Connection, Database};
    use crate::error::ApiError;
    use crate::schema::{chapters, reads};

    struct Fixture {
        db: Database,
        features: Arc<Features>,
        _folder: tempfile::TempDir,
    }

    impl Fixture {
        /// Every feature on. Serie 1 has all there is, and is related to 2; serie 3 is rated 18. User 1 finished the one
        /// chapter of serie 1.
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
                         INSERT INTO user_ranks (user_id, serie_id, rank_id) VALUES (1, 1, 1);",
                    )?;
                    diesel::insert_into(chapters::table)
                        .values((
                            chapters::id.eq(1),
                            chapters::serie_id.eq(1),
                            chapters::number.eq(1),
                            chapters::number_of_pages.eq(1),
                            chapters::creation.eq(Utc::now()),
                            chapters::last_modification.eq(Utc::now()),
                            chapters::min_page_width.eq(0),
                        ))
                        .execute(connection)?;
                    diesel::insert_into(reads::table)
                        .values((
                            reads::chapter_id.eq(1),
                            reads::user_id.eq(1),
                            reads::page.eq(0),
                            reads::date.eq(Utc::now()),
                        ))
                        .execute(connection)?;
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

        /// What a user of these permissions gets on the pages, by name.
        async fn shown(&self, permissions: &[Permission]) -> Vec<&'static str> {
            let access = Access {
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
            };
            // The serie as someone who reads everything has it: each loader stands for itself.
            let serie = self
                .run(|connection| {
                    let context = crate::visibility::ReadContext {
                        visibility: Visibility::Everything,
                        credits: true,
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
                    ("serie tags", serie_tags.values().any(|tags| !tags.is_empty())),
                    ("credits", !access.credits(connection, &serie)?.is_empty()),
                    ("rank", access.rank_of(connection, &serie)?.is_some()),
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
        assert_eq!(fixture.shown(&[ReadPersons]).await, ["credits"]);
        assert_eq!(fixture.shown(&[ReadRanks]).await, ["rank"]);
        // Progress is told on the cards, which are series.
        assert!(fixture.shown(&[ReadChapters, ReadChapterRead]).await.is_empty());
        assert_eq!(fixture.shown(&[ReadSeries, ReadChapterRead]).await, series);
        let marked = fixture.shown(&[ReadSeries, ReadChapters, ReadChapterRead]).await;
        assert!(marked.contains(&"progress"));
    }

    #[tokio::test]
    async fn a_part_whose_feature_is_off_is_left_out_whatever_the_permissions() {
        let fixture = Fixture::new().await;
        assert_eq!(fixture.shown(Permission::ALL).await.len(), 13);
        fixture.set_features(false);
        let shown = fixture.shown(Permission::ALL).await;
        for off in ["banners", "linked", "credits", "rank"] {
            assert!(!shown.contains(&off), "{off}");
        }
        assert_eq!(shown.len(), 9);
    }
}
