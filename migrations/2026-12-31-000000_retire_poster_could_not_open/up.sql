-- The problem 0, a poster that could not be opened, is retired: such a poster is missing (problem 1, issues.rs).
UPDATE OR IGNORE automatic_serie_issues SET problem = 1 WHERE problem = 0;
DELETE FROM automatic_serie_issues WHERE problem = 0;
