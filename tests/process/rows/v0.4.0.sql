-- The special chapters came with 0.4.0. The first gets the first of their ids, 2^30.
INSERT INTO special_chapters (serie_id, uploader_id, after_number, position, title, number_of_pages, min_page_width,
                              creation, last_modification)
VALUES (1, 1, 1, 0, 'Bonus', 8, 720, '2026-12-19 11:00:00+00:00', '2026-12-19 11:00:00+00:00');
INSERT INTO special_reads (chapter_id, user_id, page, date) VALUES (1073741824, 1, 5, '2026-12-19 11:30:00+00:00');
INSERT INTO special_history (chapter_id, user_id, date, seconds, listed)
VALUES (1073741824, 1, '2026-12-19 11:30:00+00:00', 45, 1);
