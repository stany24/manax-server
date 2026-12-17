//! The copy of this server on the backup server: its settings and where the copy stands. [`sync`] makes the copy,
//! [`journal`] holds what is left to copy, [`client`] talks the library's `backup` protocol.

pub mod client;
pub mod journal;
pub mod sync;

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use manax_library::backup::is_sha256;
use manax_library::dto::backup::{BackupError, BackupSettingsDto, BackupSettingsUpdateDto, BackupStatusDto};
use manax_library::dto::date;
use serde_json::{Value, json};
use tokio::sync::Notify;

/// The backup server to push to.
#[derive(Clone)]
pub struct Target {
    pub address: String,
    pub key: String,
    /// Lowercase hexadecimal.
    pub fingerprint: String,
    pub retention_days: u32,
}

#[derive(Clone, Default)]
struct Current {
    target: Option<Target>,
    last_complete_copy: Option<DateTime<Utc>>,
    reachable: bool,
    /// The first of the failed passes since the last that worked.
    unreachable_since: Option<DateTime<Utc>>,
    last_error: Option<BackupError>,
}

struct Inner {
    /// `backup.json` of the data folder, readable by the server alone: it holds the key. Never copied.
    path: PathBuf,
    current: Mutex<Current>,
    changed: Notify,
}

#[derive(Clone)]
pub struct Backup(Arc<Inner>);

impl Backup {
    /// An unreadable file is logged and leaves the backup off.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("backup.json");
        let current = match std::fs::read(&path) {
            Ok(bytes) => parse(&bytes).unwrap_or_else(|| {
                tracing::error!("backup.json is unreadable: nothing is backed up until the settings are set again");
                Current::default()
            }),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::error!(%error, "cannot read backup.json");
                }
                Current::default()
            }
        };
        Self(Arc::new(Inner {
            path,
            current: Mutex::new(current),
            changed: Notify::new(),
        }))
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.0.current.lock().unwrap()
    }

    pub fn target(&self) -> Option<Target> {
        self.current().target.clone()
    }

    pub fn settings(&self) -> Option<BackupSettingsDto> {
        self.target().map(|target| BackupSettingsDto {
            address: target.address,
            fingerprint: target.fingerprint,
            retention_days: target.retention_days,
        })
    }

    /// Blocking. False when the settings are not valid: nothing changes.
    pub fn set(&self, update: BackupSettingsUpdateDto) -> io::Result<bool> {
        let mut current = self.current();
        let kept = current.target.as_ref().map(|target| target.key.clone());
        let Some(target) = validated(update, kept) else {
            return Ok(false);
        };
        let same_server = current
            .target
            .as_ref()
            .is_some_and(|previous| previous.address == target.address && previous.fingerprint == target.fingerprint);
        let next = Current {
            target: Some(target),
            last_complete_copy: current.last_complete_copy.filter(|_| same_server),
            ..Current::default()
        };
        save(&self.0.path, &next)?;
        *current = next;
        drop(current);
        self.0.changed.notify_one();
        Ok(true)
    }

    /// Blocking.
    pub fn remove(&self) -> io::Result<()> {
        let mut current = self.current();
        match std::fs::remove_file(&self.0.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        *current = Current::default();
        drop(current);
        self.0.changed.notify_one();
        Ok(())
    }

    /// Ends once the settings are changed.
    async fn changed(&self) {
        self.0.changed.notified().await;
    }

    pub fn status(&self, pending_changes: u64) -> BackupStatusDto {
        let current = self.current();
        BackupStatusDto {
            reachable: current.reachable,
            unreachable_since: current.unreachable_since,
            last_complete_copy: current.last_complete_copy,
            // Nothing is waiting for a backup server that is not there.
            pending_changes: if current.target.is_some() { pending_changes } else { 0 },
            last_error: current.last_error,
        }
    }

    fn report(&self, reachable: bool, last_error: Option<BackupError>) {
        let mut current = self.current();
        current.reachable = reachable;
        current.unreachable_since = (!reachable).then(|| current.unreachable_since.unwrap_or_else(Utc::now));
        current.last_error = last_error;
    }

    /// Something got through, in a pass still running: a first copy lasts long, and its end is not waited for to say the
    /// server is back. An error told while it was reachable stays until the pass ends.
    fn reached(&self) {
        let mut current = self.current();
        if !current.reachable {
            current.reachable = true;
            current.unreachable_since = None;
            current.last_error = None;
        }
    }

    /// `stored` writes the date to the file too, for the next start.
    fn completed(&self, stored: bool) {
        let mut current = self.current();
        if current.target.is_none() {
            return;
        }
        let first = current.last_complete_copy.is_none();
        current.last_complete_copy = Some(Utc::now());
        if (stored || first)
            && let Err(error) = save(&self.0.path, &current)
        {
            tracing::warn!(%error, "cannot write backup.json");
        }
    }
}

fn validated(update: BackupSettingsUpdateDto, kept: Option<String>) -> Option<Target> {
    let address = update.address.trim().to_owned();
    let (host, port) = address.rsplit_once(':')?;
    let fingerprint: String = update
        .fingerprint
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let key = update.key.map(|key| key.trim().to_owned()).or(kept)?;
    let valid = !host.is_empty()
        && !address.contains(|c: char| c.is_whitespace() || c.is_control() || c == '/' || c == '@')
        && port.parse::<u16>().is_ok_and(|port| port > 0)
        && is_sha256(&fingerprint)
        && !key.is_empty()
        && key.chars().all(|c| c.is_ascii_graphic())
        && update.retention_days > 0;
    valid.then_some(Target {
        address,
        key,
        fingerprint,
        retention_days: update.retention_days,
    })
}

fn parse(bytes: &[u8]) -> Option<Current> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let text = |name: &str| value.get(name)?.as_str().map(str::to_owned);
    let update = BackupSettingsUpdateDto {
        address: text("address")?,
        key: Some(text("key")?),
        fingerprint: text("fingerprint")?,
        retention_days: u32::try_from(value.get("retentionDays")?.as_u64()?).ok()?,
    };
    Some(Current {
        target: Some(validated(update, None)?),
        last_complete_copy: text("lastCompleteCopy").and_then(|text| date::parse(&text).ok()),
        ..Current::default()
    })
}

/// Written aside then renamed, private from its creation.
fn save(path: &Path, current: &Current) -> io::Result<()> {
    let Some(target) = &current.target else {
        return Ok(());
    };
    let json = json!({
        "address": target.address,
        "key": target.key,
        "fingerprint": target.fingerprint,
        "retentionDays": target.retention_days,
        "lastCompleteCopy": current.last_complete_copy.map(|date| date.to_rfc3339()),
    });
    let partial = path.with_extension("json.partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&partial)?.write_all(json.to_string().as_bytes())?;
    std::fs::rename(&partial, path)
}
