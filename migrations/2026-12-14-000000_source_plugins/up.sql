-- The source plugins clients fetch serie metadata with: their definition as JSON, checked by the library.
CREATE TABLE source_plugins
(
    id         INTEGER PRIMARY KEY,
    key        TEXT NOT NULL UNIQUE,
    definition TEXT NOT NULL
);

-- The entry of a source a serie was matched to, one per plugin and serie.
CREATE TABLE serie_sources
(
    source_plugin_id INTEGER NOT NULL REFERENCES source_plugins (id) ON DELETE CASCADE,
    serie_id         INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    external_id      TEXT    NOT NULL,
    PRIMARY KEY (source_plugin_id, serie_id)
) WITHOUT ROWID;
CREATE INDEX ix_serie_sources_serie_id ON serie_sources (serie_id);
