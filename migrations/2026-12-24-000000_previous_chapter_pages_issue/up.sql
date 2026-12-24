-- A new problem to report on a chapter. A new database has no type yet: the seed (db.rs) gives it all of them.
INSERT INTO reported_chapter_issue_types (name)
SELECT 'Previous chapter''s pages'
WHERE EXISTS (SELECT 1 FROM reported_chapter_issue_types);
