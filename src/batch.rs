//! What the actions on many series share: the list taken and the series of it the caller may see.

use std::collections::HashSet;

use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::batch::BatchFailureDto;

use crate::error::{ApiError, ApiResult};
use crate::schema::series;
use crate::visibility::{Visibility, visible_series};

/// The series asked for, each once, in their order. 400 `InvalidRequest` for none or more than `most`.
pub(crate) fn serie_ids(mut ids: Vec<i64>, most: usize) -> ApiResult<Vec<i64>> {
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(*id));
    if ids.is_empty() || ids.len() > most {
        return Err(ApiError::bad_request(ErrorCode::InvalidRequest));
    }
    Ok(ids)
}

/// The series of `ids` the caller may see, and a `SerieDoesNotExist` failure for each of the others.
pub(crate) fn visible(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<(Vec<i64>, Vec<BatchFailureDto>)> {
    let found: HashSet<i64> = visible_series(visibility)
        .filter(series::id.eq_any(ids.to_vec()))
        .select(series::id)
        .load::<i64>(connection)?
        .into_iter()
        .collect();
    let (found, missing): (Vec<i64>, Vec<i64>) = ids.iter().partition(|id| found.contains(id));
    let failed = missing
        .into_iter()
        .map(|serie_id| BatchFailureDto {
            serie_id,
            code: ErrorCode::SerieDoesNotExist,
        })
        .collect();
    Ok((found, failed))
}
