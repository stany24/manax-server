use std::sync::Arc;

use crate::auth::basic::BasicSignIn;
use crate::auth::password::Turns;
use crate::auth::tokens::TokenStore;
use crate::backup::Backup;
use crate::config::Config;
use crate::db::Database;
use crate::features::Features;
use crate::files::PageIndexes;
use crate::hub::Hub;
use crate::rate_limit::RateLimiter;
use crate::settings::Settings;
use crate::storage::deletion::SavePointDeletions;
use crate::storage::{IdLocks, SerieFolders};
use manax_library::dto::limits::ServerLimitsDto;
use tokio_util::task::TaskTracker;

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub tokens: Arc<TokenStore>,
    /// The sign-ins of the OPDS catalog's readers, by HTTP Basic authentication.
    pub basic: Arc<BasicSignIn>,
    /// Taken by anything hashing or checking a password: one at a time.
    pub passwords: Turns,
    pub config: Arc<Config>,
    pub settings: Arc<Settings>,
    /// The owner's limits.
    pub limits: Arc<Settings<ServerLimitsDto>>,
    /// The optional features; `AgeRating` hides the series rated above a user's age rating.
    pub features: Arc<Features>,
    /// The push channel's connections and fan-out.
    pub hub: Hub,
    /// The chapter pages, per client address.
    pub pages: Arc<RateLimiter>,
    /// The page order of the chapter archives read last.
    pub page_indexes: Arc<PageIndexes>,
    /// Held by anything writing in the folder of a serie.
    pub serie_folders: SerieFolders,
    /// The changes under way, some left by a request dropped (see [`crate::changes`]): waited for before the server
    /// stops.
    pub changes: TaskTracker,
    /// The save point deletion running, if any.
    pub save_point_deletions: SavePointDeletions,
    /// Held while the poster of a person is written or deleted, by person: they have no serie folder.
    pub person_posters: IdLocks,
    /// The settings and state of the copy on the backup server.
    pub backup: Backup,
}

impl AppState {
    /// Needs a Tokio runtime, for the hub's task.
    pub fn new(
        db: Database,
        config: Config,
        settings: Settings,
        limits: Settings<ServerLimitsDto>,
        features: Features,
    ) -> Self {
        let limits = Arc::new(limits);
        let features = Arc::new(features);
        let hub = Hub::new(db.clone(), features.clone());
        let backup = Backup::load(&config.data_dir);
        Self {
            backup,
            hub,
            features,
            db,
            tokens: Arc::new(TokenStore::new(limits.clone())),
            basic: Arc::new(BasicSignIn::default()),
            passwords: Turns::default(),
            config: Arc::new(config),
            settings: Arc::new(settings),
            pages: Arc::new(RateLimiter::pages(limits.current().pages_per_minute)),
            limits,
            page_indexes: Arc::default(),
            serie_folders: SerieFolders::default(),
            changes: TaskTracker::new(),
            person_posters: IdLocks::default(),
            save_point_deletions: SavePointDeletions::default(),
        }
    }
}
