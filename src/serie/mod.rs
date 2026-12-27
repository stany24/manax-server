//! The series and what hangs off them, as read and written by the routes, the push channel and the uploads.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use diesel::dsl::count_star;
use diesel::prelude::*;
use manax_library::dto::serie::{
    AlternativeTitleDto, SerieDto, SeriePersonDto, SerieRelationDto, SerieRelationType, Status,
};

use crate::schema::{alternative_titles, chapters, libraries, serie_relations, series, similar_series};
use crate::visibility::{ReadContext, Visibility, visible_libraries, visible_serie_ids, visible_series};

mod changed;
mod chapter;
pub(crate) mod content;
mod persons;
mod rating;
pub(crate) mod search;
mod tags;

pub use changed::{SerieChange, serie_changed};
pub(crate) use chapter::{Chapter, latest_chapters, latest_series};
pub(crate) use persons::{Person, load_persons, person_name, serie_person_pairs, store_serie_persons};
pub use rating::{SeriesToRate, refresh_series};
pub(crate) use tags::{Tag, load_tag, serie_tag_pairs, store_serie_tags};

/// Most ids a lookup takes at once, and the size of the `IN` lists of the rerating.
pub(crate) const MAX_LOOKUP: usize = 1000;

#[derive(Queryable, Selectable)]
#[diesel(table_name = series, check_for_backend(diesel::sqlite::Sqlite))]
struct Serie {
    id: i64,
    library_id: Option<i64>,
    age_rating_id: Option<i64>,
    is_age_rating_manual: bool,
    title: String,
    description: String,
    status: i32,
    creation: DateTime<Utc>,
    last_modification: DateTime<Utc>,
}

/// What hangs off a serie in its DTO.
#[derive(Default)]
struct Links {
    alternative_titles: Vec<AlternativeTitleDto>,
    relations: Vec<SerieRelationDto>,
    similar_serie_ids: Vec<i64>,
    tag_ids: Vec<i64>,
    persons: Vec<SeriePersonDto>,
}

impl Serie {
    fn into_dto(self, chapter_count: i64, links: Links) -> SerieDto {
        SerieDto {
            id: self.id,
            persons: links.persons,
            tag_ids: links.tag_ids,
            library_id: self.library_id,
            title: self.title,
            description: self.description,
            status: status_of(self.status),
            creation: self.creation,
            last_modification: self.last_modification,
            age_rating_id: self.age_rating_id,
            is_age_rating_manual: self.is_age_rating_manual,
            alternative_titles: links.alternative_titles,
            relations: links.relations,
            similar_serie_ids: links.similar_serie_ids,
            chapter_count: chapter_count as i32,
        }
    }
}

pub(crate) fn status_of(stored: i32) -> Status {
    match stored {
        1 => Status::Completed,
        2 => Status::Hiatus,
        3 => Status::Cancelled,
        _ => Status::Ongoing,
    }
}

pub(crate) fn relation_type_of(stored: i32) -> SerieRelationType {
    match stored {
        0 => SerieRelationType::Prequel,
        2 => SerieRelationType::SideStory,
        3 => SerieRelationType::MainStory,
        4 => SerieRelationType::SpinOff,
        _ => SerieRelationType::Sequel,
    }
}

/// The alternative titles, relations, similar series, tags and credits (only with the context's `credits`) of these
/// series, links to series and tags hidden from the caller left out.
fn load_links(
    connection: &mut SqliteConnection,
    context: &ReadContext,
    ids: &[i64],
) -> QueryResult<HashMap<i64, Links>> {
    let visibility = context.visibility;
    let mut links: HashMap<i64, Links> = HashMap::new();
    let titles: Vec<(i64, i64, String, String)> = alternative_titles::table
        .filter(alternative_titles::serie_id.eq_any(ids))
        .order(alternative_titles::id)
        .select((
            alternative_titles::serie_id,
            alternative_titles::id,
            alternative_titles::name,
            alternative_titles::language,
        ))
        .load(connection)?;
    for (serie_id, id, name, language) in titles {
        links
            .entry(serie_id)
            .or_default()
            .alternative_titles
            .push(AlternativeTitleDto { id, name, language });
    }
    let relations: Vec<(i64, i64, i32)> = serie_relations::table
        .filter(serie_relations::serie_id.eq_any(ids))
        .order((serie_relations::serie_id, serie_relations::related_serie_id))
        .select((
            serie_relations::serie_id,
            serie_relations::related_serie_id,
            serie_relations::relation_type,
        ))
        .load(connection)?;
    let visible = visible_among(connection, visibility, relations.iter().map(|(_, related, _)| *related))?;
    for (serie_id, related_serie_id, relation_type) in relations {
        if !visible.contains(&related_serie_id) {
            continue;
        }
        links.entry(serie_id).or_default().relations.push(SerieRelationDto {
            related_serie_id,
            relation_type: relation_type_of(relation_type),
        });
    }
    for (serie_id, similar_id) in similar_pairs(connection, visibility, ids)? {
        links.entry(serie_id).or_default().similar_serie_ids.push(similar_id);
    }
    for (serie_id, tag_id) in serie_tag_pairs(connection, visibility, ids)? {
        links.entry(serie_id).or_default().tag_ids.push(tag_id);
    }
    if context.credits {
        for (serie_id, credit) in serie_person_pairs(connection, ids)? {
            links.entry(serie_id).or_default().persons.push(credit);
        }
    }
    for serie in links.values_mut() {
        serie.similar_serie_ids.sort_unstable();
        serie.similar_serie_ids.dedup();
    }
    Ok(links)
}

