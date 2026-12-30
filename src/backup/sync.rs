//! The copy, over two connections: one sends while the other waits for its file to be safe on the backup server's disk.
//! Each tick sends the database when its last snapshot is an hour old, then what [`journal`] holds. A full compare, on
//! every connection and every [`FULL_COMPARE`], notes everything there is here and there, so that it goes the same way.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use diesel::prelude::*;
use diesel::sql_types::Text;
use manax_library::backup::client::hex;
use manax_library::backup::{FileNameDto, SendFileDto, SendSnapshotDto};
use manax_library::dto::backup::BackupError;
use manax_library::logging::LogName;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Target;
use super::client::{Client, Failure};
use super::journal::{self, DATA};
use crate::data_folder::{self, DataFile};
use crate::db::DbError;
use crate::files::ChapterFile;
use crate::schema::{every_chapter, save_points, series};
use crate::state::AppState;

/// Between two looks at what changed.
const TICK: Duration = Duration::from_secs(30);
/// The longest wait before trying an unreachable server again; the first is a [`TICK`].
const LONGEST_RETRY: Duration = Duration::from_secs(5 * 60);
const FULL_COMPARE: Duration = Duration::from_secs(6 * 60 * 60);
const SNAPSHOT_AGE: TimeDelta = TimeDelta::hours(1);
/// How long a folder written to is waited for before it is left for the next tick.
const FOLDER_WAIT: Duration = Duration::from_millis(100);
/// Any hash: asking what is held of it tells that the server is there.
const PING: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The backup task, until `stop`. What a stop or a settings change interrupts is resumed by the next pass.
pub async fn run(state: AppState, stop: CancellationToken) {
    let work = async {
        let mut syncer = Syncer::new(state.clone());
        let mut retry = TICK;
        loop {
            let wait = tokio::select! {
                () = state.backup.changed() => {
                    syncer.disconnect();
                    retry = TICK;
                    continue;
                }
                passed = syncer.pass() => match passed {
                    Ok(()) => {
                        retry = TICK;
                        TICK
                    }
                    Err(_) => {
                        let wait = retry;
                        retry = (retry * 2).min(LONGEST_RETRY);
                        wait
                    }
                },
            };
            tokio::select! {
                () = state.backup.changed() => {
                    syncer.disconnect();
                    retry = TICK;
                }
                () = tokio::time::sleep(wait) => {}
            }
        }
    };
    tokio::select! {
        () = stop.cancelled() => {}
        () = work => {}
    }
}

/// A file as it is on one side.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Version {
    size: u64,
    modified: DateTime<Utc>,
}

type Held = BTreeMap<(i64, String), Version>;

/// What is known of the backup server while it stays reachable.
struct Session {
    /// The first alone asks and sends what is not a file.
    clients: [Client; 2],
    files: Held,
    last_snapshot: Option<DateTime<Utc>>,
    compared: Option<Instant>,
}

pub struct Syncer {
    state: AppState,
    session: Option<Session>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the connections of a pass share.
struct Work {
    /// `(id, save point, path)`: no two are of the same folder.
    entries: Mutex<std::vec::IntoIter<(i64, i64, String)>>,
    files: Mutex<Held>,
    sending: Contents,
}

/// The contents being sent, by hash: the backup server refuses a second send of one meanwhile.
#[derive(Default)]
struct Contents {
    sending: Mutex<HashSet<String>>,
    sent: Notify,
}

/// The only send of its content, until dropped.
struct Sending<'a> {
    contents: &'a Contents,
    sha256: String,
}

impl Contents {
    /// Waits for a send of the same content to end.
    async fn claim(&self, sha256: &str) -> Sending<'_> {
        loop {
            // Made before looking, so that an end in between is not missed.
            let sent = self.sent.notified();
            if lock(&self.sending).insert(sha256.to_owned()) {
                return Sending {
                    contents: self,
                    sha256: sha256.to_owned(),
                };
            }
            sent.await;
        }
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        lock(&self.contents.sending).remove(&self.sha256);
        self.contents.sent.notify_waiters();
    }
}

