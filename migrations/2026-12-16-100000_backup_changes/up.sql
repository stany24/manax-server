-- What the backup server may not hold as it is now: a file or a folder, of a save point or, when `save_point_id` is 0,
-- of the data folder. A change noted again gets a new id, so that the copy under way does not clear it.
CREATE TABLE backup_changes
(
    id            INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    save_point_id INTEGER NOT NULL,
    path          TEXT    NOT NULL,
    UNIQUE (save_point_id, path) ON CONFLICT REPLACE
);
