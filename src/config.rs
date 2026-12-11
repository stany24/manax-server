use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use crate::address::Network;

#[derive(Debug, Clone)]
pub struct Config {
    /// Holds the database and the log files; series files live in the save points.
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    /// The reverse proxies whose `X-Forwarded-For` is trusted, loopback aside: `MANAX_KNOWN_PROXIES` (addresses) and
    /// `MANAX_KNOWN_NETWORKS` (CIDR), comma-separated. Only list your own: a trusted address can claim to be any client.
    pub trusted_proxies: Vec<Network>,
    /// `MANAX_ENVIRONMENT=Development` (the C# `ASPNETCORE_ENVIRONMENT`): serves the OpenAPI document and its docs UI.
    pub development: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let data_dir = std::env::var_os("MANAX_DATA_DIR").map_or_else(|| PathBuf::from("data"), PathBuf::from);
        let listen = std::env::var("MANAX_LISTEN")
            .unwrap_or_else(|_| "0.0.0.0:5246".into())
            .parse()
            .map_err(|e| format!("MANAX_LISTEN: {e}"))?;
        let mut trusted_proxies = list("MANAX_KNOWN_PROXIES", |proxy| {
            proxy
                .parse::<IpAddr>()
                .map(Network::host)
                .map_err(|e| format!("{proxy}: {e}"))
        })?;
        trusted_proxies.extend(list("MANAX_KNOWN_NETWORKS", str::parse::<Network>)?);
        let development =
            std::env::var("MANAX_ENVIRONMENT").is_ok_and(|value| value.eq_ignore_ascii_case("Development"));
        Ok(Self {
            data_dir,
            listen,
            trusted_proxies,
            development,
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
