use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use crate::address::Network;

#[derive(Debug, Clone)]
pub struct Config {
    /// Holds the database and the log files; series files live in the save points.
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    /// Hides the series rated above a user's age rating.
    pub age_rating: bool,
    /// The reverse proxies whose `X-Forwarded-For` is trusted, loopback aside: `MANAX_KNOWN_PROXIES` (addresses) and
    /// `MANAX_KNOWN_NETWORKS` (CIDR), comma-separated. Only list your own: a trusted address can claim to be any client.
    pub trusted_proxies: Vec<Network>,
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
        let mut trusted_proxies = list("MANAX_KNOWN_PROXIES", |proxy| {
            proxy
                .parse::<IpAddr>()
                .map(Network::host)
                .map_err(|e| format!("{proxy}: {e}"))
        })?;
        trusted_proxies.extend(list("MANAX_KNOWN_NETWORKS", str::parse::<Network>)?);
        Ok(Self {
            data_dir,
            listen,
            age_rating,
            trusted_proxies,
        })
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("manax.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
}

fn list<T>(variable: &str, parse: impl Fn(&str) -> Result<T, String>) -> Result<Vec<T>, String> {
    std::env::var(variable)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| parse(item).map_err(|e| format!("{variable}: {e}")))
        .collect()
}
