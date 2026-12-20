-- Who opened the session: 0 a client (refresh token, rotated), 1 the web UI (cookie token, not rotated).
ALTER TABLE sessions ADD COLUMN kind INTEGER NOT NULL DEFAULT 0;
