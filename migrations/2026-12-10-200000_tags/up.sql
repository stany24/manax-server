-- Rated like series: a tag hidden from a reader is left out of what they get. Names are unique across the hidden ones.
CREATE TABLE tags
(
    id            INTEGER PRIMARY KEY,
    name          TEXT    NOT NULL UNIQUE,
    color_argb    INTEGER NOT NULL,
    age_rating_id INTEGER REFERENCES age_ratings (id) ON DELETE SET NULL
);

CREATE TABLE serie_tags
(
    serie_id INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    tag_id   INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (serie_id, tag_id)
) WITHOUT ROWID;
CREATE INDEX ix_serie_tags_tag_id ON serie_tags (tag_id);
