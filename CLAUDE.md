# manax-server

Axum API on SQLite through Diesel. Config by env: see [src/config.rs](src/config.rs). `manax-server import <database.db>` copies the C# server's database ([src/import.rs](src/import.rs)).

- Database: [src/db.rs](src/db.rs). Request code does its queries inside `Database::run`, on a blocking thread.
- Schema: [migrations/](migrations/) and [src/schema.rs](src/schema.rs). Keep them in step; ids are `BigInt`.
- Auth: [src/auth/](src/auth/). The `Caller` extractor validates the token and carries permissions and age-rating `Visibility`. Every action calls `caller.require(Permission::X)`. Sign-ins, resumes, claims, sign-outs and password changes are stored in `login_attempts` with their `kind` (the C# `Type`); the lockout ([lockout.rs](src/auth/lockout.rs)) counts `Login` and `PasswordChange` only. A new password must pass `password::is_valid` (the C# production rule, always on).
- Age rating: read series through `visible_series`, filter what hangs off a serie with `visible_serie_ids` ([src/visibility.rs](src/visibility.rs)). Never query `series::table` directly in request code.
- Logging: [src/logging.rs](src/logging.rs). Console plus the library's log files in `MANAX_DATA_DIR/logs` (30 days); panics logged by a hook. Audit lines name the caller with `caller.log_name()` (`name (id)`), other users and addresses as `LogName`s; client text goes through `sanitize` (control characters stripped) so it cannot forge lines.
- Errors: [src/error.rs](src/error.rs). Status plus the `ErrorCode` number as body.
- Pipeline: [src/pipeline.rs](src/pipeline.rs), `pipeline::wrap` around the routes. Framework refusals (unreadable JSON, wrong content type or method, body over axum's 2 MB) become the `ErrorCode` of their status (`ApiError::for_status`, 422 answered 400) and are logged; `ApiError` answers are marked `Answered` and left alone. A panic answers 500 with `X-Trace-Id`, logged with the method and path. Cross-origin preflights get 204 with no CORS headers.
- Client address: the `ClientAddress` extractor ([src/address.rs](src/address.rs)), never `ConnectInfo`. The last `X-Forwarded-For` hop is trusted from loopback and `MANAX_KNOWN_PROXIES` / `MANAX_KNOWN_NETWORKS` only.
- Rate limits: [src/rate_limit.rs](src/rate_limit.rs), per-address token buckets with a queue. A limited route takes its permit extractor as first argument (`PagesPermit`: 300, one back every 200 ms, 100 queued).
- Settings: [src/settings.rs](src/settings.rs), `settings.json` in `MANAX_DATA_DIR` (camelCase, like the DTO), loaded at `serve` into `AppState::settings`. An unreadable or invalid file is moved to `settings_backup.json` and the defaults are used.
- Files on disk: [src/files.rs](src/files.rs). Chapter and page extensions come from the settings' archive and image formats.
- Tests: [tests/api.rs](tests/api.rs), through the router on a temp database with real cbz files. [tests/logs.rs](tests/logs.rs) sets the process-wide log, so it stays in its own test binary.
