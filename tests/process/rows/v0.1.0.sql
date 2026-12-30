-- A server in use, in the schema of 0.1.0. The path of the save point, the password hashes, the permissions and the
-- sessions are the test's (upgrade.rs).
INSERT INTO age_ratings (id, name, value) VALUES (1, 'Everyone', 0), (2, 'Teen', 12), (3, 'Adult', 18), (4, 'Mine', 16);
INSERT INTO save_points (id, path, creation) VALUES (1, '', '2026-12-19 08:00:00+00:00');
INSERT INTO libraries (id, name, creation, age_rating_id)
VALUES (1, 'Manga', '2026-12-19 08:01:00+00:00', NULL),
       (2, 'Adults', '2026-12-19 08:02:00.5+00:00', 3);
INSERT INTO users (id, username, password_hash, role, creation, last_login, age_rating_id)
VALUES (1, 'owner', '', 3, '2026-12-19 08:00:00+00:00', '2026-12-19 09:00:00.123456789+00:00', 3),
       (2, 'reader', '', 1, '2026-12-19 08:05:00+00:00', NULL, 2);
INSERT INTO login_attempts (id, username, origin, timestamp, success, kind)
VALUES (1, 'owner', '::1', '2026-12-19 08:00:00+00:00', 1, 'Claim'),
       (2, 'owner', '10.0.0.7', '2026-12-19 08:30:00+00:00', 0, 'Login');

-- 1 has every chapter from 0, 2 misses one, 3 has its chapter 0 only, 4 has none and is for adults.
INSERT INTO series (id, save_point_id, library_id, age_rating_id, is_age_rating_manual, title, description, status,
                    creation, last_modification, poster_width)
VALUES (1, 1, 1, NULL, 0, 'From zero', 'Zéro, 東京', 1, '2026-12-19 10:00:00+00:00', '2026-12-19 11:00:00+00:00', 720),
       (2, 1, 1, 4, 1, 'With a gap', '', 0, '2026-12-19 10:01:00+00:00', '2026-12-19 11:01:00+00:00', NULL),
       (3, 1, NULL, NULL, 0, 'A prologue', '', 0, '2026-12-19 10:02:00+00:00', '2026-12-19 11:02:00+00:00', NULL),
       (4, 1, 2, 3, 0, 'Empty', '', 3, '2026-12-19 10:03:00+00:00', '2026-12-19 11:03:00+00:00', NULL);
INSERT INTO chapters (id, serie_id, uploader_id, number, title, number_of_pages, min_page_width, creation,
                      last_modification)
VALUES (1, 1, 1, 0, 'Prologue', 2, 720, '2026-12-19 11:00:00+00:00', '2026-12-19 11:00:00+00:00'),
       (2, 1, 1, 1, NULL, 3, 720, '2026-12-19 11:00:00+00:00', '2026-12-19 11:00:00+00:00'),
       (3, 1, NULL, 2, NULL, 4, 720, '2026-12-19 11:00:00+00:00', '2026-12-19 11:00:00+00:00'),
       (4, 2, 1, 1, NULL, 5, 40, '2026-12-19 11:01:00+00:00', '2026-12-19 11:01:00+00:00'),
       (5, 2, 1, 3, NULL, 6, 720, '2026-12-19 11:01:00+00:00', '2026-12-19 11:01:00+00:00'),
       (6, 3, 1, 0, NULL, 7, 720, '2026-12-19 11:02:00+00:00', '2026-12-19 11:02:00+00:00');

