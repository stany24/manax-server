//! Persons and person roles. Neither is age-rated: a reader gets
//! the credits of a person on the series they may see only. Deleting either removes its credits from every serie,
//! hidden ones included.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path as FilePath, PathBuf};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use diesel::prelude::*;
use diesel::result::{DatabaseErrorKind, Error as DieselError};
use manax_library::ErrorCode;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::{PersonCreateDto, PersonDto, PersonSerieDto, PersonUpdateDto};
use manax_library::dto::person_role::{PersonRoleCreateDto, PersonRoleDto, PersonRoleUpdateDto};
use manax_library::dto::serie::SeriePersonDto;
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::hub::Audience;
use crate::logging::sanitize;
use crate::schema::{person_roles, persons, serie_persons};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/persons", get(list).post(create))
        .route("/api/persons/{id}", axum::routing::put(update).delete(delete))
        .route("/api/persons/{id}/poster", get(poster))
        .route("/api/person-roles", get(list_roles).post(create_role))
        .route(
            "/api/person-roles/{id}",
            axum::routing::put(update_role).delete(delete_role),
        )
}

/// Where the picture of a person is kept: `{data dir}/persons/{id}`.
pub(crate) fn poster_path(data_dir: &FilePath, id: i64) -> PathBuf {
    data_dir.join("persons").join(id.to_string())
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = persons, check_for_backend(diesel::sqlite::Sqlite))]
struct Person {
    id: i64,
    first_name: String,
    last_name: String,
    pseudonym: String,
    description: String,
}

impl Person {
    fn into_dto(self, credits: Vec<PersonSerieDto>) -> PersonDto {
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

    fn log_name(&self) -> LogName {
        LogName::person(
            self.id,
            sanitize(&format!("{} {} ({})", self.first_name, self.last_name, self.pseudonym)),
        )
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

fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<Person> {
    persons::table
        .find(id)
        .select(Person::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::PersonDoesNotExist))
}

/// Whether a person other than `except` has the same names and pseudonym.
fn names_taken(
    connection: &mut SqliteConnection,
    (first_name, last_name, pseudonym): (&str, &str, &str),
    except: Option<i64>,
) -> QueryResult<bool> {
    let mut query = persons::table
        .filter(persons::first_name.eq(first_name))
        .filter(persons::last_name.eq(last_name))
        .filter(persons::pseudonym.eq(pseudonym))
        .into_boxed();
    if let Some(id) = except {
        query = query.filter(persons::id.ne(id));
    }
    diesel::select(diesel::dsl::exists(query)).get_result(connection)
}

/// A name taken in the meantime, past the check.
fn duplicate(code: ErrorCode) -> impl Fn(DieselError) -> ApiError {
    move |error| match error {
        DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, _) => ApiError::conflict(code),
        error => error.into(),
    }
}

/// The series credited to the person, hidden ones included.
fn credited_series(connection: &mut SqliteConnection, person: i64) -> QueryResult<Vec<i64>> {
    serie_persons::table
        .filter(serie_persons::person_id.eq(person))
        .select(serie_persons::serie_id)
        .distinct()
        .order(serie_persons::serie_id)
        .load(connection)
}

#[utoipa::path(
    get,
    path = "/api/persons",
    operation_id = "persons_list",
    tag = "persons",
    description = "list",
    responses((status = 200, body = Vec<PersonDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<PersonDto>>> {
    caller.require(Permission::ReadPersons)?;
    state.features.require(FeatureType::Persons)?;
    let visibility = caller.visibility;
    let persons = state
        .db
        .run(move |connection| load_persons(connection, visibility, None).map_err(ApiError::from))
        .await?;
    Ok(Json(persons))
}

/// Returns the id of the new person. 400 when the names and pseudonym are all blank, 409 when another person has the
/// same three.
#[utoipa::path(
    post,
    path = "/api/persons",
    operation_id = "persons_create",
    tag = "persons",
    description = "Returns the id of the new person. 400 when the names and pseudonym are all blank, 409 when another person has the same three.",
    request_body = PersonCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<PersonCreateDto>,
) -> ApiResult<Response> {
    caller.require(Permission::WritePersons)?;
    state.features.require(FeatureType::Persons)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonData));
    }
    let person = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<Person> {
                let names = (
                    wanted.first_name.as_str(),
                    wanted.last_name.as_str(),
                    wanted.pseudonym.as_str(),
                );
                if names_taken(connection, names, None)? {
                    return Err(ApiError::conflict(ErrorCode::PersonAlreadyExists));
                }
                diesel::insert_into(persons::table)
                    .values((
                        persons::first_name.eq(&wanted.first_name),
                        persons::last_name.eq(&wanted.last_name),
                        persons::pseudonym.eq(&wanted.pseudonym),
                        persons::description.eq(&wanted.description),
                    ))
                    .returning(Person::as_returning())
                    .get_result(connection)
                    .map_err(duplicate(ErrorCode::PersonAlreadyExists))
            })
        })
        .await?;
    let id = person.id;
    tracing::info!("{} created person {id} ({})", caller.log_name(), person.log_name());
    state.hub.notify(
        Audience::Permission(Permission::ReadPersons),
        Notification::PersonCreated(person.into_dto(Vec::new())),
    );
    Ok((StatusCode::CREATED, Json(id)).into_response())
}

