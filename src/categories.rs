//! The categories a user sorts series in: the rules, for the API and the web UI alike. Each user has their own and never
//! sees those of another: someone else's is a category that does not exist. Names are unique among the categories of a
//! user. A change asks for the caller and checks their permission; what is only read asks for the user. No event is sent.

use std::collections::HashSet;

use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, MAX_BATCH_SERIES, SeriesCategoriesDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::user_category::{UserCategoryCreateDto, UserCategoryDto, UserCategoryUpdateDto};

use crate::auth::Caller;
use crate::batch;
use crate::error::{ApiError, ApiResult};
use crate::schema::{user_categories, user_category_series};
use crate::serie::is_visible;
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

/// The category of the user, or 404.
fn find(connection: &mut SqliteConnection, user_id: i64, id: i64) -> ApiResult<()> {
    let found = diesel::select(diesel::dsl::exists(
        user_categories::table
            .filter(user_categories::id.eq(id))
            .filter(user_categories::user_id.eq(user_id)),
    ))
    .get_result::<bool>(connection)?;
    if found {
        Ok(())
    } else {
        Err(ApiError::not_found(ErrorCode::UserCategoryDoesNotExist))
    }
}

/// The user's categories in their order, each with its series in the order they were added, the ones `visibility`
/// hides left out. Asks no permission.
pub(crate) fn categories_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
) -> QueryResult<Vec<UserCategoryDto>> {
    let categories: Vec<(i64, String, i32)> = user_categories::table
        .filter(user_categories::user_id.eq(user_id))
        .order((user_categories::order, user_categories::id))
        .select((user_categories::id, user_categories::name, user_categories::order))
        .load(connection)?;
    let ids: Vec<i64> = categories.iter().map(|category| category.0).collect();
    let entries: Vec<(i64, i64)> = user_category_series::table
        .filter(user_category_series::user_category_id.eq_any(ids))
        .filter(user_category_series::serie_id.eq_any(visible_serie_ids(visibility)))
        .order((user_category_series::added, user_category_series::serie_id))
        .select((user_category_series::user_category_id, user_category_series::serie_id))
        .load(connection)?;
    Ok(categories
        .into_iter()
        .map(|(id, name, order)| UserCategoryDto {
            id,
            name,
            order,
            serie_ids: entries
                .iter()
                .filter(|entry| entry.0 == id)
                .map(|entry| entry.1)
                .collect(),
        })
        .collect())
}

/// Creates a category of the caller after their others and returns its id. 400 for a blank or too long name, 409 when
/// taken.
pub(crate) async fn create(state: &AppState, caller: &Caller, wanted: UserCategoryCreateDto) -> ApiResult<i64> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    if !wanted.is_valid() {
        return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
    }
    let user_id = caller.user_id();
    let name = wanted.name.trim().to_owned();
    let id = state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<i64> {
                let last: Option<i32> = user_categories::table
                    .filter(user_categories::user_id.eq(user_id))
                    .select(diesel::dsl::max(user_categories::order))
                    .first(connection)?;
                diesel::insert_into(user_categories::table)
                    .values((
                        user_categories::user_id.eq(user_id),
                        user_categories::name.eq(&name),
                        user_categories::order.eq(last.map_or(0, |last| last + 1)),
                    ))
                    .returning(user_categories::id)
                    .get_result(connection)
                    .map_err(ApiError::taken(ErrorCode::UserCategoryAlreadyExists))
            })
        })
        .await?;
    tracing::info!("{} created category {id}", caller.log_name());
    Ok(id)
}

/// 404 for a category that is not the caller's, 400 for a blank or too long name, 409 when taken.
pub(crate) async fn rename(state: &AppState, caller: &Caller, id: i64, wanted: UserCategoryUpdateDto) -> ApiResult<()> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                if !wanted.is_valid() {
                    return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
                }
                diesel::update(user_categories::table.find(id))
                    .set(user_categories::name.eq(wanted.name.trim()))
                    .execute(connection)
                    .map_err(ApiError::taken(ErrorCode::UserCategoryAlreadyExists))?;
                Ok(())
            })
        })
        .await?;
    tracing::info!("{} renamed category {id}", caller.log_name());
    Ok(())
}

