-- Its reports go with it.
DELETE FROM reported_chapter_issues
WHERE problem_id IN (SELECT id FROM reported_chapter_issue_types
                     WHERE name = 'Previous chapter''s pages');
DELETE FROM reported_chapter_issue_types WHERE name = 'Previous chapter''s pages';