/// The error told of two: a missing save point before any other, else the first.
fn worst(first: Option<BackupError>, second: Option<BackupError>) -> Option<BackupError> {
    match second {
        Some(BackupError::SavePointMissing) => second,
        _ => first.or(second),
    }
}

fn id_of(save_point: Option<i64>) -> i64 {
    save_point.unwrap_or(DATA)
}

fn name_of(save_point: i64, path: &str) -> FileNameDto {
    FileNameDto {
        save_point: (save_point != DATA).then_some(save_point),
        path: path.to_owned(),
    }
}

impl Syncer {
    pub fn new(state: AppState) -> Self {
        Self { state, session: None }
    }

    /// Forgets the connection: the next pass compares everything.
    pub fn disconnect(&mut self) {
        self.session = None;
    }

    /// One tick. The error is that of a server that could not be worked with, to be tried again later; what only kept
    /// some files from being copied is told in the status.
    pub async fn pass(&mut self) -> Result<(), BackupError> {
        let Some(target) = self.state.backup.target() else {
            self.session = None;
            return Ok(());
        };
        match self.copy(&target).await {
            Ok(left) => {
                self.state.backup.report(true, left);
                Ok(())
            }
            Err(failure) => {
                tracing::warn!(%failure, "backup failed");
                self.session = None;
                let code = failure.code();
                self.state.backup.report(false, Some(code));
                Err(code)
            }
        }
    }

    async fn copy(&mut self, target: &Target) -> Result<Option<BackupError>, Failure> {
        let mut session = match self.session.take() {
            Some(mut session) => {
                session.clients[0].received(PING).await?;
                session
            }
            None => connect(target).await?,
        };
        let mut left = None;
        if session
            .last_snapshot
            .is_none_or(|taken| Utc::now() - taken >= SNAPSHOT_AGE)
            && let Err(failure) = self.snapshot(&mut session).await
        {
            if failure.ends_the_pass() {
                return Err(failure);
            }
            tracing::warn!(%failure, "backing up the database failed");
            left = Some(failure.code());
        }
        if session.compared.is_none_or(|at| at.elapsed() >= FULL_COMPARE) {
            self.note_everything(&session.files).await?;
            session.compared = Some(Instant::now());
        }
        let pending = self.state.db.run(|connection| journal::pending(connection)).await;
        let pending = pending.map_err(Failure::local)?;
        let worked = !pending.is_empty();
        let work = Work {
            entries: Mutex::new(pending.into_iter()),
            files: Mutex::new(std::mem::take(&mut session.files)),
            sending: Contents::default(),
        };
        let [first, second] = &mut session.clients;
        // A failure ending the pass drops the other's send, to be resumed.
        let (first, second) = tokio::try_join!(self.work(first, &work), self.work(second, &work))?;
        session.files = work.files.into_inner().unwrap_or_else(PoisonError::into_inner);
        left = worst(left, worst(first, second));
        let remaining = self
            .state
            .db
            .run(|connection| journal::count(connection).map_err(DbError::from));
        if left.is_none() && remaining.await.map_err(Failure::local)? == 0 {
            self.state.backup.completed(worked);
        }
        self.session = Some(session);
        Ok(left)
    }

    /// Copies entries over one connection until none is left. What kept some from being copied is the answer.
    async fn work(&self, client: &mut Client, work: &Work) -> Result<Option<BackupError>, Failure> {
        let mut left = None;
        loop {
            let next = lock(&work.entries).next();
            let Some((id, save_point, path)) = next else {
                return Ok(left);
            };
            match self.entry(client, work, save_point, &path).await {
                Ok(true) => {
                    let done = self.state.db.run(move |connection| journal::done(connection, id)).await;
                    done.map_err(Failure::local)?;
                }
                // Busy: the next tick.
                Ok(false) => {}
                Err(Skip::SavePointMissing) => left = Some(BackupError::SavePointMissing),
                Err(Skip::Failed(failure)) if failure.ends_the_pass() => return Err(failure),
                Err(Skip::Failed(failure)) => {
                    let path = LogName::path(path);
                    tracing::warn!(%failure, save_point, "backing up {path} failed");
                    left.get_or_insert(failure.code());
                }
            }
        }
    }

