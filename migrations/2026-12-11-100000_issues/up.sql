-- Width of the poster as stored, none while it was not checked or has no readable one.
ALTER TABLE series
    ADD COLUMN poster_width INTEGER;

-- Problems the server found. One row per problem (the C# `Problem` enum numbers), raised and cleared by checks.
CREATE TABLE automatic_chapter_issues
(
    chapter_id INTEGER NOT NULL REFERENCES chapters (id) ON DELETE CASCADE,
    problem    INTEGER NOT NULL,
    created_at TEXT    NOT NULL,
    PRIMARY KEY (chapter_id, problem)
) WITHOUT ROWID;

CREATE TABLE automatic_serie_issues
(
    serie_id   INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    problem    INTEGER NOT NULL,
    created_at TEXT    NOT NULL,
    PRIMARY KEY (serie_id, problem)
) WITHOUT ROWID;

CREATE TABLE reported_chapter_issue_types
(
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL
);

CREATE TABLE reported_serie_issue_types
(
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL
);

-- A user reports a problem once per chapter or serie. The report stays open when its reporter is deleted.
CREATE TABLE reported_chapter_issues
(
    id         INTEGER PRIMARY KEY,
    created_at TEXT    NOT NULL,
    user_id    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    chapter_id INTEGER NOT NULL REFERENCES chapters (id) ON DELETE CASCADE,
    problem_id INTEGER NOT NULL REFERENCES reported_chapter_issue_types (id) ON DELETE CASCADE,
    UNIQUE (user_id, chapter_id, problem_id)
);
CREATE INDEX ix_reported_chapter_issues_chapter_id ON reported_chapter_issues (chapter_id);

CREATE TABLE reported_serie_issues
(
    id         INTEGER PRIMARY KEY,
    created_at TEXT    NOT NULL,
    user_id    INTEGER REFERENCES users (id) ON DELETE SET NULL,
    serie_id   INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    problem_id INTEGER NOT NULL REFERENCES reported_serie_issue_types (id) ON DELETE CASCADE,
    UNIQUE (user_id, serie_id, problem_id)
);
CREATE INDEX ix_reported_serie_issues_serie_id ON reported_serie_issues (serie_id);