/// 400 when the names and pseudonym are all blank, 409 when another person has the same three.
#[utoipa::path(
    put,
    path = "/api/persons/{id}",
    operation_id = "persons_update",
    tag = "persons",
    description = "400 when the names and pseudonym are all blank, 409 when another person has the same three.",
    params(("id" = i64, Path)),
    request_body = PersonUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<PersonUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WritePersons)?;
    state.features.require(FeatureType::Persons)?;
    let person = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<Person> {
                find(connection, id)?;
                if !wanted.is_valid() {
                    return Err(ApiError::bad_request(ErrorCode::InvalidPersonData));
                }
                let names = (
                    wanted.first_name.as_str(),
                    wanted.last_name.as_str(),
                    wanted.pseudonym.as_str(),
                );
                if names_taken(connection, names, Some(id))? {
                    return Err(ApiError::conflict(ErrorCode::PersonAlreadyExists));
                }
                diesel::update(persons::table.find(id))
                    .set((
                        persons::first_name.eq(&wanted.first_name),
                        persons::last_name.eq(&wanted.last_name),
                        persons::pseudonym.eq(&wanted.pseudonym),
                        persons::description.eq(&wanted.description),
                    ))
                    .returning(Person::as_returning())
                    .get_result(connection)
                    .map_err(duplicate(ErrorCode::PersonAlreadyExists))
            })
        })
        .await?;
    tracing::info!("{} updated person {id} ({})", caller.log_name(), person.log_name());
    state.hub.person_updated(id);
    Ok(StatusCode::OK)
}

/// With their poster; their credits go from every serie.
#[utoipa::path(
    delete,
    path = "/api/persons/{id}",
    operation_id = "persons_delete",
    tag = "persons",
    description = "With their poster; their credits go from every serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeletePersons)?;
    state.features.require(FeatureType::Persons)?;
    let (person, series_ids) = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<_> {
                let person = find(connection, id)?;
                let series_ids = credited_series(connection, id)?;
                diesel::delete(persons::table.find(id)).execute(connection)?;
                Ok((person, series_ids))
            })
        })
        .await?;
    let poster = poster_path(&state.config.data_dir, id);
    // So that a conversion under way does not put it back.
    let _held = state.person_posters.acquire(id).await;
    match tokio::fs::remove_file(&poster).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::error!(
            person = id,
            %error,
            "deleting {} failed",
            LogName::path(poster.to_string_lossy())
        ),
    }
    tracing::info!("{} deleted person {id} ({})", caller.log_name(), person.log_name());
    state.hub.notify(
        Audience::Permission(Permission::ReadPersons),
        Notification::PersonDeleted(id),
    );
    // Their credits went from these series.
    state.hub.series_updated(series_ids);
    Ok(StatusCode::NO_CONTENT)
}

/// Revalidated by ETag. 404 `PersonHasNoPoster` when none was set.
#[utoipa::path(
    get,
    path = "/api/persons/{id}/poster",
    operation_id = "persons_poster",
    tag = "persons",
    description = "Revalidated by ETag. 404 `PersonHasNoPoster` when none was set.",
    params(("id" = i64, Path)),
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn poster(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    caller.require(Permission::ReadPersons)?;
    state.features.require(FeatureType::Persons)?;
    state.db.run(move |connection| find(connection, id).map(|_| ())).await?;
    let path = poster_path(&state.config.data_dir, id);
    match files::serve_image(&path, &headers).await {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(ApiError::not_found(ErrorCode::PersonHasNoPoster)),
        Err(error) => {
            tracing::error!(person = id, %error, "unreadable poster");
            Err(ApiError::internal())
        }
    }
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

#[derive(Queryable, Selectable)]
#[diesel(table_name = person_roles, check_for_backend(diesel::sqlite::Sqlite))]
struct PersonRole {
    id: i64,
    name: String,
}

impl PersonRole {
    fn into_dto(self) -> PersonRoleDto {
        PersonRoleDto {
            id: self.id,
            name: self.name,
        }
    }
}

/// Whether a person role other than `except` has the name.
fn role_name_taken(connection: &mut SqliteConnection, name: &str, except: Option<i64>) -> QueryResult<bool> {
    let mut query = person_roles::table.filter(person_roles::name.eq(name)).into_boxed();
    if let Some(id) = except {
        query = query.filter(person_roles::id.ne(id));
    }
    diesel::select(diesel::dsl::exists(query)).get_result(connection)
}

fn find_role(connection: &mut SqliteConnection, id: i64) -> ApiResult<PersonRole> {
    person_roles::table
        .find(id)
        .select(PersonRole::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::PersonRoleDoesNotExist))
}

