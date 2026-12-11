-- The scale series are ranked on. Names and values are unique.
CREATE TABLE ranks
(
    id    INTEGER PRIMARY KEY,
    value INTEGER NOT NULL UNIQUE,
    name  TEXT    NOT NULL UNIQUE
);

-- The rank a user gave a serie: one per user and serie. Ranks and series both take it with them when deleted.
CREATE TABLE user_ranks
(
    user_id  INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    serie_id INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    rank_id  INTEGER NOT NULL REFERENCES ranks (id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, serie_id)
) WITHOUT ROWID;
CREATE INDEX ix_user_ranks_rank_id ON user_ranks (rank_id);
