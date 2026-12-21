//! The server settings and the owner's limits, kept in `settings.json` and `limits.json` in the data directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use crate::data_folder::DataFile;
use crate::files;
use manax_library::dto::bounds::{BoundError, Bounded};
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::setting::SettingsDataDto;
use manax_library::logging::LogName;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// What [`Settings`] keeps in a file of the data directory.
pub trait Stored: Copy + Default + Serialize + DeserializeOwned {
    const FILE: DataFile;

    fn validate(&self) -> Result<(), BoundError>;
}

impl Stored for SettingsDataDto {
    const FILE: DataFile = DataFile::Settings;

    fn validate(&self) -> Result<(), BoundError> {
        Bounded::validate(self)
    }
}

impl Stored for ServerLimitsDto {
    const FILE: DataFile = DataFile::Limits;

    fn validate(&self) -> Result<(), BoundError> {
        Bounded::validate(self)
    }
}

pub struct Settings<T = SettingsDataDto> {
    path: PathBuf,
    current: RwLock<T>,
    /// Held by a change until it is on the disk, which `current` does not wait for.
    writing: Mutex<()>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Invalid(BoundError),
    #[error("cannot write the settings: {0}")]
    Io(#[from] io::Error),
}

impl<T: Stored> Settings<T> {
    /// Blocking: reads the file of `data_dir`, writing the defaults when it is missing. An unreadable or invalid
    /// file is moved to `<name>_backup.json` for inspection and the defaults are used.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = T::FILE.path(data_dir);
        let current = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<T>(&bytes) {
                Ok(settings) if settings.validate().is_ok() => settings,
                _ => {
                    let backup = data_dir.join(T::FILE.backup_name());
                    tracing::error!(
                        "{} is unreadable or invalid: it was moved to {} and the defaults are used",
                        LogName::path(path.display().to_string()),
                        LogName::path(backup.display().to_string())
                    );
                    std::fs::rename(&path, &backup)?;
                    let defaults = T::default();
                    save(&path, &defaults)?;
                    defaults
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let defaults = T::default();
                save(&path, &defaults)?;
                defaults
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            current: RwLock::new(current),
            writing: Mutex::new(()),
        })
    }

    pub fn current(&self) -> T {
        *self.current.read().unwrap()
    }

    /// Blocking: validates, writes and applies the settings, giving back those they replace. Rejected or unwritten
    /// settings change nothing.
    pub fn overwrite(&self, settings: T) -> Result<T, SettingsError> {
        settings.validate().map_err(SettingsError::Invalid)?;
        let _writing = self.writing.lock().unwrap();
        save(&self.path, &settings)?;
        Ok(std::mem::replace(&mut *self.current.write().unwrap(), settings))
    }
}

fn save<T: Serialize>(path: &Path, settings: &T) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    files::write_atomically(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(dir: &Path) -> SettingsDataDto {
        serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap()
    }

    #[test]
    fn a_missing_file_is_created_with_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::<SettingsDataDto>::load(dir.path()).unwrap();
        assert_eq!(settings.current(), SettingsDataDto::default());
        assert_eq!(stored(dir.path()), SettingsDataDto::default());
    }

    #[test]
    fn an_overwritten_file_is_loaded_back() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = SettingsDataDto {
            poster_quality: 42,
            ..SettingsDataDto::default()
        };
        Settings::<SettingsDataDto>::load(dir.path())
            .unwrap()
            .overwrite(wanted)
            .unwrap();
        assert_eq!(Settings::<SettingsDataDto>::load(dir.path()).unwrap().current(), wanted);
    }

    #[test]
    fn rejected_settings_are_neither_applied_nor_written() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::<SettingsDataDto>::load(dir.path()).unwrap();
        let kept = SettingsDataDto {
            poster_quality: 55,
            ..SettingsDataDto::default()
        };
        settings.overwrite(kept).unwrap();
        let rejected = SettingsDataDto {
            poster_quality: 200,
            ..SettingsDataDto::default()
        };
        assert!(matches!(settings.overwrite(rejected), Err(SettingsError::Invalid(_))));
        assert_eq!(settings.current(), kept);
        assert_eq!(stored(dir.path()), kept);
    }

    #[test]
    fn a_corrupt_file_is_backed_up_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), "{ not json").unwrap();
        let settings = Settings::<SettingsDataDto>::load(dir.path()).unwrap();
        assert_eq!(settings.current(), SettingsDataDto::default());
        assert_eq!(stored(dir.path()), SettingsDataDto::default());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("settings_backup.json")).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn a_file_with_invalid_settings_is_backed_up_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"posterQuality":0}"#).unwrap();
        let settings = Settings::<SettingsDataDto>::load(dir.path()).unwrap();
        assert_eq!(settings.current(), SettingsDataDto::default());
        assert!(dir.path().join("settings_backup.json").exists());
    }

    #[test]
    fn the_limits_have_their_own_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("limits.json"), r#"{"minPasswordLength":1}"#).unwrap();
        let limits = Settings::<ServerLimitsDto>::load(dir.path()).unwrap();
        assert_eq!(limits.current(), ServerLimitsDto::default());
        assert!(dir.path().join("limits_backup.json").exists());
        assert!(!dir.path().join("settings.json").exists());
    }
}
