-- What the attempt was, as on the C# server: Login, PasswordChange, Resume, Claim, Logout or LogoutEverywhere.
ALTER TABLE login_attempts ADD COLUMN kind TEXT NOT NULL DEFAULT 'Login';
