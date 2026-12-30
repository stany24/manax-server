-- A serie that begins at chapter 0 was said to miss a chapter (problem 3) when it had them all. Its chapter 0 is no
-- longer counted (issues.rs): the issues raised by mistake go.
DELETE FROM automatic_serie_issues
WHERE problem = 3
  AND (SELECT COUNT(*) = COALESCE(MAX(number), 0) FROM chapters
       WHERE chapters.serie_id = automatic_serie_issues.serie_id AND number >= 1);
