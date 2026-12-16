-- What each user opened and read: when each chapter was read last and the time spent on it, apart from `reads`.
-- `listed` is off once the serie is removed from the history; the time still counts in the statistics.
CREATE TABLE history
(
    chapter_id INTEGER NOT NULL REFERENCES chapters (id) ON DELETE CASCADE,
    user_id    INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    date       TEXT    NOT NULL,
    seconds    INTEGER NOT NULL,
    listed     BOOLEAN NOT NULL,
    PRIMARY KEY (chapter_id, user_id)
) WITHOUT ROWID;
CREATE INDEX ix_history_user_id ON history (user_id);
