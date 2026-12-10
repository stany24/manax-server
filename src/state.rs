use std::sync::Arc;

use crate::auth::tokens::TokenStore;
use crate::config::Config;
use crate::db::Database;
use crate::rate_limit::RateLimiter;
use crate::settings::Settings;

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub tokens: Arc<TokenStore>,
    pub config: Arc<Config>,
    pub settings: Arc<Settings>,
    /// The chapter pages, per client address.
    pub pages: Arc<RateLimiter>,
}

impl AppState {
    pub fn new(db: Database, config: Config, settings: Settings) -> Self {
        Self {
            db,
            tokens: Arc::new(TokenStore::default()),
            config: Arc::new(config),
            settings: Arc::new(settings),
            pages: Arc::new(RateLimiter::pages()),
        }
    }
}
