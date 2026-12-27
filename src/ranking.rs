//! The ranks users give series, on the server's one scale: the rules, for the API and the web UI alike. A change asks for
//! the caller and checks their permission; what is only read asks for the user. Changing the scale itself is the
//! routes' ([`crate::routes::ranks`]).

use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::{BatchResultDto, MAX_BATCH_SERIES, SeriesRankDto};
use manax_library::dto::permission::Permission;
use manax_library::dto::rank::{RankDto, UserRankCreateDto, UserRankDto};

use crate::auth::Caller;
use crate::batch;
use crate::error::{ApiError, ApiResult};
use crate::schema::{ranks, user_ranks};
use crate::serie::is_visible;
use crate::state::AppState;
use crate::visibility::{Visibility, visible_serie_ids};

#[derive(Queryable, Selectable)]
#[diesel(table_name = ranks)]
pub(crate) struct Rank {
    pub id: i64,
    pub value: i64,
    pub name: String,
}

impl Rank {
    pub fn into_dto(self) -> RankDto {
        RankDto {
            id: self.id,
            // Stored from an `i32`.
            value: self.value.try_into().unwrap_or(i32::MAX),
            name: self.name,
        }
    }
}

/// The rank, or 404.
pub(crate) fn find(connection: &mut SqliteConnection, id: i64) -> ApiResult<Rank> {
    ranks::table
        .find(id)
        .select(Rank::as_select())
        .first(connection)
        .optional()?
        .ok_or_else(|| ApiError::not_found(ErrorCode::RankDoesNotExist))
}

/// The scale, lowest value first.
pub(crate) fn scale(connection: &mut SqliteConnection) -> QueryResult<Vec<RankDto>> {
    Ok(ranks::table
        .order(ranks::value)
        .select(Rank::as_select())
        .load(connection)?
        .into_iter()
        .map(Rank::into_dto)
        .collect())
}

/// The ranks `user_id` gave to the series `visibility` shows, by serie. Asks no
/// permission.
pub(crate) fn my_ranks_of(
    connection: &mut SqliteConnection,
    user_id: i64,
    visibility: Visibility,
) -> QueryResult<Vec<UserRankDto>> {
    let given: Vec<(i64, i64, i64)> = user_ranks::table
        .filter(user_ranks::user_id.eq(user_id))
        .filter(user_ranks::serie_id.eq_any(visible_serie_ids(visibility)))
        .order(user_ranks::serie_id)
        .select((user_ranks::user_id, user_ranks::serie_id, user_ranks::rank_id))
        .load(connection)?;
    Ok(given
        .into_iter()
        .map(|(user_id, serie_id, rank_id)| UserRankDto {
            user_id,
            serie_id,
            rank_id,
        })
        .collect())
}

/// Gives the series this rank of the user in place of theirs, or with none drops theirs.
fn store(connection: &mut SqliteConnection, user_id: i64, series: &[i64], rank: Option<i64>) -> QueryResult<()> {
    let Some(rank_id) = rank else {
        diesel::delete(
            user_ranks::table
                .filter(user_ranks::user_id.eq(user_id))
                .filter(user_ranks::serie_id.eq_any(series)),
        )
        .execute(connection)?;
        return Ok(());
    };
    for &serie_id in series {
        diesel::insert_into(user_ranks::table)
            .values((
                user_ranks::user_id.eq(user_id),
                user_ranks::serie_id.eq(serie_id),
                user_ranks::rank_id.eq(rank_id),
            ))
            .on_conflict((user_ranks::user_id, user_ranks::serie_id))
            .do_update()
            .set(user_ranks::rank_id.eq(rank_id))
            .execute(connection)?;
    }
    Ok(())
}

/// Gives the serie the caller's rank or drops it. 404 for an unknown or hidden serie, or an unknown rank.
async fn change(state: &AppState, caller: &Caller, serie_id: i64, rank: Option<i64>) -> ApiResult<()> {
    caller.allow(&state.features, Permission::SetMyRank)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<()> {
                if !is_visible(connection, visibility, serie_id)? {
                    return Err(ApiError::not_found(ErrorCode::SerieDoesNotExist));
                }
                if let Some(rank) = rank {
                    find(connection, rank)?;
                }
                Ok(store(connection, user_id, &[serie_id], rank)?)
            })
        })
        .await
}

/// Replaces the rank the caller gave the serie, if any. 404 for an unknown or hidden serie, or an unknown rank.
pub(crate) async fn give(state: &AppState, caller: &Caller, wanted: UserRankCreateDto) -> ApiResult<()> {
    change(state, caller, wanted.serie_id, Some(wanted.rank_id)).await
}

/// Drops the rank the caller gave the serie; nothing to drop is no error. 404 for an unknown or hidden serie.
pub(crate) async fn drop_mine(state: &AppState, caller: &Caller, serie_id: i64) -> ApiResult<()> {
    change(state, caller, serie_id, None).await
}

/// Gives many series the caller's rank, or drops theirs. The series unknown or hidden are answered. 404 for an unknown
/// rank.
pub(crate) async fn give_many(state: &AppState, caller: &Caller, wanted: SeriesRankDto) -> ApiResult<BatchResultDto> {
    caller.allow(&state.features, Permission::SetMyRank)?;
    let (user_id, visibility) = (caller.user_id(), caller.visibility);
    let ids = batch::serie_ids(wanted.serie_ids, MAX_BATCH_SERIES)?;
    let rank = wanted.rank_id;
    state
        .db
        .run(move |connection| {
            connection.immediate_transaction(|connection| -> ApiResult<BatchResultDto> {
                if let Some(rank) = rank {
                    find(connection, rank)?;
                }
                let (found, failed) = batch::visible(connection, visibility, &ids)?;
                store(connection, user_id, &found, rank)?;
                Ok(BatchResultDto { failed })
            })
        })
        .await
}
