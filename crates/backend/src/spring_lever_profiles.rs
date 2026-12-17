//! The bundled displacement-driven Spring Lever default profiles offered in
//! `GET /api/v1/profile/defaults` (after the other defaults) so users can add
//! them from the Dial's `+` picker without cluttering existing carousels.

use std::borrow::Cow;
use std::path::PathBuf;

use parking_lot::Mutex;
use serde_json::Value;

pub struct SpringLeverProfiles {
    path: PathBuf,
    profiles: Mutex<Option<Vec<Value>>>,
}

impl SpringLeverProfiles {
    pub fn new(path: PathBuf) -> SpringLeverProfiles {
        SpringLeverProfiles {
            path,
            profiles: Mutex::new(None),
        }
    }

    /// Load the Spring Lever profiles from `self.path`, falling back to the
    /// built-in copy when the file is missing. An unreadable or malformed
    /// override logs an error and resolves to an empty list rather than
    /// silently hiding the broken file.
    pub fn load(&self) -> Vec<Value> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(Cow::Owned(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "No spring lever profiles at {}, using the built-in ones",
                    self.path.display()
                );
                Ok(Cow::Borrowed(crate::bundled::SPRING_LEVER_PROFILES))
            }
            Err(error) => Err(error),
        };
        let loaded = match text.map(|t| serde_json::from_str::<Value>(&t)) {
            Err(error) => {
                tracing::error!(
                    "Could not load spring lever profiles from {}: {error}",
                    self.path.display()
                );
                Vec::new()
            }
            Ok(Err(error)) => {
                tracing::error!(
                    "Could not load spring lever profiles from {}: {error}",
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
                        tracing::error!("Spring lever profile entry is missing a string id");
                    }
                }
                tracing::info!("Loaded {} spring lever profiles", valid.len());
                valid
            }
            Ok(Ok(_)) => {
                tracing::error!("Spring lever profiles file is not a JSON array");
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
    use md5::{Digest, Md5};
    use std::collections::HashSet;

    use super::*;

    /// Regressions prevented: the Dial's '+' Defaults menu would miss the 6
    /// Spring Lever profiles, show truncated/missing descriptions, or reference
    /// missing artwork images if `spring_lever_profiles.json` drifted from
    /// `images/spring_lever/*.png`.
    /// Expected values: `spring_lever_profiles.json`, `images/spring_lever/*.png`
    /// and the espresso profile schema (`profile::validate_profile`, what saving
    /// the copy made from a template runs).
    /// Catches: broken JSON, ordering changes, overlong `shortDescription` (>72
    /// chars for Dial's picker), missing MD5 artwork match, or a template the
    /// profile schema rejects.
    #[test]
    fn bundled_spring_lever_profiles_load_validate_and_match_artwork() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let store = SpringLeverProfiles::new(repo.join("spring_lever_profiles.json"));
        let profiles = store.get();
        let names: Vec<&str> = profiles
            .iter()
            .filter_map(|p| p.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec![
                "Classic 9-Bar Spring",
                "Commercial Twin-Spring",
                "Light 6-Bar Spring",
                "Neapolitan Café Lever",
                "Swiss Direct Lever",
                "Dual-Stage Progressive",
            ]
        );

        let mut image_hashes = HashSet::new();
        for entry in std::fs::read_dir(repo.join("images/spring_lever"))
            .expect("images/spring_lever directory")
        {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("png") {
                let bytes = std::fs::read(&path).expect("read png");
                image_hashes.insert(format!("{}.png", hex::encode(Md5::digest(&bytes))));
            }
        }
        assert_eq!(image_hashes.len(), 6);

        for p in &profiles {
            let short = p["display"]["shortDescription"]
                .as_str()
                .expect("shortDescription");
            assert!(
                !short.is_empty() && short.chars().count() <= 72,
                "shortDescription must fit Dial picker (<=72 chars): {short}"
            );
            let desc = p["display"]["description"].as_str().expect("description");
            assert!(!desc.is_empty(), "description must be non-empty");
            let img = p["display"]["image"].as_str().expect("display.image");
            let filename = img
                .strip_prefix("/api/v1/profile/image/")
                .expect("profile image route prefix");
            assert!(
                image_hashes.contains(filename),
                "artwork {filename} missing from images/spring_lever/"
            );
            let stages = p["stages"].as_array().expect("stages");
            assert!(
                stages
                    .iter()
                    .any(|s| s["dynamics"]["over"].as_str() == Some("piston_position")),
                "bundled spring lever profile must use piston_position dynamics"
            );
            profile::validate_profile(p)
                .expect("bundled spring lever profile must pass the profile schema");
        }
    }

    /// Regression prevented: the mobile app opens every Spring Lever profile
    /// with a "Stage might contain unintentional behaviours" warning, and its
    /// stage editor drops the limit when the user edits the other one.
    /// Expected value: the app's rule in meticulous-mobile
    /// `src/utils/getProfileWarnings.ts` (a limit of the stage's own type is
    /// unsupported; a pressure stage keeps only a flow limit, and the reverse).
    /// Catches: a template that carries a limit of its stage's own type again,
    /// such as the 11 bar pressure limit the pressure stages first shipped with.
    #[test]
    fn bundled_spring_lever_stages_carry_no_limit_of_their_own_type() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let profiles = SpringLeverProfiles::new(repo.join("spring_lever_profiles.json")).get();
        assert_eq!(profiles.len(), 6);
        for p in &profiles {
            for stage in p["stages"].as_array().expect("stages") {
                let stage_type = stage["type"].as_str().expect("stage type");
                let limits = stage["limits"].as_array().cloned().unwrap_or_default();
                assert!(
                    limits
                        .iter()
                        .all(|limit| limit["type"].as_str() != Some(stage_type)),
                    "{} / {}: a {stage_type} stage must not carry a {stage_type} limit",
                    p["name"],
                    stage["name"]
                );
            }
        }
    }

    /// Regressions prevented: a stripped package without `spring_lever_profiles.json`
    /// on disk would drop the Spring Lever defaults, while a malformed override
    /// would be silently hidden.
    /// Expected values: 6 built-in profiles on NotFound, 0 on invalid JSON override.
    /// Catches: broken `bundled::SPRING_LEVER_PROFILES` fallback or silent parse errors.
    #[test]
    fn missing_file_falls_back_and_broken_override_is_empty() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let missing = dir.path().join("missing.json");
        assert_eq!(SpringLeverProfiles::new(missing).get().len(), 6);

        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, "{not json").expect("broken override");
        assert!(SpringLeverProfiles::new(broken).get().is_empty());
    }
}
