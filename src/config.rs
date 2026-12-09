use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// Holds the database and the log files; series files live in the save points.
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    /// Hides the series rated above a user's age rating.
    pub age_rating: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let data_dir = std::env::var_os("MANAX_DATA_DIR").map_or_else(|| PathBuf::from("data"), PathBuf::from);
        let listen = std::env::var("MANAX_LISTEN")
            .unwrap_or_else(|_| "0.0.0.0:5246".into())
            .parse()
            .map_err(|e| format!("MANAX_LISTEN: {e}"))?;
        let age_rating = match std::env::var("MANAX_AGE_RATING").as_deref() {
            Err(_) | Ok("1" | "true") => true,
            Ok("0" | "false") => false,
            Ok(other) => return Err(format!("MANAX_AGE_RATING: expected true or false, got {other}")),
        };
        Ok(Self {
            data_dir,
            listen,
            age_rating,
        })
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("manax.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
}
