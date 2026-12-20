DELETE FROM sessions WHERE kind <> 0;
ALTER TABLE sessions DROP COLUMN kind;
