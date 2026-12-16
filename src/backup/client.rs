//! The main server's side of the library's `backup` protocol: HTTP/1.1 over TLS, the certificate trusted by its
//! fingerprint alone.

use std::io::{self, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use hyper::client::conn::http1::{self, SendRequest};
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use manax_library::backup::{
    DATABASE, FILES, FileNameDto, INVENTORY, InventoryDto, PROTOCOL_VERSION, RETENTION, RetentionDto, SendFileDto,
    SendSnapshotDto, UPLOADS, VERSION_HEADER,
};
use manax_library::dto::backup::BackupError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use tokio_util::io::ReaderStream;

use super::Target;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// For an answer, a send's content aside.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// A send slower than this is given up, and resumed later.
const SLOWEST_SEND: u64 = 100_000;
/// Some 200 bytes a file held.
const ANSWER_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("the backup server cannot be reached: {0}")]
    Unreachable(String),
    #[error("the certificate of the backup server does not have the fingerprint of the settings")]
    Fingerprint,
    #[error("the backup server answered {0}")]
    Refused(StatusCode),
    #[error("{0}")]
    Local(String),
}

impl Failure {
    pub fn local(error: impl std::fmt::Display) -> Self {
        Self::Local(error.to_string())
    }

    pub fn code(&self) -> BackupError {
        match self {
            Self::Unreachable(_) => BackupError::Unreachable,
            Self::Fingerprint => BackupError::WrongFingerprint,
            Self::Refused(StatusCode::UNAUTHORIZED) => BackupError::WrongKey,
            Self::Refused(StatusCode::UPGRADE_REQUIRED) => BackupError::WrongVersion,
            Self::Refused(StatusCode::INSUFFICIENT_STORAGE) => BackupError::NoSpace,
            Self::Refused(_) | Self::Local(_) => BackupError::Other,
        }
    }

    /// Whether nothing else would get through either.
    pub fn ends_the_pass(&self) -> bool {
        !matches!(self.code(), BackupError::Other)
    }
}

fn unreachable(error: impl std::fmt::Display) -> Failure {
    Failure::Unreachable(error.to_string())
}

