//! The automatic age rating of the series.

use std::collections::{BTreeMap, HashMap};

use diesel::prelude::*;

use super::MAX_LOOKUP;
use crate::schema::{age_ratings, libraries, serie_tags, series, tags};
use crate::visibility::{Visibility, visible_libraries, visible_series};

/// The series whose automatic rating [`refresh_series`] brings up to date.
pub enum SeriesToRate<'a> {
    Ids(&'a [i64]),
    InLibrary(i64),
    /// Those with the tag.
    Tagged(i64),
    /// Those with a library or a tag rated with it.
    RatedThrough(i64),
}

/// Brings the automatic age rating of the series up to date: the highest rating of their tags and library (the
/// library's on a tie). Covers the series, tags and libraries hidden from the caller, leaves those rated by hand alone,
/// and returns those whose rating changed.
pub fn refresh_series(connection: &mut SqliteConnection, which: SeriesToRate) -> QueryResult<Vec<i64>> {
    let query = visible_series(Visibility::Everything)
        .filter(series::is_age_rating_manual.eq(false))
        .select((series::id, series::age_rating_id, series::library_id));
    let query = match which {
        SeriesToRate::Ids(ids) => query.filter(series::id.eq_any(ids.to_vec())),
        SeriesToRate::InLibrary(library) => query.filter(series::library_id.eq(library)),
        SeriesToRate::Tagged(tag) => query.filter(
            series::id.eq_any(
                serie_tags::table
                    .filter(serie_tags::tag_id.eq(tag))
                    .select(serie_tags::serie_id),
            ),
        ),
        SeriesToRate::RatedThrough(rating) => query.filter(
            series::library_id
                .eq_any(
                    visible_libraries(Visibility::Everything)
                        .filter(libraries::age_rating_id.eq(rating))
                        .select(libraries::id.nullable()),
                )
                .assume_not_null()
                .or(series::id.eq_any(
                    serie_tags::table
                        .inner_join(tags::table)
                        .filter(tags::age_rating_id.eq(rating))
                        .select(serie_tags::serie_id),
                )),
        ),
    };
    let rated: Vec<(i64, Option<i64>, Option<i64>)> = query.load(connection)?;
    let values: HashMap<i64, i64> = age_ratings::table
        .select((age_ratings::id, age_ratings::value))
        .load::<(i64, i64)>(connection)?
        .into_iter()
        .collect();
    let mut library_ids: Vec<i64> = rated.iter().filter_map(|(_, _, library)| *library).collect();
    library_ids.sort_unstable();
    library_ids.dedup();
    let mut library_ratings = HashMap::new();
    for chunk in library_ids.chunks(MAX_LOOKUP) {
        let loaded: Vec<(i64, Option<i64>)> = visible_libraries(Visibility::Everything)
            .filter(libraries::id.eq_any(chunk.to_vec()))
            .select((libraries::id, libraries::age_rating_id))
            .load(connection)?;
        library_ratings.extend(loaded);
    }
    // The highest rating of the tags of each serie.
    let serie_ids: Vec<i64> = rated.iter().map(|(id, _, _)| *id).collect();
    let mut tag_ratings: HashMap<i64, i64> = HashMap::new();
    for chunk in serie_ids.chunks(MAX_LOOKUP) {
        let loaded: Vec<(i64, Option<i64>)> = serie_tags::table
            .inner_join(tags::table)
            .filter(serie_tags::serie_id.eq_any(chunk.to_vec()))
            .filter(tags::age_rating_id.is_not_null())
            .select((serie_tags::serie_id, tags::age_rating_id))
            .load(connection)?;
        for (serie, rating) in loaded {
            let Some(rating) = rating.filter(|rating| values.contains_key(rating)) else {
                continue;
            };
            let best = tag_ratings.entry(serie).or_insert(rating);
            if values[&rating] > values[best] {
                *best = rating;
            }
        }
    }

    // The series to change, by their new rating.
    let mut changes: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
    for (id, current, library) in rated {
        let library = library.and_then(|library| library_ratings.get(&library).copied().flatten());
        let computed = highest(&values, tag_ratings.get(&id).copied(), library);
        if computed != current {
            changes.entry(computed).or_default().push(id);
        }
    }
    let mut changed = Vec::new();
    for (rating, ids) in changes {
        for chunk in ids.chunks(MAX_LOOKUP) {
            diesel::update(series::table.filter(series::id.eq_any(chunk.to_vec())))
                .set(series::age_rating_id.eq(rating))
                .execute(connection)?;
        }
        changed.extend(ids);
    }
    changed.sort_unstable();
    Ok(changed)
}

/// The higher of the two ratings by value, the library's on a tie.
fn highest(values: &HashMap<i64, i64>, tag: Option<i64>, library: Option<i64>) -> Option<i64> {
    match (tag, library) {
        (Some(tag), Some(library)) => {
            let value = |rating| values.get(&rating).copied().unwrap_or(i64::MIN);
            Some(if value(tag) > value(library) { tag } else { library })
        }
        (tag, library) => tag.or(library),
    }
}