/// The series stay where they are: only their place in the category goes, hidden ones too.
pub(crate) async fn delete(state: &AppState, caller: &Caller, id: i64) -> ApiResult<()> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    let deleted = state
        .db
        .run(move |connection| -> ApiResult<usize> {
            Ok(diesel::delete(
                user_categories::table
                    .filter(user_categories::id.eq(id))
                    .filter(user_categories::user_id.eq(user_id)),
            )
            .execute(connection)?)
        })
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found(ErrorCode::UserCategoryDoesNotExist));
    }
    tracing::info!("{} deleted category {id}", caller.log_name());
    Ok(())
}

/// Takes the ids of all the caller's categories, each once, in their new order. 400 for any other list.
pub(crate) async fn order(state: &AppState, caller: &Caller, ids: Vec<i64>) -> ApiResult<()> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let user_id = caller.user_id();
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                let stored: HashSet<i64> = user_categories::table
                    .filter(user_categories::user_id.eq(user_id))
                    .select(user_categories::id)
                    .load::<i64>(connection)?
                    .into_iter()
                    .collect();
                // A list missing one would leave it with an order clashing with another.
                if ids.len() != stored.len() || ids.iter().copied().collect::<HashSet<_>>() != stored {
                    return Err(ApiError::bad_request(ErrorCode::InvalidUserCategoryData));
                }
                for (place, id) in ids.iter().enumerate() {
                    diesel::update(user_categories::table.find(id))
                        .set(user_categories::order.eq(i32::try_from(place).unwrap_or(i32::MAX)))
                        .execute(connection)?;
                }
                Ok(())
            })
        })
        .await?;
    Ok(())
}

/// Puts the series in the categories; does nothing for one in it already.
fn add(connection: &mut SqliteConnection, categories: &[i64], series: &[i64]) -> QueryResult<()> {
    let now = Utc::now();
    for &category in categories {
        for &serie_id in series {
            diesel::insert_into(user_category_series::table)
                .values((
                    user_category_series::user_category_id.eq(category),
                    user_category_series::serie_id.eq(serie_id),
                    user_category_series::added.eq(now),
                ))
                .on_conflict_do_nothing()
                .execute(connection)?;
        }
    }
    Ok(())
}

/// Takes the series out of the categories.
fn remove(connection: &mut SqliteConnection, categories: &[i64], series: &[i64]) -> QueryResult<()> {
    diesel::delete(
        user_category_series::table
            .filter(user_category_series::user_category_id.eq_any(categories))
            .filter(user_category_series::serie_id.eq_any(series)),
    )
    .execute(connection)?;
    Ok(())
}

/// Puts many series in some of the caller's categories and takes them out of others. The series unknown or
/// hidden are answered. 404 for a category that is not the caller's.
pub(crate) async fn change_series(
    state: &AppState,
    caller: &Caller,
    change: SeriesCategoriesDto,
) -> ApiResult<BatchResultDto> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    let SeriesCategoriesDto {
        serie_ids,
        add_category_ids: added,
        remove_category_ids: removed,
    } = change;
    let ids = batch::serie_ids(serie_ids, MAX_BATCH_SERIES)?;
    if (added.is_empty() && removed.is_empty()) || added.iter().any(|id| removed.contains(id)) {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<BatchResultDto> {
                for &category in added.iter().chain(&removed) {
                    find(connection, user_id, category)?;
                }
                let (found, failed) = batch::visible(connection, visibility, &ids)?;
                add(connection, &added, &found)?;
                remove(connection, &removed, &found)?;
                Ok(BatchResultDto { failed })
            })
        })
        .await
}

/// Does nothing when the serie is in it. 404 for a category that is not the caller's, or a serie unknown or hidden.
pub(crate) async fn add_serie(state: &AppState, caller: &Caller, id: i64, serie_id: i64) -> ApiResult<()> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                if !is_visible(connection, visibility, serie_id)? {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                Ok(add(connection, &[id], &[serie_id])?)
            })
        })
        .await
}

/// Does nothing when the serie is not in it. 404 for a category that is not the caller's. A serie hidden from the
/// caller stays, as it stays out of the list.
pub(crate) async fn remove_serie(state: &AppState, caller: &Caller, id: i64, serie_id: i64) -> ApiResult<()> {
    caller.allow(&state.features, Permission::WriteMyCategories)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                find(connection, user_id, id)?;
                if is_visible(connection, visibility, serie_id)? {
                    remove(connection, &[id], &[serie_id])?;
                }
                Ok(())
            })
        })
        .await
}
