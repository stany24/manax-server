//! Tags as readers get them, and the tags of the series.

use diesel::prelude::*;
use manax_library::dto::tag::TagDto;

use crate::schema::{serie_tags, tags};
use crate::visibility::{Visibility, visible_serie_ids, visible_tag_ids, visible_tags};

#[derive(Queryable, Selectable)]
#[diesel(table_name = tags, check_for_backend(diesel::sqlite::Sqlite))]
pub(crate) struct Tag {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) color_argb: i32,
    pub(crate) age_rating_id: Option<i64>,
}

impl Tag {
    pub(crate) fn into_dto(self, serie_ids: Vec<i64>) -> TagDto {
        TagDto {
            id: self.id,
            name: self.name,
            color_argb: self.color_argb,
            age_rating_id: self.age_rating_id,
            serie_ids,
        }
    }
}

/// The tag if the caller may see it, with the ids of its series they may see.
pub(crate) fn load_tag(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    id: i64,
) -> QueryResult<Option<TagDto>> {
    let Some(tag) = visible_tags(visibility)
        .filter(tags::id.eq(id))
        .select(Tag::as_select())
        .first(connection)
        .optional()?
    else {
        return Ok(None);
    };
    let serie_ids = serie_tags::table
        .filter(serie_tags::tag_id.eq(id))
        .filter(serie_tags::serie_id.eq_any(visible_serie_ids(visibility)))
        .order(serie_tags::serie_id)
        .select(serie_tags::serie_id)
        .load(connection)?;
    Ok(Some(tag.into_dto(serie_ids)))
}

/// The tags of these series the caller may see, as `(serie, tag)`.
pub(crate) fn serie_tag_pairs(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    ids: &[i64],
) -> QueryResult<Vec<(i64, i64)>> {
    serie_tags::table
        .filter(serie_tags::serie_id.eq_any(ids))
        .filter(serie_tags::tag_id.eq_any(visible_tag_ids(visibility)))
        .order((serie_tags::serie_id, serie_tags::tag_id))
        .select((serie_tags::serie_id, serie_tags::tag_id))
        .load(connection)
}

/// Replaces the tags of the serie the editor may see with those of `wanted` they may see; hidden ones stay.
pub(crate) fn store_serie_tags(
    connection: &mut SqliteConnection,
    visibility: Visibility,
    serie: i64,
    wanted: &[i64],
) -> QueryResult<()> {
    diesel::delete(
        serie_tags::table
            .filter(serie_tags::serie_id.eq(serie))
            .filter(serie_tags::tag_id.eq_any(visible_tag_ids(visibility))),
    )
    .execute(connection)?;
    let kept: Vec<i64> = visible_tags(visibility)
        .filter(tags::id.eq_any(wanted.to_vec()))
        .select(tags::id)
        .load(connection)?;
    let rows: Vec<_> = kept
        .into_iter()
        .map(|tag| (serie_tags::serie_id.eq(serie), serie_tags::tag_id.eq(tag)))
        .collect();
    diesel::insert_into(serie_tags::table)
        .values(&rows)
        .execute(connection)?;
    Ok(())
}
