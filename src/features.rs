//! The optional features, kept in `features.json` in the data directory. Each is off until turned on.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use axum::http::StatusCode;
use manax_library::ErrorCode;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::logging::LogName;
use serde_json::{Value, json};

use crate::data_folder::DataFile;
use crate::error::{ApiError, ApiResult};
use crate::files;

pub struct Features {
    path: PathBuf,
    enabled: RwLock<BTreeMap<i32, bool>>,
    /// Held by a change until it is on the disk, which the readers of `enabled` do not wait for.
    writing: Mutex<()>,
}

/// The entries of the file (`[{"key":3,"value":true}]`).
fn parse(bytes: &[u8]) -> Option<Vec<(i64, bool)>> {
    let Value::Array(entries) = serde_json::from_slice(bytes).ok()? else {
        return None;
    };
    entries
        .iter()
        .map(|entry| Some((entry.get("key")?.as_i64()?, entry.get("value")?.as_bool()?)))
        .collect()
}

impl Features {
    /// Whether special chapters are shown, counted and taken.
    pub fn specials(&self) -> bool {
        self.is_enabled(FeatureType::SpecialChapters)
    }

    /// Blocking: reads `features.json` of `data_dir`; a missing file turns every feature off. An unreadable file is
    /// moved to `features_backup.json` for inspection and every feature is off. Keys that are no feature are dropped.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = DataFile::Features.path(data_dir);
        let stored = match std::fs::read(&path) {
            Ok(bytes) => match parse(&bytes) {
                Some(stored) => stored,
                None => {
                    let backup = data_dir.join(DataFile::Features.backup_name());
                    tracing::error!(
                        "{} is unreadable: it was moved to {} and every feature is off",
                        LogName::path(path.display().to_string()),
                        LogName::path(backup.display().to_string())
                    );
                    std::fs::rename(&path, &backup)?;
                    Vec::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut enabled: BTreeMap<i32, bool> = FeatureType::ALL.iter().map(|f| (*f as i32, false)).collect();
        for (key, value) in stored {
            if let Some(slot) = i32::try_from(key).ok().and_then(|key| enabled.get_mut(&key)) {
                *slot = value;
            }
        }
        Ok(Self {
            path,
            enabled: RwLock::new(enabled),
            writing: Mutex::new(()),
        })
    }

    pub fn is_enabled(&self, feature: FeatureType) -> bool {
        self.enabled
            .read()
            .unwrap()
            .get(&(feature as i32))
            .copied()
            .unwrap_or(false)
    }

    /// Refuses with 403 `FeatureDisabled` while the feature is off: the guard of the handlers it gates, called after
    /// the permission check.
    pub fn require(&self, feature: FeatureType) -> ApiResult<()> {
        if self.is_enabled(feature) {
            Ok(())
        } else {
            Err(ApiError::new(StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled))
        }
    }

    /// Every feature, in the order of their numbers.
    pub fn all(&self) -> Vec<Feature> {
        let enabled = self.enabled.read().unwrap();
        FeatureType::ALL
            .iter()
            .map(|feature| Feature {
                key: *feature,
                value: enabled.get(&(*feature as i32)).copied().unwrap_or(false),
            })
            .collect()
    }

    /// Blocking: writes and applies the features, and returns those that changed. Unwritten features change nothing.
    pub fn set(&self, wanted: &[Feature]) -> io::Result<Vec<Feature>> {
        let _writing = self.writing.lock().unwrap();
        let enabled = self.enabled.read().unwrap().clone();
        let mut next = enabled.clone();
        for feature in wanted {
            next.insert(feature.key as i32, feature.value);
        }
        let changed: Vec<Feature> = FeatureType::ALL
            .iter()
            .filter_map(|key| {
                let value = next[&(*key as i32)];
                (enabled[&(*key as i32)] != value).then_some(Feature { key: *key, value })
            })
            .collect();
        if changed.is_empty() {
            return Ok(changed);
        }
        save(&self.path, &next)?;
        *self.enabled.write().unwrap() = next;
        Ok(changed)
    }
}

fn save(path: &Path, enabled: &BTreeMap<i32, bool>) -> io::Result<()> {
    let stored: Vec<Value> = enabled
        .iter()
        .map(|(key, value)| json!({"key": key, "value": value}))
        .collect();
    let json = serde_json::to_vec_pretty(&stored).map_err(io::Error::other)?;
    files::write_atomically(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(key: FeatureType, value: bool) -> Feature {
        Feature { key, value }
    }

    #[test]
    fn a_missing_file_turns_every_feature_off() {
        let dir = tempfile::tempdir().unwrap();
        let features = Features::load(dir.path()).unwrap();
        assert!(features.all().iter().all(|feature| !feature.value));
        assert_eq!(features.all().len(), FeatureType::ALL.len());
        assert!(!dir.path().join("features.json").exists());
    }

    #[test]
    fn set_features_are_loaded_back() {
        let dir = tempfile::tempdir().unwrap();
        let features = Features::load(dir.path()).unwrap();
        let changed = features.set(&[feature(FeatureType::Ranks, true)]).unwrap();
        assert_eq!(changed, [feature(FeatureType::Ranks, true)]);
        let loaded = Features::load(dir.path()).unwrap();
        assert!(loaded.is_enabled(FeatureType::Ranks));
        assert!(!loaded.is_enabled(FeatureType::AgeRating));
    }

    #[test]
    fn only_changes_are_returned() {
        let dir = tempfile::tempdir().unwrap();
        let features = Features::load(dir.path()).unwrap();
        features.set(&[feature(FeatureType::Ranks, true)]).unwrap();
        let changed = features
            .set(&[
                feature(FeatureType::Ranks, true),
                feature(FeatureType::AgeRating, true),
                feature(FeatureType::RelatedSeries, true),
                feature(FeatureType::RelatedSeries, false),
            ])
            .unwrap();
        assert_eq!(changed, [feature(FeatureType::AgeRating, true)]);
    }

    #[test]
    fn unknown_keys_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("features.json"),
            r#"[{"key":3,"value":true},{"key":0,"value":false},{"key":99,"value":true}]"#,
        )
        .unwrap();
        let features = Features::load(dir.path()).unwrap();
        assert!(features.is_enabled(FeatureType::AgeRating));
        assert!(!features.is_enabled(FeatureType::Ranks));
        assert_eq!(features.all().len(), FeatureType::ALL.len());
    }

    #[test]
    fn the_file_holds_every_feature() {
        let dir = tempfile::tempdir().unwrap();
        let features = Features::load(dir.path()).unwrap();
        features.set(&[feature(FeatureType::AgeRating, true)]).unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(dir.path().join("features.json")).unwrap()).unwrap();
        assert_eq!(stored[3], json!({"key": 3, "value": true}));
    }

