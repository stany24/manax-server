use std::sync::Arc;

use crate::auth::tokens::TokenStore;
use crate::config::Config;
use crate::db::Database;

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub tokens: Arc<TokenStore>,
    pub config: Arc<Config>,
}

impl AppState {
    pub fn new(db: Database, config: Config) -> Self {
        Self {
            db,
            tokens: Arc::new(TokenStore::default()),
            config: Arc::new(config),
        }
    }
}
