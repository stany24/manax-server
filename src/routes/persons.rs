//! Persons and person roles. Neither is age-rated: a reader gets
//! the credits of a person on the series they may see only. Deleting either removes its credits from every serie,
//! hidden ones included.

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use diesel::dsl::max;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::{PersonCreateDto, PersonDto, PersonUpdateDto};
use manax_library::dto::person_role::{PersonRoleCreateDto, PersonRoleDto, PersonRoleUpdateDto};
use manax_library::logging::LogName;
use manax_library::notification::Notification;

use crate::auth::Caller;
use crate::data_folder::{self, DataFile};
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::hub::Audience;
use crate::logging::sanitize;
use crate::schema::{person_roles, persons, serie_persons};
use crate::serie::{Person, load_persons};
use crate::state::AppState;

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
    description = "Every person, by id, with their series the caller may see.",
    responses((status = 200, body = Vec<PersonDto>)),
    security(("bearer" = [])),
)]
async fn list(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<PersonDto>>> {
    caller.allow(&state.features, Permission::ReadPersons)?;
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
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<PersonCreateDto>,
) -> ApiResult<Response> {
    caller.allow(&state.features, Permission::WritePersons)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonData));
    }
    let config = state.config.clone();
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<Person> {
                    let names = (
                        wanted.first_name.as_str(),
                        wanted.last_name.as_str(),
                        wanted.pseudonym.as_str(),
                    );
                    if names_taken(connection, names, None)? {
                        return Err(ApiError::conflict(ErrorCode::PersonAlreadyExists));
                    }
                    // A poster may be there for an id no person has: a restore brings back those set after its snapshot.
                    let last: Option<i64> = persons::table.select(max(persons::id)).first(connection)?;
                    let mut id = last.unwrap_or(0) + 1;
                    while DataFile::PersonPoster(id).path(&config.data_dir).exists() {
                        id += 1;
                    }
                    diesel::insert_into(persons::table)
                        .values((
                            persons::id.eq(id),
                            persons::first_name.eq(&wanted.first_name),
                            persons::last_name.eq(&wanted.last_name),
                            persons::pseudonym.eq(&wanted.pseudonym),
                            persons::description.eq(&wanted.description),
                        ))
                        .returning(Person::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::PersonAlreadyExists))
                })
            },
            async move |state, person| {
                let id = person.id;
                tracing::info!("{} created person {id} ({})", caller.log_name(), person.log_name());
                state.hub.notify(
                    Audience::Permission(Permission::ReadPersons),
                    Notification::PersonCreated(person.into_dto(Vec::new())),
                );
                (StatusCode::CREATED, Json(id)).into_response()
            },
        )
        .await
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
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<PersonUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WritePersons)?;
    state
        .change(
            move |connection| {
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
                        .map_err(ApiError::taken(ErrorCode::PersonAlreadyExists))
                })
            },
            async move |state, person| {
                tracing::info!("{} updated person {id} ({})", caller.log_name(), person.log_name());
                state.hub.person_updated(id);
                StatusCode::OK
            },
        )
        .await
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
    caller.allow(&state.features, Permission::DeletePersons)?;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let person = find(connection, id)?;
                    let series_ids = credited_series(connection, id)?;
                    diesel::delete(persons::table.find(id)).execute(connection)?;
                    Ok((person, series_ids))
                })
            },
            async move |state, (person, series_ids)| {
                // The person is gone whether its file follows or not: the failure is only logged.
                if remove_poster(&state, id).await.is_err() {
                    tracing::error!(person = id, "the poster of a deleted person is left behind");
                }
                tracing::info!("{} deleted person {id} ({})", caller.log_name(), person.log_name());
                state.hub.notify(
                    Audience::Permission(Permission::ReadPersons),
                    Notification::PersonDeleted(id),
                );
                // Their credits went from these series.
                state.hub.series_updated(series_ids);
                StatusCode::NO_CONTENT
            },
        )
        .await
}