    #[test]
    fn a_corrupt_file_is_backed_up_and_every_feature_is_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("features.json"), "[{").unwrap();
        let features = Features::load(dir.path()).unwrap();
        assert!(features.all().iter().all(|feature| !feature.value));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("features_backup.json")).unwrap(),
            "[{"
        );
    }

    #[tokio::test]
    async fn a_gated_endpoint_answers_feature_disabled_while_the_feature_is_off() {
        use std::sync::Arc;

        use axum::body::Body;
        use axum::extract::State;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let features = Arc::new(Features::load(dir.path()).unwrap());
        let app = axum::Router::new()
            .route(
                "/gated",
                axum::routing::get(|State(features): State<Arc<Features>>| async move {
                    features.require(FeatureType::Ranks)
                }),
            )
            .with_state(features.clone());
        let call = || async {
            let request = axum::http::Request::get("/gated").body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, ErrorCode::parse_body(std::str::from_utf8(&body).unwrap()))
        };
        assert_eq!(call().await, (StatusCode::FORBIDDEN, Some(ErrorCode::FeatureDisabled)));
        features.set(&[feature(FeatureType::Ranks, true)]).unwrap();
        assert_eq!(call().await.0, StatusCode::OK);
    }

    #[test]
    fn the_guard_refuses_while_the_feature_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let features = Features::load(dir.path()).unwrap();
        let refused = features.require(FeatureType::Ranks).unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (StatusCode::FORBIDDEN, ErrorCode::FeatureDisabled)
        );
        features.set(&[feature(FeatureType::Ranks, true)]).unwrap();
        assert!(features.require(FeatureType::Ranks).is_ok());
    }
}
