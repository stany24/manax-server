-- A volume groups the chapters numbered from start_index to end_index, both included. The volumes of a serie never
-- overlap: checked by the requests changing them, in a transaction.
CREATE TABLE volumes
(
    id          INTEGER PRIMARY KEY,
    serie_id    INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    start_index INTEGER NOT NULL,
    end_index   INTEGER NOT NULL,
    title       TEXT    NOT NULL
);
CREATE INDEX ix_volumes_serie_id ON volumes (serie_id);
