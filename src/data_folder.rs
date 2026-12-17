//! The files of the data folder the backup server mirrors besides the serie folders: the settings, the limits, the
//! features and the posters of persons. Names, locks and the journal of the copy are here and nowhere else.
//!
//! Every change goes through [`open`]: it takes the lock of the file, notes the change in the journal, and only then
//! gives the file to write or remove. A failed journal write leaves the file as it was; a failed file write leaves a
//! spare journal entry, which the copy finds equal and drops.

use std::io;
use std::path::{Path, PathBuf};

use crate::backup::journal::{self, DATA};
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::state::AppState;
use crate::storage::id_locks::IdLock;

/// The folder of the posters of persons, under the data folder.
const PERSONS: &str = "persons";

/// A file of the data folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataFile {
    Settings,
    Limits,
    Features,
    /// `persons/{id}`, no extension: the format is read from the first bytes.
    PersonPoster(i64),
}

impl DataFile {
    /// The files that always exist, whatever the persons.
    pub const FIXED: [DataFile; 3] = [DataFile::Settings, DataFile::Features, DataFile::Limits];

    /// The name of a JSON file, without its `.json`.
    fn stem(self) -> Option<&'static str> {
        match self {
            Self::Settings => Some("settings"),
            Self::Limits => Some("limits"),
            Self::Features => Some("features"),
            Self::PersonPoster(_) => None,
        }
    }

    /// Where an unreadable file is moved for inspection: `settings_backup.json`.
    pub fn backup_name(self) -> String {
        format!("{}_backup.json", self.stem().unwrap_or_default())
    }

    /// The path under the data folder, with `/` whatever the platform: what the journal and the backup server call it.
    pub fn name(self) -> String {
        match self {
            Self::PersonPoster(id) => format!("{PERSONS}/{id}"),
            other => format!("{}.json", other.stem().unwrap_or_default()),
        }
    }

    /// The reverse of [`name`](Self::name).
    pub fn parse(name: &str) -> Option<Self> {
        if let Some(id) = name.strip_prefix(PERSONS).and_then(|rest| rest.strip_prefix('/')) {
            return id.parse().ok().map(Self::PersonPoster);
        }
        Self::FIXED.into_iter().find(|file| file.name() == name)
    }

    pub fn path(self, data_dir: &Path) -> PathBuf {
        match self {
            Self::PersonPoster(id) => data_dir.join(PERSONS).join(id.to_string()),
            other => data_dir.join(other.name()),
        }
    }
}

/// A file opened for change: its lock is held and the change is in the journal.
pub struct Open {
    path: PathBuf,
    _lock: Option<IdLock>,
}

impl Open {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replaces the file, making its folder first. Blocking.
    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        if let Some(folder) = self.path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        files::write_atomically(&self.path, bytes)
    }

    /// Removes the file; one that is not there is as good. Blocking.
    pub fn remove(&self) -> io::Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// The lock a change of `file` holds, so that a copy of it never sees it half done: only a poster has one.
pub async fn lock(state: &AppState, file: DataFile) -> Option<IdLock> {
    match file {
        DataFile::PersonPoster(id) => Some(state.person_posters.acquire(id).await),
        _ => None,
    }
}

/// Takes the lock of `file` and notes its change in the journal, in that order.
pub async fn open(state: &AppState, file: DataFile) -> ApiResult<Open> {
    let lock = lock(state, file).await;
    let name = file.name();
    state
        .db
        .run(move |connection| -> ApiResult<()> { Ok(journal::add(connection, DATA, &name)?) })
        .await?;
    Ok(Open {
        path: file.path(&state.config.data_dir),
        _lock: lock,
    })
}

/// The persons who have a poster on disk. Blocking.
pub fn poster_owners(data_dir: &Path) -> io::Result<Vec<i64>> {
    let posters = match std::fs::read_dir(data_dir.join(PERSONS)) {
        Ok(posters) => posters,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut ids = Vec::new();
    for poster in posters {
        if let Ok(id) = poster?.file_name().to_string_lossy().parse() {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// A write or removal that failed, logged and answered as 500.
pub fn failed(file: DataFile, error: io::Error) -> ApiError {
    tracing::error!(%error, "cannot change {}", file.name());
    ApiError::internal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_there_and_back() {
        for file in [
            DataFile::Settings,
            DataFile::Limits,
            DataFile::Features,
            DataFile::PersonPoster(4),
        ] {
            assert_eq!(DataFile::parse(&file.name()), Some(file));
        }
        assert_eq!(DataFile::parse("persons"), None);
        assert_eq!(DataFile::parse("persons/x"), None);
        assert_eq!(DataFile::parse("12"), None);
        assert_eq!(DataFile::PersonPoster(4).name(), "persons/4");
        assert_eq!(DataFile::Limits.name(), "limits.json");
    }

    #[test]
    fn paths_sit_under_the_data_folder() {
        let dir = Path::new("/data");
        assert_eq!(DataFile::Settings.path(dir), Path::new("/data/settings.json"));
        assert_eq!(DataFile::PersonPoster(7).path(dir), Path::new("/data/persons/7"));
    }
}
