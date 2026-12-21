//! Persons as readers get them, and the credits of the series.

use std::collections::{BTreeMap, BTreeSet};

use diesel::prelude::*;
use manax_library::dto::person::{PersonDto, PersonSerieDto};
use manax_library::dto::serie::SeriePersonDto;
use manax_library::logging::LogName;

use crate::logging::sanitize;
use crate::schema::{person_roles, persons, serie_persons};
use crate::visibility::{Visibility, visible_serie_ids};

#[derive(Queryable, Selectable)]
#[diesel(table_name = persons, check_for_backend(diesel::sqlite::Sqlite))]
pub(crate) struct Person {
    pub(crate) id: i64,
    pub(crate) first_name: String,
    pub(crate) last_name: String,
    pub(crate) pseudonym: String,
    pub(crate) description: String,
}

impl Person {
    pub(crate) fn into_dto(self, credits: Vec<PersonSerieDto>) -> PersonDto {
        let serie_ids: BTreeSet<i64> = credits.iter().map(|credit| credit.serie_id).collect();
        PersonDto {
            id: self.id,
            first_name: self.first_name,
            last_name: self.last_name,
            pseudonym: self.pseudonym,
            description: self.description,
            serie_ids: serie_ids.into_iter().collect(),
            series: credits,
        }
    }

    pub(crate) fn log_name(&self) -> LogName {
        LogName::person(
            self.id,
            sanitize(&format!("{} {} ({})", self.first_name, self.last_name, self.pseudonym)),
        )
    }
}

/// A person as readers name them: the pseudonym, else the first and last names.
pub(crate) fn person_name(first: &str, last: &str, pseudonym: &str) -> String {
    if pseudonym.trim().is_empty() {
        format!("{first} {last}").trim().to_owned()
    } else {
        pseudonym.trim().to_owned()
    }
}

/// These persons (every one for `None`), with their credits on the series the caller may see.
pub(crate) fn load_persons(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: Option<&[i64]>,
) -> QueryResult<Vec<PersonDto>> {
    let mut query = persons::table
        .select(Person::as_select())
        .order(persons::id)
        .into_boxed();
    let mut credits = serie_persons::table
        .filter(serie_persons::serie_id.eq_any(visible_serie_ids(visibility)))
        .order((
            serie_persons::person_id,
            serie_persons::serie_id,
            serie_persons::person_role_id,
        ))
        .select((
            serie_persons::person_id,
            serie_persons::serie_id,
            serie_persons::person_role_id,
        ))
        .into_boxed();
    if let Some(ids) = ids {
        query = query.filter(persons::id.eq_any(ids.to_vec()));
        credits = credits.filter(serie_persons::person_id.eq_any(ids.to_vec()));
    }
    let found = query.load(connection)?;
    let mut by_person: BTreeMap<i64, Vec<PersonSerieDto>> = BTreeMap::new();
    for (person_id, serie_id, person_role_id) in credits.load::<(i64, i64, i64)>(connection)? {
        by_person.entry(person_id).or_default().push(PersonSerieDto {
            serie_id,
            person_role_id,
        });
    }
    Ok(found
        .into_iter()
        .map(|person| {
            let credits = by_person.remove(&person.id).unwrap_or_default();
            person.into_dto(credits)
        })
        .collect())
}

/// The credits of these series, as `(serie, credit)`. Persons are not rated, so none is left out.
pub(crate) fn serie_person_pairs(
    connection: &mut SqliteConnection,
    ids: &[i64],
) -> QueryResult<Vec<(i64, SeriePersonDto)>> {
    Ok(serie_persons::table
        .filter(serie_persons::serie_id.eq_any(ids))
        .order((
            serie_persons::serie_id,
            serie_persons::person_id,
            serie_persons::person_role_id,
        ))
        .select((
            serie_persons::serie_id,
            serie_persons::person_id,
            serie_persons::person_role_id,
        ))
        .load::<(i64, i64, i64)>(connection)?
        .into_iter()
        .map(|(serie_id, person_id, person_role_id)| {
            (
                serie_id,
                SeriePersonDto {
                    person_id,
                    person_role_id,
                },
            )
        })
        .collect())
}

/// Replaces the credits of the serie with those of `wanted` naming an existing person and role. Returns the persons
/// whose credits changed.
pub(crate) fn store_serie_persons(
    connection: &mut SqliteConnection,
    serie: i64,
    wanted: &[SeriePersonDto],
) -> QueryResult<Vec<i64>> {
    let previous: BTreeSet<(i64, i64)> = serie_person_pairs(connection, &[serie])?
        .into_iter()
        .map(|(_, credit)| (credit.person_id, credit.person_role_id))
        .collect();
    let known_persons: BTreeSet<i64> = persons::table
        .filter(persons::id.eq_any(wanted.iter().map(|credit| credit.person_id).collect::<Vec<_>>()))
        .select(persons::id)
        .load::<i64>(connection)?
        .into_iter()
        .collect();
    let known_roles: BTreeSet<i64> = person_roles::table
        .filter(person_roles::id.eq_any(wanted.iter().map(|credit| credit.person_role_id).collect::<Vec<_>>()))
        .select(person_roles::id)
        .load::<i64>(connection)?
        .into_iter()
        .collect();
    let wanted: BTreeSet<(i64, i64)> = wanted
        .iter()
        .filter(|credit| known_persons.contains(&credit.person_id) && known_roles.contains(&credit.person_role_id))
        .map(|credit| (credit.person_id, credit.person_role_id))
        .collect();
    diesel::delete(serie_persons::table.filter(serie_persons::serie_id.eq(serie))).execute(connection)?;
    let rows: Vec<_> = wanted
        .iter()
        .map(|(person, role)| {
            (
                serie_persons::serie_id.eq(serie),
                serie_persons::person_id.eq(*person),
                serie_persons::person_role_id.eq(*role),
            )
        })
        .collect();
    diesel::insert_into(serie_persons::table)
        .values(&rows)
        .execute(connection)?;
    let changed: BTreeSet<i64> = previous
        .symmetric_difference(&wanted)
        .map(|(person, _)| *person)
        .collect();
    Ok(changed.into_iter().collect())
}
