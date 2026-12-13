-- The sweep deletes the attempts older than the history kept.
CREATE INDEX ix_login_attempts_timestamp ON login_attempts (timestamp);
