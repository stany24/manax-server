//! The HTTP listener, in place of `axum::serve`, which sets no timer and no limit: a client sending its headers a byte
//! at a time, or keeping connections open without end, would hold the server's sockets (slowloris).
//!
//! A connection holds its place from its accept until its last request, or its upgrade: a WebSocket then counts only
//! against its user's connections ([`crate::hub`]).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::Request;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use manax_library::logging::LogName;
use tokio::io::{AsyncReadExt, join};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tower::ServiceExt;

use crate::address::{Network, is_proxy};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For the headers of a request, from the first bytes of the connection or the end of its previous request: a
    /// keep-alive connection left idle closes after it too. Those first bytes have as long to come.
    pub header_read_timeout: Duration,
    /// Open at once; past it, the next connection waits to be accepted.
    pub max_connections: usize,
    /// Open at once from one peer address; past it, a new one is closed at once. Loopback and the trusted proxies,
    /// which carry the connections of many clients, are not counted.
    pub max_connections_per_address: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read_timeout: Duration::from_secs(30),
            max_connections: 1024,
            max_connections_per_address: 64,
        }
    }
}

/// An HTTP/2 connection is pinged this often, and closed when a ping goes unanswered for `H2_PING_TIMEOUT`.
const H2_PING_INTERVAL: Duration = Duration::from_secs(30);
const H2_PING_TIMEOUT: Duration = Duration::from_secs(20);

/// Serves `app` until `shutdown` completes, then lets the open connections finish their requests (HTTP/1 keep-alive
/// connections close after the current one).
pub async fn serve(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    trusted: Vec<Network>,
    shutdown: impl Future<Output = ()> + Send,
) -> io::Result<()> {
    let open = Arc::new(Semaphore::new(limits.max_connections));
    let per_address = Arc::new(PerAddress::new(limits.max_connections_per_address));
    let (closing, closed) = watch::channel(());
    let mut shutdown = pin!(shutdown);
    loop {
        let place = tokio::select! {
            place = open.clone().acquire_owned() => place.expect("the semaphore is never closed"),
            () = &mut shutdown => break,
        };
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    accept_failed(error).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let slot = if is_proxy(peer.ip(), &trusted) {
            None
        } else {
            match per_address.take(peer.ip()) {
                Some(slot) => Some(slot),
                None => {
                    tracing::debug!(
                        "Connection from {} refused: {} open already",
                        LogName::address(peer.ip().to_string()),
                        limits.max_connections_per_address
                    );
                    continue;
                }
            }
        };
        let app = app.clone();
        let closed = closed.clone();
        tokio::spawn(async move {
            let _held = (place, slot);
            connection(stream, peer, app, limits, closed).await;
        });
    }
    drop(listener);
    drop(closed);
    let _ = closing.send(());
    closing.closed().await;
    Ok(())
}

/// Sent first by an HTTP/2 client.
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Reads until HTTP/1 can be told from HTTP/2, or the client closes. hyper-util tells them apart as well, but with no
/// time limit: its header-read timeout only starts after.
async fn first_bytes(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut read = [0; H2_PREFACE.len()];
    let mut filled = 0;
    while filled < read.len() && H2_PREFACE.starts_with(&read[..filled]) {
        match stream.read(&mut read[filled..]).await? {
            0 => break,
            count => filled += count,
        }
    }
    Ok(read[..filled].to_vec())
}

async fn connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    app: Router,
    limits: Limits,
    mut closing: watch::Receiver<()>,
) {
    let first = tokio::select! {
        first = tokio::time::timeout(limits.header_read_timeout, first_bytes(&mut stream)) => first,
        // No request was begun.
        _ = closing.changed() => return,
    };
    let Ok(Ok(first)) = first else {
        tracing::trace!("connection ended before its first request");
        return;
    };
    let (reader, writer) = stream.into_split();
    let stream = join(io::Cursor::new(first).chain(reader), writer);
    let service = app.map_request(move |request: Request<Incoming>| {
        let mut request = request.map(Body::new);
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(H2_PING_INTERVAL)
        .keep_alive_timeout(H2_PING_TIMEOUT)
        // WebSockets over HTTP/2.
        .enable_connect_protocol();
    let mut served =
        pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(service)));
    tokio::select! {
        result = served.as_mut() => return ended(result),
        // Sent, or the server gone.
        _ = closing.changed() => served.as_mut().graceful_shutdown(),
    }
    ended(served.await);
}

fn ended(result: Result<(), Box<dyn std::error::Error + Send + Sync>>) {
    if let Err(error) = result {
        tracing::trace!("connection ended: {error}");
    }
}

/// As `axum::serve`: a refused or reset connection is skipped; anything else, as too many open files, waits a second.
async fn accept_failed(error: io::Error) {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(%error, "accept failed");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// The connections open per peer address.
#[derive(Debug)]
pub struct PerAddress {
    max: usize,
    open: Mutex<HashMap<IpAddr, usize>>,
}

/// One connection of an address, given back when dropped.
#[derive(Debug)]
pub struct Slot {
    owner: Arc<PerAddress>,
    address: IpAddr,
}

impl PerAddress {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            open: Mutex::default(),
        }
    }

    /// A slot for one more connection of `address`, or None when it has `max` open.
    pub fn take(self: &Arc<Self>, address: IpAddr) -> Option<Slot> {
        let address = address.to_canonical();
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let count = open.entry(address).or_insert(0);
        if *count >= self.max {
            return None;
        }
        *count += 1;
        Some(Slot {
            owner: self.clone(),
            address,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.owner.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = open.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.address);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_holds_at_most_its_slots_until_they_are_dropped() {
        let per_address = Arc::new(PerAddress::new(2));
        let (one, other) = (IpAddr::from([10, 0, 0, 1]), IpAddr::from([10, 0, 0, 2]));
        let first = per_address.take(one).unwrap();
        let _second = per_address.take(one).unwrap();
        assert!(per_address.take(one).is_none());
        assert!(per_address.take(other).is_some());
        drop(first);
        assert!(per_address.take(one).is_some());
    }

    #[test]
    fn a_dropped_last_slot_forgets_the_address() {
        let per_address = Arc::new(PerAddress::new(1));
        let address = IpAddr::from([10, 0, 0, 1]);
        drop(per_address.take(address));
        assert!(per_address.open.lock().unwrap().is_empty());
    }
}