INSERT INTO alternative_titles (id, serie_id, name, language) VALUES (1, 1, 'Depuis zéro', 'fr');
INSERT INTO serie_relations (serie_id, related_serie_id, relation_type) VALUES (1, 2, 1), (2, 1, 0);
INSERT INTO similar_series (serie_id, similar_serie_id) VALUES (3, 1);
INSERT INTO tags (id, name, color_argb, age_rating_id) VALUES (1, 'Action', -65536, NULL), (2, 'Gore', 255, 3);
INSERT INTO serie_tags (serie_id, tag_id) VALUES (1, 1), (4, 2);
INSERT INTO persons (id, first_name, last_name, pseudonym, description) VALUES (1, 'Ada', 'Byron', 'ONE', 'Writes');
INSERT INTO person_roles (id, name) VALUES (1, 'author'), (2, 'writer'), (3, 'artist'), (4, 'letterer');
INSERT INTO serie_persons (serie_id, person_id, person_role_id) VALUES (1, 1, 1), (1, 1, 4);
INSERT INTO volumes (id, serie_id, start_index, end_index, title) VALUES (1, 1, 0, 1, 'Volume 1');
INSERT INTO serie_links (directory, serie_id) VALUES ('/home/owner/From zero', 1);

INSERT INTO reads (chapter_id, user_id, page, date)
VALUES (2, 1, 2, '2026-12-19 12:00:00+00:00'),
       (3, 1, 1, '2026-12-19 12:10:00+00:00'),
       (2, 2, 0, '2026-12-19 13:00:00+00:00');
INSERT INTO history (chapter_id, user_id, date, seconds, listed)
VALUES (2, 1, '2026-12-19 12:00:00+00:00', 120, 1),
       (3, 1, '2026-12-19 12:10:00+00:00', 60, 1),
       (4, 1, '2026-12-19 12:20:00+00:00', 30, 0);
-- A scale of the owner's, not the one given to an empty table.
INSERT INTO ranks (id, value, name) VALUES (1, 10, 'Loved'), (2, 1, 'Dropped');
INSERT INTO user_ranks (user_id, serie_id, rank_id) VALUES (1, 1, 1), (1, 2, 2);
INSERT INTO user_categories (id, user_id, name, "order") VALUES (1, 1, 'Favourites', 0), (2, 1, 'Later', 1);
INSERT INTO user_category_series (user_category_id, serie_id, added)
VALUES (1, 2, '2026-12-19 14:00:00+00:00'),
       (1, 1, '2026-12-19 14:01:00+00:00');

-- Problem 3, a missing chapter, was raised by mistake for the series beginning at chapter 0.
INSERT INTO automatic_serie_issues (serie_id, problem, created_at)
VALUES (1, 3, '2026-12-19 11:00:00+00:00'),
       (2, 3, '2026-12-19 11:01:00+00:00'),
       (3, 3, '2026-12-19 11:02:00+00:00'),
       (4, 1, '2026-12-19 11:03:00+00:00');
INSERT INTO automatic_chapter_issues (chapter_id, problem, created_at) VALUES (4, 0, '2026-12-19 11:01:00+00:00');
INSERT INTO reported_chapter_issue_types (id, name) VALUES (1, 'Missing pages'), (2, 'Wrong order'), (3, 'Bad quality');
INSERT INTO reported_serie_issue_types (id, name)
VALUES (1, 'Wrong description'), (2, 'Wrong poster'), (3, 'Wrong name');
INSERT INTO reported_chapter_issues (id, created_at, user_id, chapter_id, problem_id)
VALUES (1, '2026-12-19 15:00:00+00:00', 2, 2, 3),
       (2, '2026-12-19 15:01:00+00:00', NULL, 5, 1);
INSERT INTO reported_serie_issues (id, created_at, user_id, serie_id, problem_id)
VALUES (1, '2026-12-19 15:02:00+00:00', 2, 1, 1);

INSERT INTO source_plugins (id, key, definition)
VALUES (1, 'example', '{"key":"example","name":"Example","version":1,"hosts":["api.example.org"],"minIntervalMs":1000,"search":{"request":{"method":"GET","url":"https://api.example.org/search?q=${query}","format":"json"},"results":{"path":"results[*]"},"id":{"path":"id"},"title":{"path":"title"}},"serie":{"request":{"method":"GET","url":"https://api.example.org/series/${id}","format":"json"}}}');
INSERT INTO serie_sources (source_plugin_id, serie_id, external_id) VALUES (1, 1, 'zero-1');
INSERT INTO backup_changes (id, save_point_id, path) VALUES (1, 1, '1'), (2, 0, 'settings.json');