    async fn snapshot(&self, session: &mut Session) -> Result<(), Failure> {
        let path = self.state.config.data_dir.join("backup-snapshot.db");
        let into = path.clone();
        let taken = Utc::now();
        // A consistent copy, made by SQLite: the live file is never read.
        self.state
            .db
            .run(move |connection| -> Result<(), DbError> {
                remove(&into)?;
                diesel::sql_query("VACUUM INTO ?")
                    .bind::<Text, _>(into.to_string_lossy())
                    .execute(connection)?;
                Ok(())
            })
            .await
            .map_err(Failure::local)?;
        let read = read(path.clone()).await.map_err(Failure::local)?;
        let snapshot = SendSnapshotDto {
            taken,
            size: read.version.size,
            sha256: read.sha256,
            offset: 0,
        };
        let sent = session.clients[0].send_snapshot(snapshot, read.content).await;
        remove(&path).map_err(Failure::local)?;
        sent?;
        self.state.backup.reached();
        session.last_snapshot = Some(taken);
        Ok(())
    }

    /// The full compare: every serie folder, poster and file of the data folder, here or there.
    async fn note_everything(&self, files: &Held) -> Result<(), Failure> {
        let mut entries: BTreeSet<(i64, String)> =
            DataFile::FIXED.map(|file| (DATA, file.name())).into_iter().collect();
        for (save_point, path) in files.keys() {
            let parts = if *save_point == DATA { 2 } else { 1 };
            let folder: Vec<&str> = path.split('/').take(parts).collect();
            entries.insert((*save_point, folder.join("/")));
        }
        for id in data_folder::poster_owners(&self.state.config.data_dir).map_err(Failure::local)? {
            entries.insert((DATA, DataFile::PersonPoster(id).name()));
        }
        self.state
            .db
            .run(move |connection| -> Result<(), DbError> {
                let stored: Vec<(i64, i64)> = series::table
                    .select((series::save_point_id, series::id))
                    .load(connection)?;
                entries.extend(stored.into_iter().map(|(save_point, id)| (save_point, id.to_string())));
                connection.immediate_transaction(|connection| {
                    entries
                        .iter()
                        .try_for_each(|(save_point, path)| journal::add(connection, *save_point, path))
                })?;
                Ok(())
            })
            .await
            .map_err(Failure::local)
    }

    /// Where the files of `save_point` are, none when there is no such save point anymore. A folder gone, or emptied
    /// while series are stored in it (a disk unplugged, its mount point left), is missing and not to be mirrored.
    async fn root(&self, save_point: i64, held: bool) -> Result<Option<PathBuf>, Skip> {
        if save_point == DATA {
            return Ok(Some(self.state.config.data_dir.clone()));
        }
        let (path, stored) = self
            .state
            .db
            .run(move |connection| -> Result<_, DbError> {
                let path: Option<String> = save_points::table
                    .find(save_point)
                    .select(save_points::path)
                    .first(connection)
                    .optional()?;
                let stored: i64 = series::table
                    .filter(series::save_point_id.eq(save_point))
                    .count()
                    .get_result(connection)?;
                Ok((path, stored))
            })
            .await
            .map_err(Failure::local)?;
        let Some(path) = path.map(PathBuf::from) else {
            return Ok(None);
        };
        let Ok(mut entries) = std::fs::read_dir(&path) else {
            return Err(Skip::SavePointMissing);
        };
        if held && stored > 0 && entries.next().is_none() {
            return Err(Skip::SavePointMissing);
        }
        Ok(Some(path))
    }

