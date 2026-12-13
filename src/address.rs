//! The address of the client. Behind a reverse proxy every request comes from the proxy, so all users would share one
//! rate limit and one login lockout: the address the proxy forwards in `X-Forwarded-For` is used instead. It is only
//! trusted from loopback and the proxies of the configuration; trusted from anyone, it could be forged to dodge both.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::HeaderMap;
use axum::http::request::Parts;

use crate::error::ApiError;
use crate::state::AppState;

const FORWARDED_FOR: &str = "x-forwarded-for";

/// The address of the client of a request: the peer's, or the one a trusted proxy forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAddress(pub IpAddr);

impl FromRequestParts<AppState> for ClientAddress {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let ConnectInfo(peer) = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .map_err(|error| {
                tracing::error!(%error, "no peer address");
                ApiError::internal()
            })?;
        Ok(Self(resolve(peer.ip(), &parts.headers, &state.config.trusted_proxies)))
    }
}

/// The client behind `peer`. As ASP.NET does by default, only the last hop of `X-Forwarded-For` is taken: the one the
/// trusted proxy added. A header that cannot be read leaves the peer.
pub fn resolve(peer: IpAddr, headers: &HeaderMap, trusted: &[Network]) -> IpAddr {
    let peer = peer.to_canonical();
    if !is_proxy(peer, trusted) {
        return peer;
    }
    headers
        .get_all(FORWARDED_FOR)
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|hop| parse_hop(hop.trim()))
        .map_or(peer, |address| address.to_canonical())
}

/// Whether `peer` is loopback or a trusted proxy, whose connections carry those of other clients.
pub fn is_proxy(peer: IpAddr, trusted: &[Network]) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback() || trusted.iter().any(|network| network.contains(peer))
}

// An address, with or without its port.
fn parse_hop(hop: &str) -> Option<IpAddr> {
    hop.parse()
        .ok()
        .or_else(|| hop.parse::<SocketAddr>().ok().map(|address| address.ip()))
}

/// A network in CIDR notation (`172.16.0.0/12`), or a single address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    pub fn host(address: IpAddr) -> Self {
        let address = address.to_canonical();
        let prefix = if address.is_ipv4() { 32 } else { 128 };
        Self { address, prefix }
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        match (self.address, address.to_canonical()) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for Network {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = text
            .split_once('/')
            .ok_or_else(|| format!("{text}: expected address/prefix"))?;
        let address: IpAddr = address.parse().map_err(|e| format!("{text}: {e}"))?;
        let prefix: u8 = prefix.parse().map_err(|e| format!("{text}: {e}"))?;
        let host = Self::host(address);
        // An IPv4-mapped IPv6 network is the IPv4 network it maps.
        let prefix = match (address, host.address) {
            (IpAddr::V6(_), IpAddr::V4(_)) => prefix.checked_sub(96),
            _ => Some(prefix),
        }
        .filter(|prefix| *prefix <= host.prefix)
        .ok_or_else(|| format!("{text}: prefix out of range"))?;
        Ok(Self { prefix, ..host })
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn forwarded(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(FORWARDED_FOR, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn networks_contain_their_addresses() {
        let network: Network = "172.16.0.0/12".parse().unwrap();
        assert!(network.contains(ip("172.31.255.1")));
        assert!(network.contains(ip("::ffff:172.20.0.1")));
        assert!(!network.contains(ip("172.32.0.1")));
        assert!(!network.contains(ip("fd00::1")));

        let v6: Network = "fd00::/8".parse().unwrap();
        assert!(v6.contains(ip("fdab::1")));
        assert!(!v6.contains(ip("fe80::1")));

        assert!("0.0.0.0/0".parse::<Network>().unwrap().contains(ip("8.8.8.8")));
        assert!(Network::host(ip("10.0.0.1")).contains(ip("10.0.0.1")));
        assert!(!Network::host(ip("10.0.0.1")).contains(ip("10.0.0.2")));
        assert_eq!(
            "::ffff:10.0.0.0/104".parse::<Network>().unwrap(),
            "10.0.0.0/8".parse().unwrap()
        );

        for invalid in [
            "10.0.0.0",
            "10.0.0.0/33",
            "fd00::/129",
            "nope/8",
            "10.0.0.0/x",
            "::ffff:10.0.0.0/90",
        ] {
            assert!(invalid.parse::<Network>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn only_trusted_peers_forward_an_address() {
        let headers = forwarded(&["203.0.113.9"]);
        let trusted = ["192.168.1.0/24".parse().unwrap()];
        assert_eq!(resolve(ip("127.0.0.1"), &headers, &[]), ip("203.0.113.9"));
        assert_eq!(resolve(ip("::1"), &headers, &[]), ip("203.0.113.9"));
        assert_eq!(resolve(ip("192.168.1.10"), &headers, &trusted), ip("203.0.113.9"));
        assert_eq!(
            resolve(ip("::ffff:192.168.1.10"), &headers, &trusted),
            ip("203.0.113.9")
        );
        assert_eq!(resolve(ip("192.168.2.10"), &headers, &trusted), ip("192.168.2.10"));
        assert_eq!(
            resolve(ip("::ffff:192.168.2.10"), &headers, &trusted),
            ip("192.168.2.10")
        );
    }

    #[test]
    fn the_last_hop_is_taken() {
        let peer = ip("127.0.0.1");
        assert_eq!(
            resolve(peer, &forwarded(&["10.0.0.1, 203.0.113.9"]), &[]),
            ip("203.0.113.9")
        );
        assert_eq!(
            resolve(peer, &forwarded(&["10.0.0.1", "203.0.113.9"]), &[]),
            ip("203.0.113.9")
        );
        assert_eq!(resolve(peer, &forwarded(&["203.0.113.9:4000"]), &[]), ip("203.0.113.9"));
        assert_eq!(
            resolve(peer, &forwarded(&["[2001:db8::1]:4000"]), &[]),
            ip("2001:db8::1")
        );
        assert_eq!(
            resolve(peer, &forwarded(&["::ffff:203.0.113.9"]), &[]),
            ip("203.0.113.9")
        );
        assert_eq!(resolve(peer, &forwarded(&["203.0.113.9, unknown"]), &[]), peer);
        assert_eq!(resolve(peer, &forwarded(&[]), &[]), peer);
    }
}
