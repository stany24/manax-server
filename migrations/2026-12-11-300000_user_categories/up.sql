-- The categories a user sorts series in. Names are unique among those of a user.
CREATE TABLE user_categories
(
    id      INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name    TEXT    NOT NULL,
    "order" INTEGER NOT NULL,
    UNIQUE (user_id, name)
);

-- A serie put in a category, listed in the order they were put in. Categories and series both take it with them.
CREATE TABLE user_category_series
(
    user_category_id INTEGER NOT NULL REFERENCES user_categories (id) ON DELETE CASCADE,
    serie_id         INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    added            TEXT    NOT NULL,
    PRIMARY KEY (user_category_id, serie_id)
) WITHOUT ROWID;
CREATE INDEX ix_user_category_series_serie_id ON user_category_series (serie_id);