    /// Makes the backup server hold what is at `path`. False when it is written to for now.
    async fn entry(&self, client: &mut Client, work: &Work, save_point: i64, path: &str) -> Result<bool, Skip> {
        let under = |held: &str| {
            held.strip_prefix(path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let (held, holds_save_point) = {
            let files = lock(&work.files);
            let held: HashSet<String> = files
                .keys()
                .filter(|(id, held)| *id == save_point && under(held))
                .map(|(_, held)| held.clone())
                .collect();
            (held, files.keys().any(|(id, _)| *id == save_point))
        };
        let root = self.root(save_point, holds_save_point).await?;

        // Listed with the folder held, so that nothing is half written. It is not held while the files are sent: they
        // are replaced by renaming, and an open one stays as it was.
        let mut serie = None;
        let mut poster = None;
        if save_point != DATA {
            if let Ok(id) = path.parse() {
                serie = self.state.serie_folders.try_acquire(id, FOLDER_WAIT).await;
                if serie.is_none() {
                    return Ok(false);
                }
            }
        } else if let Some(file @ DataFile::PersonPoster(_)) = DataFile::parse(path) {
            poster = data_folder::lock(&self.state, file).await;
        }
        let found = match &root {
            Some(root) => {
                let (root, path) = (root.clone(), path.to_owned());
                tokio::task::spawn_blocking(move || list(&root, &path))
                    .await
                    .map_err(Failure::local)?
                    .map_err(Failure::local)?
            }
            None => Vec::new(),
        };
        // Asked with the folder still held, so that the database and the listing agree.
        let lost = match path.parse() {
            Ok(id) if save_point != DATA => self.lost(save_point, id, &held, &found).await?,
            _ => HashSet::new(),
        };
        drop((serie, poster));

        // Deleted before anything is sent: a file may take the name of a folder, or a folder that of a file. What is
        // deleted is kept for the retention, should the sends not follow.
        let present: HashSet<&String> = found.iter().map(|(file, _)| file).collect();
        for file in held
            .iter()
            .filter(|file| !present.contains(file) && !lost.contains(*file))
        {
            client.delete_file(&name_of(save_point, file)).await?;
            self.state.backup.reached();
            lock(&work.files).remove(&(save_point, file.clone()));
        }
        for (file, version) in found {
            let key = (save_point, file);
            if lock(&work.files).get(&key) == Some(&version) {
                continue;
            }
            let Some(root) = &root else { continue };
            // Gone since it was listed: its removal is noted anew.
            let read = match read(root.join(&key.1)).await {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(Failure::local(error).into()),
            };
            let name = name_of(save_point, &key.1);
            let file = SendFileDto {
                save_point: name.save_point,
                path: name.path,
                size: read.version.size,
                modified: read.version.modified,
                changed: read.changed,
                sha256: read.sha256,
                offset: 0,
            };
            {
                let _sending = work.sending.claim(&file.sha256).await;
                client.send_file(file, read.content).await?;
            }
            self.state.backup.reached();
            lock(&work.files).insert(key, read.version);
        }
        if lost.is_empty() {
            Ok(true)
        } else {
            let path = LogName::path(path);
            tracing::warn!(
                save_point,
                "files of serie folder {path} are missing: the backup keeps them"
            );
            Err(Skip::SavePointMissing)
        }
    }

    /// The held files the database still expects and the folder no longer has: the poster, the banner and the chapters
    /// of a serie stored here. A disk unplugged leaves its mount point, which may be written in again, so the folders
    /// there tell nothing of what was deleted.
    async fn lost(
        &self,
        save_point: i64,
        serie_id: i64,
        held: &HashSet<String>,
        found: &[(String, Version)],
    ) -> Result<HashSet<String>, Failure> {
        let chapters: Option<HashSet<ChapterFile>> = self
            .state
            .db
            .run(move |connection| -> Result<_, DbError> {
                let stored: i64 = series::table
                    .filter(series::id.eq(serie_id).and(series::save_point_id.eq(save_point)))
                    .count()
                    .get_result(connection)?;
                if stored == 0 {
                    return Ok(None);
                }
                let chapters: Vec<(i64, Option<i64>, bool)> = every_chapter::table
                    .filter(every_chapter::serie_id.eq(serie_id))
                    .select((every_chapter::id, every_chapter::place, every_chapter::special))
                    .load(connection)?;
                Ok(Some(
                    chapters
                        .into_iter()
                        .filter_map(|(id, place, special)| match special {
                            true => Some(ChapterFile::Special(id)),
                            false => place.map(ChapterFile::Numbered),
                        })
                        .collect(),
                ))
            })
            .await
            .map_err(Failure::local)?;
        let Some(chapters) = chapters else {
            return Ok(HashSet::new());
        };
        // A chapter is still there in another archive format.
        let kept = |file: &str| {
            let name = file.rsplit_once('/').map_or(file, |(_, name)| name);
            match name.split_once('.') {
                Some((chapter, _)) => ChapterFile::parse(chapter).filter(|chapter| chapters.contains(chapter)),
                None => None,
            }
            .map(Expected::Chapter)
            .or_else(|| matches!(name, "poster" | "banner").then(|| Expected::Image(name.to_owned())))
        };
        let present: HashSet<Expected> = found.iter().filter_map(|(file, _)| kept(file)).collect();
        Ok(held
            .iter()
            .filter(|file| kept(file).is_some_and(|expected| !present.contains(&expected)))
            .cloned()
            .collect())
    }
}

/// A file the database expects in a serie folder.
#[derive(PartialEq, Eq, Hash)]
enum Expected {
    Chapter(ChapterFile),
    Image(String),
}

/// Why an entry stays for later.
enum Skip {
    SavePointMissing,
    Failed(Failure),
}

impl From<Failure> for Skip {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

async fn connect(target: &Target) -> Result<Session, Failure> {
    let mut client = Client::new(target)?;
    client.set_retention(target.retention_days).await?;
    let inventory = client.inventory().await?;
    let files = inventory
        .files
        .into_iter()
        .map(|file| {
            let version = Version {
                size: file.size,
                modified: file.modified,
            };
            ((id_of(file.name.save_point), file.name.path), version)
        })
        .collect();
    Ok(Session {
        clients: [client, Client::new(target)?],
        files,
        last_snapshot: inventory.snapshots.first().map(|snapshot| snapshot.taken),
        compared: None,
    })
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The files at `path` under `root`, a file or a folder, none when there is nothing. Links to folders are left out, as
/// are names the protocol cannot write.
fn list(root: &Path, path: &str) -> io::Result<Vec<(String, Version)>> {
    let mut found = Vec::new();
    let mut pending = vec![path.to_owned()];
    while let Some(path) = pending.pop() {
        let full = root.join(&path);
        let metadata = match std::fs::metadata(&full) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() {
            found.push((path, version(&metadata)?));
        } else if metadata.is_dir() {
            for entry in std::fs::read_dir(&full)? {
                let entry = entry?;
                let linked_folder = entry.file_type()?.is_symlink() && entry.path().is_dir();
                match entry.file_name().to_str() {
                    Some(name) if !linked_folder => pending.push(format!("{path}/{name}")),
                    _ => {
                        let skipped = LogName::path(entry.path().to_string_lossy());
                        tracing::warn!("{skipped} is not backed up");
                    }
                }
            }
        }
    }
    Ok(found)
}

fn version(metadata: &std::fs::Metadata) -> io::Result<Version> {
    Ok(Version {
        size: metadata.len(),
        modified: metadata.modified()?.into(),
    })
}

/// When the content was last written or the file last renamed, by the system's own clock: nothing sets it, unlike the
/// modified date.
#[cfg(unix)]
fn changed(metadata: &std::fs::Metadata) -> Option<DateTime<Utc>> {
    use std::os::unix::fs::MetadataExt;

    DateTime::from_timestamp(metadata.ctime(), metadata.ctime_nsec().try_into().ok()?)
}

#[cfg(not(unix))]
fn changed(_metadata: &std::fs::Metadata) -> Option<DateTime<Utc>> {
    None
}

/// A file opened: what is then sent is what was hashed, whatever replaces it meanwhile.
struct ReadFile {
    content: File,
    version: Version,
    changed: Option<DateTime<Utc>>,
    sha256: String,
}

async fn read(path: PathBuf) -> io::Result<ReadFile> {
    tokio::task::spawn_blocking(move || {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = io::Read::read(&mut file, &mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        file.rewind()?;
        Ok(ReadFile {
            content: file,
            version: version(&metadata)?,
            changed: changed(&metadata),
            sha256: hex(&hash.finalize()),
        })
    })
    .await
    .map_err(io::Error::other)?
}
