-- Special chapters: bonus scenes of a volume or a season, with a title and a place instead of a number. Their ids start
-- at 2^30 (FIRST_SPECIAL_ID in the library), above any numbered chapter, so an id alone names a chapter of either kind;
-- none is used twice, as their files are named by it.
CREATE TABLE special_chapters
(
    id                INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id >= 1073741824),
    serie_id          INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    uploader_id       INTEGER REFERENCES users (id) ON DELETE SET NULL,
    -- The number of the chapter it comes after, whether the serie has it or not; NULL before the first one.
    after_number      INTEGER,
    -- Its order among the special chapters of the same place.
    position          INTEGER NOT NULL,
    title             TEXT    NOT NULL,
    number_of_pages   INTEGER NOT NULL,
    min_page_width    INTEGER NOT NULL DEFAULT 0,
    creation          TEXT    NOT NULL,
    last_modification TEXT    NOT NULL
);
CREATE INDEX ix_special_chapters_serie_id ON special_chapters (serie_id, after_number, position);
INSERT INTO sqlite_sequence (name, seq) VALUES ('special_chapters', 1073741823);

CREATE TABLE special_reads
(
    chapter_id INTEGER NOT NULL REFERENCES special_chapters (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    page       INTEGER NOT NULL,
    date       TEXT    NOT NULL,
    PRIMARY KEY (chapter_id, user_id)
) WITHOUT ROWID;
CREATE INDEX ix_special_reads_user_id ON special_reads (user_id);

CREATE TABLE special_history
(
    chapter_id INTEGER NOT NULL REFERENCES special_chapters (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    date       TEXT    NOT NULL,
    seconds    INTEGER NOT NULL,
    listed     BOOLEAN NOT NULL,
    PRIMARY KEY (chapter_id, user_id)
) WITHOUT ROWID;
CREATE INDEX ix_special_history_user_id ON special_history (user_id);

-- The chapters of both kinds, for reading. Ordered by place then position, a serie's chapters are in the order they are
-- read: NULLs come first, so the special chapters before the first one, then each number before its special chapters.
CREATE VIEW every_chapter AS
SELECT id, serie_id, number AS place, NULL AS position, title, number_of_pages, creation, last_modification, 0 AS special
FROM chapters
UNION ALL
SELECT id, serie_id, after_number, position, title, number_of_pages, creation, last_modification, 1
FROM special_chapters;

CREATE VIEW every_read AS
SELECT r.chapter_id, r.user_id, r.page, r.date, c.serie_id, c.number AS place, NULL AS position, c.number_of_pages,
       0 AS special
FROM reads r JOIN chapters c ON c.id = r.chapter_id
UNION ALL
SELECT r.chapter_id, r.user_id, r.page, r.date, c.serie_id, c.after_number, c.position, c.number_of_pages, 1
FROM special_reads r JOIN special_chapters c ON c.id = r.chapter_id;

CREATE VIEW every_history AS
SELECT h.chapter_id, h.user_id, h.date, h.seconds, h.listed, c.serie_id, c.number AS place, NULL AS position, 0 AS special
FROM history h JOIN chapters c ON c.id = h.chapter_id
UNION ALL
SELECT h.chapter_id, h.user_id, h.date, h.seconds, h.listed, c.serie_id, c.after_number, c.position, 1
FROM special_history h JOIN special_chapters c ON c.id = h.chapter_id;
