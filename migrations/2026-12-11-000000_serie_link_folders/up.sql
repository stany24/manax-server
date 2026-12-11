-- Which serie the chapters found in a folder of an uploader's disk go to. One link per folder path.
CREATE TABLE serie_links
(
    directory TEXT PRIMARY KEY NOT NULL,
    serie_id  INTEGER          NOT NULL REFERENCES series (id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX ix_serie_links_serie_id ON serie_links (serie_id);
