CREATE TABLE alternative_titles
(
    id       INTEGER PRIMARY KEY,
    serie_id INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    name     TEXT    NOT NULL,
    language TEXT    NOT NULL
);
CREATE INDEX ix_alternative_titles_serie_id ON alternative_titles (serie_id);

-- Directed: each row states what the related serie is to the serie (relation_type, the SerieRelationType number).
-- One type per pair.
CREATE TABLE serie_relations
(
    serie_id         INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    related_serie_id INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    relation_type    INTEGER NOT NULL,
    PRIMARY KEY (serie_id, related_serie_id)
) WITHOUT ROWID;
CREATE INDEX ix_serie_relations_related_serie_id ON serie_relations (related_serie_id);

-- Symmetric and stored once per pair, either way round: both columns are looked at.
CREATE TABLE similar_series
(
    serie_id         INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    similar_serie_id INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    PRIMARY KEY (serie_id, similar_serie_id)
) WITHOUT ROWID;
CREATE INDEX ix_similar_series_similar_serie_id ON similar_series (similar_serie_id);

-- How far each user read each chapter: the last page reached, from 0.
CREATE TABLE reads
(
    chapter_id INTEGER NOT NULL REFERENCES chapters (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    page       INTEGER NOT NULL,
    date       TEXT    NOT NULL,
    PRIMARY KEY (chapter_id, user_id)
) WITHOUT ROWID;
CREATE INDEX ix_reads_user_id ON reads (user_id);