#[derive(Debug)]
struct Fingerprint {
    expected: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Fingerprint {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if hex(&Sha256::digest(certificate)) == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub struct Client {
    address: String,
    key: String,
    tls: TlsConnector,
    /// The connection kept open between requests.
    connection: Option<SendRequest<Body>>,
}

impl Client {
    pub fn new(target: &Target) -> Result<Self, Failure> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let verifier = Arc::new(Fingerprint {
            expected: target.fingerprint.clone(),
            provider: provider.clone(),
        });
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(Failure::local)?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(Self {
            address: target.address.clone(),
            key: target.key.clone(),
            tls: TlsConnector::from(Arc::new(tls)),
            connection: None,
        })
    }

    async fn connect(&self) -> Result<SendRequest<Body>, Failure> {
        let connecting = async {
            let stream = TcpStream::connect(&self.address).await.map_err(unreachable)?;
            // The fingerprint names the server, not this.
            let name = ServerName::try_from("manax-backup").map_err(Failure::local)?;
            let stream = self.tls.connect(name, stream).await.map_err(handshake_failure)?;
            let (sender, connection) = http1::handshake(TokioIo::new(stream)).await.map_err(unreachable)?;
            // Ends with the sender; its errors reach the requests.
            tokio::spawn(connection);
            Ok(sender)
        };
        tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .map_err(unreachable)?
    }

    /// The answer to a request, on `sender`, kept for the next one when it succeeded.
    async fn send(
        &mut self,
        mut sender: SendRequest<Body>,
        method: Method,
        target: &str,
        length: u64,
        body: Body,
        wait: Duration,
    ) -> Result<Bytes, Failure> {
        let request = Request::builder()
            .method(method)
            .uri(target)
            .header(header::HOST, &self.address)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.key))
            .header(VERSION_HEADER, PROTOCOL_VERSION.to_string())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, length)
            .body(body)
            .map_err(Failure::local)?;
        let answering = async {
            sender.ready().await.map_err(unreachable)?;
            let answer = sender.send_request(request).await.map_err(unreachable)?;
            let status = answer.status();
            let body = axum::body::to_bytes(Body::new(answer.into_body()), ANSWER_LIMIT)
                .await
                .map_err(unreachable)?;
            Ok::<_, Failure>((status, body))
        };
        let (status, body) = tokio::time::timeout(wait, answering).await.map_err(unreachable)??;
        if !status.is_success() {
            return Err(Failure::Refused(status));
        }
        self.connection = Some(sender);
        Ok(body)
    }

    /// A request whose body can be sent again: tried on a new connection when the kept one is found closed.
    async fn request(&mut self, method: Method, target: &str, body: &str) -> Result<Bytes, Failure> {
        let length = body.len() as u64;
        if let Some(sender) = self.connection.take().filter(|sender| !sender.is_closed()) {
            let body = Body::from(body.to_owned());
            let sent = self
                .send(sender, method.clone(), target, length, body, ANSWER_TIMEOUT)
                .await;
            if !matches!(sent, Err(Failure::Unreachable(_))) {
                return sent;
            }
        }
        let sender = self.connect().await?;
        let body = Body::from(body.to_owned());
        self.send(sender, method, target, length, body, ANSWER_TIMEOUT).await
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
        let target = format!("{FILES}?{}", query(serde_json::to_value(name))?);
        self.request(Method::DELETE, &target, "").await.map(drop)
    }

    /// Sends `content`, the whole of what `query` names by `sha256`, from where the last send of it stopped.
    async fn upload(
        &mut self,
        path: &str,
        query_of: impl FnOnce(u64) -> Result<String, Failure>,
        content: std::fs::File,
        size: u64,
        sha256: &str,
    ) -> Result<(), Failure> {
        let offset = self.received(sha256).await?.min(size);
        let target = format!("{path}?{}", query_of(offset)?);
        let mut content = tokio::fs::File::from_std(content);
        content.seek(SeekFrom::Start(offset)).await.map_err(Failure::local)?;
        let length = size - offset;
        let body = Body::from_stream(ReaderStream::new(content.take(length)));
        let sender = match self.connection.take().filter(|sender| !sender.is_closed()) {
            Some(sender) => sender,
            None => self.connect().await?,
        };
        let wait = ANSWER_TIMEOUT + Duration::from_secs(length / SLOWEST_SEND);
        self.send(sender, Method::PUT, &target, length, body, wait)
            .await
            .map(drop)
    }

    pub async fn send_file(&mut self, mut file: SendFileDto, content: std::fs::File) -> Result<(), Failure> {
        let (size, sha256) = (file.size, file.sha256.clone());
        let query_of = move |offset| {
            file.offset = offset;
            query(serde_json::to_value(&file))
        };
        self.upload(FILES, query_of, content, size, &sha256).await
    }

    pub async fn send_snapshot(
        &mut self,
        mut snapshot: SendSnapshotDto,
        content: std::fs::File,
    ) -> Result<(), Failure> {
        let (size, sha256) = (snapshot.size, snapshot.sha256.clone());
        let query_of = move |offset| {
            snapshot.offset = offset;
            query(serde_json::to_value(&snapshot))
        };
        self.upload(DATABASE, query_of, content, size, &sha256).await
    }
}

/// A refused certificate tells the fingerprint from a server that is not there.
fn handshake_failure(error: io::Error) -> Failure {
    let refused = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<TlsError>())
        .is_some_and(|inner| matches!(inner, TlsError::InvalidCertificate(_)));
    if refused {
        Failure::Fingerprint
    } else {
        unreachable(error)
    }
}

/// The flat structs of the protocol as a query string, nulls left out.
fn query(value: serde_json::Result<Value>) -> Result<String, Failure> {
    let Value::Object(fields) = value.map_err(Failure::local)? else {
        return Err(Failure::local("a query must be a struct"));
    };
    let pairs: Vec<String> = fields
        .iter()
        .filter_map(|(name, value)| match value {
            Value::Null => None,
            Value::String(text) => Some(format!("{name}={}", encode(text))),
            other => Some(format!("{name}={}", encode(&other.to_string()))),
        })
        .collect();
    Ok(pairs.join("&"))
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_percent_encoded_and_leaves_nulls_out() {
        let name = FileNameDto {
            save_point: None,
            path: "a b/é&=.cbz".into(),
        };
        assert_eq!(
            query(serde_json::to_value(&name)).unwrap(),
            "path=a%20b%2F%C3%A9%26%3D.cbz"
        );
    }
}
