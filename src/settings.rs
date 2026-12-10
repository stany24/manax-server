//! The server settings, kept in `settings.json` in the data directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use manax_library::dto::setting::SettingsDataDto;
use manax_library::logging::LogName;

pub struct Settings {
    path: PathBuf,
    current: RwLock<SettingsDataDto>,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("cannot write the settings: {0}")]
    Io(#[from] io::Error),
}

impl Settings {
    /// Blocking: reads `settings.json` of `data_dir`, writing the defaults when it is missing. An unreadable or invalid
    /// file is moved to `settings_backup.json` for inspection and the defaults are used.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join("settings.json");
        let current = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<SettingsDataDto>(&bytes) {
                Ok(settings) if settings.validate().is_ok() => settings,
                _ => {
                    let backup = data_dir.join("settings_backup.json");
                    tracing::error!(
                        "{} is unreadable or invalid: it was moved to {} and the defaults are used",
                        LogName::path(path.display().to_string()),
                        LogName::path(backup.display().to_string())
                    );
                    std::fs::rename(&path, &backup)?;
                    let defaults = SettingsDataDto::default();
                    save(&path, &defaults)?;
                    defaults
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let defaults = SettingsDataDto::default();
                save(&path, &defaults)?;
                defaults
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            path,
            current: RwLock::new(current),
        })
    }

    pub fn current(&self) -> SettingsDataDto {
        *self.current.read().unwrap()
    }

    /// Blocking: validates, writes and applies the settings, giving back those they replace. Rejected or unwritten
    /// settings change nothing.
    pub fn overwrite(&self, settings: SettingsDataDto) -> Result<SettingsDataDto, SettingsError> {
        settings.validate().map_err(SettingsError::Invalid)?;
        let mut current = self.current.write().unwrap();
        save(&self.path, &settings)?;
        Ok(std::mem::replace(&mut *current, settings))
    }
}

/// Written aside then renamed, so an interrupted write leaves the previous file whole.
fn save(path: &Path, settings: &SettingsDataDto) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, json)?;
    std::fs::rename(&partial, path)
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
        let settings = Settings::load(dir.path()).unwrap();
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
        Settings::load(dir.path()).unwrap().overwrite(wanted).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap().current(), wanted);
    }

    #[test]
    fn rejected_settings_are_neither_applied_nor_written() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::load(dir.path()).unwrap();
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
        let settings = Settings::load(dir.path()).unwrap();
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
        let settings = Settings::load(dir.path()).unwrap();
        assert_eq!(settings.current(), SettingsDataDto::default());
        assert!(dir.path().join("settings_backup.json").exists());
    }
}
