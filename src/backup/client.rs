//! The main server's side of the library's `backup` protocol: HTTP/1.1 over TLS, the certificate trusted by its
//! fingerprint alone.

use std::io::SeekFrom;
use std::time::Duration;

use axum::body::{Body, Bytes};
use hyper::{Method, header};
use manax_library::backup::client::{ClientError, Connection, read_all, target};
use manax_library::backup::{
    DATABASE, FILES, FileNameDto, INVENTORY, InventoryDto, RETENTION, RetentionDto, SendFileDto, SendSnapshotDto,
    UPLOADS,
};
use manax_library::dto::backup::BackupError;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::Target;

/// For an answer, a send's content aside.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// A send slower than this is given up, and resumed later.
const SLOWEST_SEND: u64 = 100_000;
/// Read from the disk at once: each read goes through a blocking thread, too dear for the 4 KiB of the default.
const SEND_CHUNK: usize = 256 * 1024;
/// Some 200 bytes a file held.
const ANSWER_LIMIT: usize = 256 * 1024 * 1024;

/// What went wrong with a call: the library's [`ClientError`], told apart by what it means for the pass.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct Failure(#[from] ClientError);

impl Failure {
    pub fn local(error: impl std::fmt::Display) -> Self {
        Self(ClientError::local(error))
    }

    pub fn code(&self) -> BackupError {
        self.0.code()
    }

    /// Whether nothing else would get through either.
    pub fn ends_the_pass(&self) -> bool {
        !matches!(self.code(), BackupError::Other)
    }
}

pub struct Client {
    address: String,
    key: String,
    fingerprint: String,
    /// The connection kept open between requests.
    connection: Option<Connection<Body>>,
}

impl Client {
    pub fn new(target: &Target) -> Result<Self, Failure> {
        Ok(Self {
            address: target.address.clone(),
            key: target.key.clone(),
            fingerprint: target.fingerprint.clone(),
            connection: None,
        })
    }

    /// The kept connection, or a new one when there is none or the server closed it.
    async fn open(&mut self) -> Result<Connection<Body>, Failure> {
        match self.connection.take().filter(|connection| !connection.is_closed()) {
            Some(connection) => Ok(connection),
            None => Ok(Connection::connect(&self.address, &self.key, &self.fingerprint).await?),
        }
    }

    /// The answer to a request, on `connection`, kept for the next one when it succeeded.
    async fn send(
        &mut self,
        mut connection: Connection<Body>,
        method: Method,
        target: &str,
        length: u64,
        body: Body,
        wait: Duration,
    ) -> Result<Bytes, Failure> {
        let request = hyper::Request::builder()
            .method(method)
            .uri(target)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, length);
        let answer = connection.send(request, body, wait).await?;
        let body = read_all(answer.into_body(), ANSWER_LIMIT, ANSWER_TIMEOUT).await?;
        self.connection = Some(connection);
        Ok(body)
    }

    /// A request whose body can be sent again: tried on a new connection when the kept one is found closed.
    async fn request(&mut self, method: Method, target: &str, body: &str) -> Result<Bytes, Failure> {
        let length = body.len() as u64;
        if let Some(connection) = self.connection.take().filter(|connection| !connection.is_closed()) {
            let body = Body::from(body.to_owned());
            let sent = self
                .send(connection, method.clone(), target, length, body, ANSWER_TIMEOUT)
                .await;
            if !matches!(sent, Err(Failure(ClientError::Unreachable(_)))) {
                return sent;
            }
        }
        let connection = self.open().await?;
        let body = Body::from(body.to_owned());
        self.send(connection, method, target, length, body, ANSWER_TIMEOUT)
            .await
    }

    async fn json(&mut self, target: &str) -> Result<Value, Failure> {
        let body = self.request(Method::GET, target, "").await?;
        serde_json::from_slice(&body).map_err(Failure::local)
    }

    pub async fn inventory(&mut self) -> Result<InventoryDto, Failure> {
        let body = self.request(Method::GET, INVENTORY, "").await?;
        serde_json::from_slice(&body).map_err(Failure::local)
    }

    /// How much is held of a send of this content. Also how the server is asked whether it is still there.
    pub async fn received(&mut self, sha256: &str) -> Result<u64, Failure> {
        let held = self.json(&format!("{UPLOADS}/{sha256}")).await?;
        held["received"]
            .as_u64()
            .ok_or_else(|| Failure::local("an answer without `received`"))
    }

    pub async fn set_retention(&mut self, days: u32) -> Result<(), Failure> {
        let body = serde_json::to_string(&RetentionDto { days }).map_err(Failure::local)?;
        self.request(Method::PUT, RETENTION, &body).await.map(drop)
    }

    pub async fn delete_file(&mut self, name: &FileNameDto) -> Result<(), Failure> {
        let target = target(FILES, name)?;
        self.request(Method::DELETE, &target, "").await.map(drop)
    }

    /// Sends `content`, the whole of what `target_of` names by `sha256`, from where the last send of it stopped.
    async fn upload(
        &mut self,
        target_of: impl FnOnce(u64) -> Result<String, ClientError>,
        content: std::fs::File,
        size: u64,
        sha256: &str,
    ) -> Result<(), Failure> {
        let offset = self.received(sha256).await?.min(size);
        let target = target_of(offset)?;
        let mut content = tokio::fs::File::from_std(content);
        content.seek(SeekFrom::Start(offset)).await.map_err(Failure::local)?;
        let length = size - offset;
        let body = Body::from_stream(ReaderStream::with_capacity(content.take(length), SEND_CHUNK));
        let connection = self.open().await?;
        let wait = ANSWER_TIMEOUT + Duration::from_secs(length / SLOWEST_SEND);
        self.send(connection, Method::PUT, &target, length, body, wait)
            .await
            .map(drop)
    }

    pub async fn send_file(&mut self, mut file: SendFileDto, content: std::fs::File) -> Result<(), Failure> {
        let (size, sha256) = (file.size, file.sha256.clone());
        let target_of = move |offset| {
            file.offset = offset;
            target(FILES, &file)
        };
        self.upload(target_of, content, size, &sha256).await
    }

    pub async fn send_snapshot(
        &mut self,
        mut snapshot: SendSnapshotDto,
        content: std::fs::File,
    ) -> Result<(), Failure> {
        let (size, sha256) = (snapshot.size, snapshot.sha256.clone());
        let target_of = move |offset| {
            snapshot.offset = offset;
            target(DATABASE, &snapshot)
        };
        self.upload(target_of, content, size, &sha256).await
    }
}
