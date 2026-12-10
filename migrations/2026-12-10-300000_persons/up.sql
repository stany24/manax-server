-- Not age-rated: what a reader gets of a person is cut to the series they may see. The names and pseudonym together
-- are unique.
CREATE TABLE persons
(
    id          INTEGER PRIMARY KEY,
    first_name  TEXT NOT NULL,
    last_name   TEXT NOT NULL,
    pseudonym   TEXT NOT NULL,
    description TEXT NOT NULL,
    UNIQUE (first_name, last_name, pseudonym)
);

CREATE TABLE person_roles
(
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

-- The credits: a person appears once per role they had on a serie.
CREATE TABLE serie_persons
(
    serie_id       INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
    person_id      INTEGER NOT NULL REFERENCES persons (id) ON DELETE CASCADE,
    person_role_id INTEGER NOT NULL REFERENCES person_roles (id) ON DELETE CASCADE,
    PRIMARY KEY (serie_id, person_id, person_role_id)
) WITHOUT ROWID;
CREATE INDEX ix_serie_persons_person_id ON serie_persons (person_id);
CREATE INDEX ix_serie_persons_person_role_id ON serie_persons (person_role_id);
