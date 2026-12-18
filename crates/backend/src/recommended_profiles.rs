//! The bundled recommended default profiles seeded on fresh machines and
//! offered through `GET /api/v1/profile/defaults`.

use std::borrow::Cow;
use std::path::PathBuf;

use parking_lot::Mutex;
use serde_json::Value;

pub struct RecommendedProfiles {
    path: PathBuf,
    profiles: Mutex<Option<Vec<Value>>>,
}

impl RecommendedProfiles {
    pub fn new(path: PathBuf) -> RecommendedProfiles {
        RecommendedProfiles {
            path,
            profiles: Mutex::new(None),
        }
    }

    /// Load the recommended profiles from `self.path`, falling back to the
    /// built-in copy when the file is missing. An unreadable or malformed
    /// override logs an error and resolves to an empty list rather than
    /// silently hiding the broken file.
    pub fn load(&self) -> Vec<Value> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(Cow::Owned(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "No recommended profiles at {}, using the built-in ones",
                    self.path.display()
                );
                Ok(Cow::Borrowed(crate::bundled::RECOMMENDED_PROFILES))
            }
            Err(error) => Err(error),
        };
        let loaded = match text.map(|t| serde_json::from_str::<Value>(&t)) {
            Err(error) => {
                tracing::error!(
                    "Could not load recommended profiles from {}: {error}",
                    self.path.display()
                );
                Vec::new()
            }
            Ok(Err(error)) => {
                tracing::error!(
                    "Could not load recommended profiles from {}: {error}",
                    self.path.display()
                );
                Vec::new()
            }
            Ok(Ok(Value::Array(items))) => {
                let mut valid = Vec::with_capacity(items.len());
                for profile in items {
                    if profile.get("id").and_then(Value::as_str).is_some() {
                        valid.push(profile);
                    } else {
                        tracing::error!("Recommended profile entry is missing a string id");
                    }
                }
                tracing::info!("Loaded {} recommended profiles", valid.len());
                valid
            }
            Ok(Ok(_)) => {
                tracing::error!("Recommended profiles file is not a JSON array");
                Vec::new()
            }
        };
        *self.profiles.lock() = Some(loaded.clone());
        loaded
    }

    pub fn get(&self) -> Vec<Value> {
        let cached = self.profiles.lock().clone();
        cached.unwrap_or_else(|| self.load())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regressions prevented: fresh machines and Dial's '+' Defaults menu
    /// would miss the 5 recommended profiles if the bundled JSON failed to
    /// load or dropped entries.
    /// Expected values: `recommended_profiles.json` at repo root.
    /// Catches: broken JSON, missing file fallback, or broken override handling.
    #[test]
    fn bundled_recommended_profiles_load_in_order() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../recommended_profiles.json");
        let store = RecommendedProfiles::new(path);
        let profiles = store.get();
        let names: Vec<&str> = profiles
            .iter()
            .filter_map(|p| p.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec![
                "Ristretto",
                "Dark Roast",
                "Medium Roast",
                "Light Roast Espresso",
                "Light Roast Filter",
            ]
        );
    }

    /// A missing file falls back to the built-in copy; a malformed file on
    /// disk is reported as empty instead of silently ignored.
    #[test]
    fn missing_file_falls_back_and_broken_override_is_empty() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let missing = dir.path().join("missing.json");
        assert_eq!(RecommendedProfiles::new(missing).get().len(), 5);

        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "{not json").expect("broken override");
        assert!(RecommendedProfiles::new(broken).get().is_empty());
    }
}