#[utoipa::path(
    get,
    path = "/api/person-roles",
    operation_id = "persons_list_roles",
    tag = "persons",
    description = "list_roles",
    responses((status = 200, body = Vec<PersonRoleDto>)),
    security(("bearer" = [])),
)]
async fn list_roles(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<PersonRoleDto>>> {
    caller.require(Permission::ReadPersons)?;
    state.features.require(FeatureType::Persons)?;
    let roles: Vec<PersonRole> = state
        .db
        .run(|connection| -> ApiResult<_> {
            Ok(person_roles::table
                .select(PersonRole::as_select())
                .order(person_roles::id)
                .load(connection)?)
        })
        .await?;
    Ok(Json(roles.into_iter().map(PersonRole::into_dto).collect()))
}

/// Returns the id of the new person role. 400 for a blank name, 409 when another person role has it.
#[utoipa::path(
    post,
    path = "/api/person-roles",
    operation_id = "persons_create_role",
    tag = "persons",
    description = "Returns the id of the new person role. 400 for a blank name, 409 when another person role has it.",
    request_body = PersonRoleCreateDto,
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn create_role(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<PersonRoleCreateDto>,
) -> ApiResult<Response> {
    caller.require(Permission::WritePersonRoles)?;
    state.features.require(FeatureType::Persons)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonRoleData));
    }
    let role = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<PersonRole> {
                if role_name_taken(connection, &wanted.name, None)? {
                    return Err(ApiError::conflict(ErrorCode::PersonRoleAlreadyExists));
                }
                diesel::insert_into(person_roles::table)
                    .values(person_roles::name.eq(&wanted.name))
                    .returning(PersonRole::as_returning())
                    .get_result(connection)
                    .map_err(duplicate(ErrorCode::PersonRoleAlreadyExists))
            })
        })
        .await?;
    let id = role.id;
    tracing::info!(
        "{} created person role {id} ({})",
        caller.log_name(),
        LogName::person_role(id, sanitize(&role.name))
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadPersons),
        Notification::PersonRoleCreated(role.into_dto()),
    );
    Ok((StatusCode::CREATED, Json(id)).into_response())
}

/// Renames it. 400 for a blank name, 409 when another person role has it.
#[utoipa::path(
    put,
    path = "/api/person-roles/{id}",
    operation_id = "persons_update_role",
    tag = "persons",
    description = "Renames it. 400 for a blank name, 409 when another person role has it.",
    params(("id" = i64, Path)),
    request_body = PersonRoleUpdateDto,
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn update_role(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<PersonRoleUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.require(Permission::WritePersonRoles)?;
    state.features.require(FeatureType::Persons)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonRoleData));
    }
    let role = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<PersonRole> {
                find_role(connection, id)?;
                if role_name_taken(connection, &wanted.name, Some(id))? {
                    return Err(ApiError::conflict(ErrorCode::PersonRoleAlreadyExists));
                }
                diesel::update(person_roles::table.find(id))
                    .set(person_roles::name.eq(&wanted.name))
                    .returning(PersonRole::as_returning())
                    .get_result(connection)
                    .map_err(duplicate(ErrorCode::PersonRoleAlreadyExists))
            })
        })
        .await?;
    tracing::info!(
        "{} renamed person role {id} ({})",
        caller.log_name(),
        LogName::person_role(id, sanitize(&role.name))
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadPersons),
        Notification::PersonRoleUpdated(role.into_dto()),
    );
    Ok(StatusCode::OK)
}

/// The credits given in it go from every serie.
#[utoipa::path(
    delete,
    path = "/api/person-roles/{id}",
    operation_id = "persons_delete_role",
    tag = "persons",
    description = "The credits given in it go from every serie.",
    params(("id" = i64, Path)),
    responses((status = 204)),
    security(("bearer" = [])),
)]
async fn delete_role(State(state): State<AppState>, caller: Caller, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    caller.require(Permission::DeletePersonRoles)?;
    state.features.require(FeatureType::Persons)?;
    let (role, credits) = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<_> {
                let role = find_role(connection, id)?;
                let credits: Vec<(i64, i64)> = serie_persons::table
                    .filter(serie_persons::person_role_id.eq(id))
                    .select((serie_persons::serie_id, serie_persons::person_id))
                    .load(connection)?;
                diesel::delete(person_roles::table.find(id)).execute(connection)?;
                Ok((role, credits))
            })
        })
        .await?;
    tracing::info!(
        "{} deleted person role {id} ({})",
        caller.log_name(),
        LogName::person_role(id, sanitize(&role.name))
    );
    state.hub.notify(
        Audience::Permission(Permission::ReadPersons),
        Notification::PersonRoleDeleted(id),
    );
    // The series and persons that had credits in it lost them.
    let series_ids: BTreeSet<i64> = credits.iter().map(|(serie, _)| *serie).collect();
    let person_ids: BTreeSet<i64> = credits.iter().map(|(_, person)| *person).collect();
    state.hub.series_updated(series_ids.into_iter().collect());
    for person in person_ids {
        state.hub.person_updated(person);
    }
    Ok(StatusCode::NO_CONTENT)
}