/// `(serie, similar serie)` for these series, whichever way each pair is stored, hidden similar series left out.
pub(crate) fn similar_pairs(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<Vec<(i64, i64)>> {
    let mut pairs: Vec<(i64, i64)> = similar_series::table
        .filter(similar_series::serie_id.eq_any(ids))
        .select((similar_series::serie_id, similar_series::similar_serie_id))
        .load(connection)?;
    pairs.extend(
        similar_series::table
            .filter(similar_series::similar_serie_id.eq_any(ids))
            .select((similar_series::similar_serie_id, similar_series::serie_id))
            .load::<(i64, i64)>(connection)?,
    );
    let visible = visible_among(connection, visibility, pairs.iter().map(|(_, similar)| *similar))?;
    pairs.retain(|(_, similar)| visible.contains(similar));
    Ok(pairs)
}

/// The linked series the caller may see. Asked apart from the links: filtered on both ends at once, SQLite looks up
/// each serie asked with each visible one, which takes seconds on a large library.
fn visible_among(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    linked: impl Iterator<Item = i64>,
) -> QueryResult<HashSet<i64>> {
    let linked: HashSet<i64> = linked.collect();
    if linked.is_empty() {
        return Ok(linked);
    }
    let visible = visible_serie_ids(visibility)
        .filter(series::id.eq_any(linked))
        .load(connection)?;
    Ok(visible.into_iter().collect())
}

/// The visible series of these ids, with their chapter counts. Unknown and hidden ids are left out, and so are the
/// links to hidden series and tags, and a hidden library. Both the routes and the push channel send series as loaded
/// here: whatever else a serie names that is rated itself is to be cut here too.
pub(crate) fn load_series(
    connection: &mut SqliteConnection,
    context: &ReadContext,
    ids: &[i64],
) -> QueryResult<Vec<SerieDto>> {
    let found: Vec<Serie> = visible_series(context.visibility)
        .filter(series::id.eq_any(ids))
        .select(Serie::as_select())
        .load(connection)?;
    let counts: HashMap<i64, i64> = chapters::table
        .filter(chapters::serie_id.eq_any(found.iter().map(|serie| serie.id)))
        .group_by(chapters::serie_id)
        .select((chapters::serie_id, count_star()))
        .load::<(i64, i64)>(connection)?
        .into_iter()
        .collect();
    let found_ids: Vec<i64> = found.iter().map(|serie| serie.id).collect();
    let mut links = load_links(connection, context, &found_ids)?;
    let library_ids: HashSet<i64> = found.iter().filter_map(|serie| serie.library_id).collect();
    let libraries: HashSet<i64> = visible_libraries(context.visibility)
        .filter(libraries::id.eq_any(library_ids))
        .select(libraries::id)
        .load(connection)?
        .into_iter()
        .collect();
    Ok(found
        .into_iter()
        .map(|mut serie| {
            serie.library_id = serie.library_id.filter(|library| libraries.contains(library));
            let count = counts.get(&serie.id).copied().unwrap_or(0);
            let links = links.remove(&serie.id).unwrap_or_default();
            serie.into_dto(count, links)
        })
        .collect())
}

pub(crate) fn is_visible(connection: &mut SqliteConnection, visibility: Visibility, id: i64) -> QueryResult<bool> {
    let found: Option<i64> = visible_series(visibility)
        .filter(series::id.eq(id))
        .select(series::id)
        .first(connection)
        .optional()?;
    Ok(found.is_some())
}
