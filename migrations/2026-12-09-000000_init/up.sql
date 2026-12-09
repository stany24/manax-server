CREATE TABLE age_ratings
(
    id    INTEGER PRIMARY KEY,
    name  TEXT    NOT NULL,
    value INTEGER NOT NULL
);

CREATE TABLE save_points
(
    id       INTEGER PRIMARY KEY,
    path     TEXT NOT NULL UNIQUE,
    creation TEXT NOT NULL
);

CREATE TABLE libraries
(
    id            INTEGER PRIMARY KEY,
    name          TEXT NOT NULL UNIQUE,
    creation      TEXT NOT NULL,
    age_rating_id INTEGER REFERENCES age_ratings (id) ON DELETE SET NULL
);

CREATE TABLE users
(
    id            INTEGER PRIMARY KEY,
    username      TEXT    NOT NULL UNIQUE,
    password_hash TEXT    NOT NULL,
    role          INTEGER NOT NULL,
    creation      TEXT    NOT NULL,
    last_login    TEXT,
    age_rating_id INTEGER NOT NULL REFERENCES age_ratings (id)
);

CREATE TABLE user_permissions
(
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    permission INTEGER NOT NULL,
    PRIMARY KEY (user_id, permission)
) WITHOUT ROWID;

-- Refresh tokens are stored hashed. The previous one stays accepted until the new one is used, in case the answer
-- carrying it got lost.
CREATE TABLE sessions
(
    id                  INTEGER PRIMARY KEY,
    user_id             INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash          TEXT    NOT NULL UNIQUE,
    previous_token_hash TEXT,
    created             TEXT    NOT NULL,
    expiry              TEXT    NOT NULL
);
CREATE INDEX ix_sessions_previous_token_hash ON sessions (previous_token_hash);
CREATE INDEX ix_sessions_user_id ON sessions (user_id);

CREATE TABLE login_attempts
(
    id        INTEGER PRIMARY KEY,
    username  TEXT    NOT NULL,
    origin    TEXT    NOT NULL,
    timestamp TEXT    NOT NULL,
    success   INTEGER NOT NULL
);
CREATE INDEX ix_login_attempts_origin ON login_attempts (origin, id);

CREATE TABLE series
(
    id                   INTEGER PRIMARY KEY,
    save_point_id        INTEGER NOT NULL REFERENCES save_points (id) ON DELETE CASCADE,
    library_id           INTEGER REFERENCES libraries (id) ON DELETE SET NULL,
    age_rating_id        INTEGER REFERENCES age_ratings (id) ON DELETE SET NULL,
    is_age_rating_manual INTEGER NOT NULL DEFAULT 0,
    title                TEXT    NOT NULL,
    description          TEXT    NOT NULL DEFAULT '',
    status               INTEGER NOT NULL,
    creation             TEXT    NOT NULL,
    last_modification    TEXT    NOT NULL
);
CREATE INDEX ix_series_save_point_id ON series (save_point_id);

-- (serie_id, number) names the chapter file on disk.
CREATE TABLE chapters
(
    id                INTEGER PRIMARY KEY,
    serie_id          INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    uploader_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    number            INTEGER NOT NULL,
    title             TEXT,
    number_of_pages   INTEGER NOT NULL,
    min_page_width    INTEGER NOT NULL DEFAULT 0,
    creation          TEXT    NOT NULL,
    last_modification TEXT    NOT NULL,
    UNIQUE (serie_id, number)
);