/// Holds the poster first, so that an upload under way does not put it back.
async fn remove_poster(state: &AppState, id: i64) -> ApiResult<()> {
    let file = DataFile::PersonPoster(id);
    let poster = data_folder::open(state, file).await?;
    tokio::task::spawn_blocking(move || poster.remove().map_err(|error| data_folder::failed(file, error))).await?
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
    person_poster(state, caller, id, headers).await
}

pub(crate) async fn person_poster(state: AppState, caller: Caller, id: i64, headers: HeaderMap) -> ApiResult<Response> {
    caller.allow(&state.features, Permission::ReadPersons)?;
    state.db.run(move |connection| find(connection, id).map(|_| ())).await?;
    let path = DataFile::PersonPoster(id).path(&state.config.data_dir);
    match files::serve_image(&path, &headers).await {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(ApiError::not_found(ErrorCode::PersonHasNoPoster)),
        Err(error) => {
            tracing::error!(person = id, %error, "unreadable poster");
            Err(ApiError::internal())
        }
    }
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
    description = "Every person role, by id.",
    responses((status = 200, body = Vec<PersonRoleDto>)),
    security(("bearer" = [])),
)]
async fn list_roles(State(state): State<AppState>, caller: Caller) -> ApiResult<Json<Vec<PersonRoleDto>>> {
    caller.allow(&state.features, Permission::ReadPersons)?;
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
    responses((status = 201, body = i64)),
    security(("bearer" = [])),
)]
async fn create_role(
    State(state): State<AppState>,
    caller: Caller,
    Json(wanted): Json<PersonRoleCreateDto>,
) -> ApiResult<Response> {
    caller.allow(&state.features, Permission::WritePersonRoles)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonRoleData));
    }
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<PersonRole> {
                    if role_name_taken(connection, &wanted.name, None)? {
                        return Err(ApiError::conflict(ErrorCode::PersonRoleAlreadyExists));
                    }
                    diesel::insert_into(person_roles::table)
                        .values(person_roles::name.eq(&wanted.name))
                        .returning(PersonRole::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::PersonRoleAlreadyExists))
                })
            },
            async move |state, role| {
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
                (StatusCode::CREATED, Json(id)).into_response()
            },
        )
        .await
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
    responses((status = 200)),
    security(("bearer" = [])),
)]
async fn update_role(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<i64>,
    Json(wanted): Json<PersonRoleUpdateDto>,
) -> ApiResult<StatusCode> {
    caller.allow(&state.features, Permission::WritePersonRoles)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidPersonRoleData));
    }
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<PersonRole> {
                    find_role(connection, id)?;
                    if role_name_taken(connection, &wanted.name, Some(id))? {
                        return Err(ApiError::conflict(ErrorCode::PersonRoleAlreadyExists));
                    }
                    diesel::update(person_roles::table.find(id))
                        .set(person_roles::name.eq(&wanted.name))
                        .returning(PersonRole::as_returning())
                        .get_result(connection)
                        .map_err(ApiError::taken(ErrorCode::PersonRoleAlreadyExists))
                })
            },
            async move |state, role| {
                tracing::info!(
                    "{} renamed person role {id} ({})",
                    caller.log_name(),
                    LogName::person_role(id, sanitize(&role.name))
                );
                state.hub.notify(
                    Audience::Permission(Permission::ReadPersons),
                    Notification::PersonRoleUpdated(role.into_dto()),
                );
                StatusCode::OK
            },
        )
        .await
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
    caller.allow(&state.features, Permission::DeletePersonRoles)?;
    state
        .change(
            move |connection| {
                connection.immediate_transaction(|connection| -> ApiResult<_> {
                    let role = find_role(connection, id)?;
                    let credits: Vec<(i64, i64)> = serie_persons::table
                        .filter(serie_persons::person_role_id.eq(id))
                        .select((serie_persons::serie_id, serie_persons::person_id))
                        .load(connection)?;
                    diesel::delete(person_roles::table.find(id)).execute(connection)?;
                    Ok((role, credits))
                })
            },
            async move |state, (role, credits)| {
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
                StatusCode::NO_CONTENT
            },
        )
        .await
}
