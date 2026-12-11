DROP TABLE reported_serie_issues;
DROP TABLE reported_chapter_issues;
DROP TABLE reported_serie_issue_types;
DROP TABLE reported_chapter_issue_types;
DROP TABLE automatic_serie_issues;
DROP TABLE automatic_chapter_issues;
ALTER TABLE series
    DROP COLUMN poster_width;
