//! SQLite through a pool of blocking Diesel connections. A request hands its database work to [`Database::run`],
//! which runs it on a blocking thread: one thread hop for all the queries it makes.

use std::path::Path;
use std::time::Duration;

use diesel::connection::SimpleConnection;
use diesel::define_sql_function;
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, CustomizeConnection, Pool, PoolError, PooledConnection};
use diesel::sql_types::Text;
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};

use manax_library::dto::source::{BUNDLED, SourceDefinition};

use crate::schema::{
    age_ratings, person_roles, ranks, reported_chapter_issue_types, reported_serie_issue_types, source_plugins,
};

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");
const POOL_SIZE: u32 = 8;

pub type Connection = PooledConnection<ConnectionManager<SqliteConnection>>;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("connection pool: {0}")]
    Pool(#[from] PoolError),
    #[error("query: {0}")]
    Query(#[from] diesel::result::Error),
    #[error("migrations: {0}")]
    Migration(String),
    #[error("database file: {0}")]
    Io(#[from] std::io::Error),
}

define_sql_function! {
    /// The text in lowercase, accented letters too, which SQLite's `lower` and `NOCASE` leave as they are: names are
    /// ordered by it.
    fn lowercase(text: Text) -> Text;
}

#[derive(Debug)]
struct Pragmas;

impl CustomizeConnection<SqliteConnection, diesel::r2d2::Error> for Pragmas {
    fn on_acquire(&self, connection: &mut SqliteConnection) -> Result<(), diesel::r2d2::Error> {
        connection
            .batch_execute("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
            .and_then(|()| lowercase_utils::register_impl(connection, |text: String| text.to_lowercase()))
            .map_err(diesel::r2d2::Error::QueryError)
    }
}

#[derive(Clone)]
pub struct Database {
    pool: Pool<ConnectionManager<SqliteConnection>>,
}

impl Database {
    /// Opens (creating it if needed) and migrates the database. Blocking.
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pool = Pool::builder()
            .max_size(POOL_SIZE)
            .connection_customizer(Box::new(Pragmas))
            .connection_timeout(Duration::from_secs(30))
            .build(ConnectionManager::<SqliteConnection>::new(path.to_string_lossy()))?;
        let mut connection = pool.get()?;
        connection.batch_execute("PRAGMA journal_mode = WAL;")?;
        connection
            .run_pending_migrations(MIGRATIONS)
            .map_err(|error| DbError::Migration(error.to_string()))?;
        seed(&mut connection)?;
        Ok(Self { pool })
    }

    /// Runs database work on a blocking thread, with a connection of the pool.
    pub async fn run<T, E, F>(&self, work: F) -> Result<T, E>
    where
        F: FnOnce(&mut Connection) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<PoolError> + Send + 'static,
    {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || work(&mut pool.get()?))
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }
}

fn seed(connection: &mut SqliteConnection) -> QueryResult<()> {
    let ratings: i64 = age_ratings::table.count().get_result(connection)?;
    if ratings == 0 {
        diesel::insert_into(age_ratings::table)
            .values(&[
                (age_ratings::name.eq("Everyone"), age_ratings::value.eq(0)),
                (age_ratings::name.eq("Teen"), age_ratings::value.eq(12)),
                (age_ratings::name.eq("Adult"), age_ratings::value.eq(18)),
            ])
            .execute(connection)?;
    }
    let roles: i64 = person_roles::table.count().get_result(connection)?;
    if roles == 0 {
        diesel::insert_into(person_roles::table)
            .values(&[
                person_roles::name.eq("author"),
                person_roles::name.eq("writer"),
                person_roles::name.eq("artist"),
            ])
            .execute(connection)?;
    }
    let ranked: i64 = ranks::table.count().get_result(connection)?;
    if ranked == 0 {
        let scale: Vec<_> = [
            ("SSS", 16),
            ("SS", 14),
            ("S", 12),
            ("A", 10),
            ("B", 8),
            ("C", 6),
            ("D", 4),
            ("E", 2),
        ]
        .into_iter()
        .map(|(name, value)| (ranks::name.eq(name), ranks::value.eq(value)))
        .collect();
        diesel::insert_into(ranks::table).values(&scale).execute(connection)?;
    }
    seed_issue_types(connection)?;
    seed_source_plugins(connection)
}

/// The bundled plugins, on a server that has none.
fn seed_source_plugins(connection: &mut SqliteConnection) -> QueryResult<()> {
    let plugins: i64 = source_plugins::table.count().get_result(connection)?;
    if plugins > 0 {
        return Ok(());
    }
    for text in BUNDLED {
        // Checked by the library's tests.
        let Ok(definition) = SourceDefinition::parse(text) else {
            continue;
        };
        let Ok(stored) = serde_json::to_string(&definition) else {
            continue;
        };
        diesel::insert_into(source_plugins::table)
            .values((
                source_plugins::key.eq(definition.key),
                source_plugins::definition.eq(stored),
            ))
            .execute(connection)?;
    }
    Ok(())
}

fn seed_issue_types(connection: &mut SqliteConnection) -> QueryResult<()> {
    let chapter_types: i64 = reported_chapter_issue_types::table.count().get_result(connection)?;
    if chapter_types == 0 {
        diesel::insert_into(reported_chapter_issue_types::table)
            .values(&[
                reported_chapter_issue_types::name.eq("Missing pages"),
                reported_chapter_issue_types::name.eq("Wrong order"),
                reported_chapter_issue_types::name.eq("Bad quality"),
                reported_chapter_issue_types::name.eq("Previous chapter's pages"),
            ])
            .execute(connection)?;
    }
    let serie_types: i64 = reported_serie_issue_types::table.count().get_result(connection)?;
    if serie_types == 0 {
        diesel::insert_into(reported_serie_issue_types::table)
            .values(&[
                reported_serie_issue_types::name.eq("Wrong description"),
                reported_serie_issue_types::name.eq("Wrong poster"),
                reported_serie_issue_types::name.eq("Wrong name"),
            ])
            .execute(connection)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use manax_library::dto::permission::Permission;

    use super::*;
    use crate::schema::{chapters, login_attempts, series, sessions, user_permissions, users};

    /// A server of the first version, with data, started on this one.
    #[tokio::test]
    async fn a_database_of_the_first_version_keeps_its_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("manax.db");
        {
            let mut connection = <SqliteConnection as diesel::Connection>::establish(path.to_str().unwrap()).unwrap();
            connection.batch_execute("PRAGMA foreign_keys = ON;").unwrap();
            connection.run_next_migration(MIGRATIONS).unwrap();
            connection
                .batch_execute(
                    "INSERT INTO age_ratings VALUES (1, 'Mine', 7);
                     INSERT INTO save_points VALUES (1, '/save', '2026-01-01 00:00:00+00:00');
                     INSERT INTO users VALUES (1, 'owner', 'hash', 3, '2026-01-01 00:00:00+00:00', NULL, 1);
                     INSERT INTO user_permissions VALUES (1, 1), (1, 81), (1, 82), (1, 122);
                     INSERT INTO sessions VALUES
                         (1, 1, 'token', NULL, '2026-01-01 00:00:00+00:00', '2027-01-01 00:00:00+00:00');
                     INSERT INTO login_attempts VALUES (1, 'owner', '::1', '2026-01-01 00:00:00+00:00', 1);
                     INSERT INTO series (id, save_point_id, title, status, creation, last_modification)
                         VALUES (1, 1, 'Serie', 0, '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00');
                     INSERT INTO chapters (id, serie_id, uploader_id, number, number_of_pages, creation, last_modification)
                         VALUES (1, 1, 1, 4, 20, '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00');",
                )
                .unwrap();
        }

        let database = Database::open(&path).unwrap();
        database
            .run(|connection| -> Result<(), DbError> {
                let permissions: Vec<i32> = user_permissions::table
                    .select(user_permissions::permission)
                    .load(connection)?;
                assert_eq!(permissions, [1], "a retired permission is left, or another is gone");
                assert!(Permission::RETIRED.iter().all(|retired| !permissions.contains(retired)));
                let session: (String, i32) = sessions::table
                    .select((sessions::token_hash, sessions::kind))
                    .get_result(connection)?;
                assert_eq!(session, ("token".to_owned(), 0));
                let attempt: String = login_attempts::table
                    .select(login_attempts::kind)
                    .get_result(connection)?;
                assert_eq!(attempt, "Login");
                let user: String = users::table.select(users::username).get_result(connection)?;
                assert_eq!(user, "owner");
                let serie: (String, Option<i64>) = series::table
                    .select((series::title, series::poster_width))
                    .get_result(connection)?;
                assert_eq!(serie, ("Serie".to_owned(), None));
                let chapter: (i64, i64) = chapters::table
                    .select((chapters::number, chapters::number_of_pages))
                    .get_result(connection)?;
                assert_eq!(chapter, (4, 20));
                // Seeded on an empty table alone.
                let ratings: Vec<String> = age_ratings::table.select(age_ratings::name).load(connection)?;
                assert_eq!(ratings, ["Mine"]);
                Ok(())
            })
            .await
            .unwrap();
        // Nothing left to migrate.
        drop(database);
        Database::open(&path).unwrap();
    }
}
