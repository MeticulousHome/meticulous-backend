//! Unified brew-profile store and cross-method content checksum over
//! espresso (`ProfileManager`) and Pour Over (`PourOverProfileManager`).

use md5::{Digest, Md5};
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::profiles::{POUR_OVER_BREW_TYPE, ProfileError, ProfileEvent};

/// Volatile machine-ambient fields stripped before computing the content
/// checksum, matching Community's `profileContentChecksum`.
const VOLATILE_KEYS: [&str; 3] = ["isLast", "last_changed", "temporary"];

/// Brew methods supported by the unified v2 store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrewType {
    Espresso,
    PourOver,
}

impl BrewType {
    pub fn as_str(self) -> &'static str {
        match self {
            BrewType::Espresso => "espresso",
            BrewType::PourOver => POUR_OVER_BREW_TYPE,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "espresso" => Some(BrewType::Espresso),
            "pour_over" => Some(BrewType::PourOver),
            _ => None,
        }
    }

    pub fn from_profile_json(value: &Value) -> Self {
        if value.get("brew_type").and_then(Value::as_str) == Some(POUR_OVER_BREW_TYPE) {
            BrewType::PourOver
        } else {
            BrewType::Espresso
        }
    }
}

/// Internal broadcast event fired whenever any espresso or Pour Over profile
/// is created, updated, deleted, or reloaded.
#[derive(Debug, Clone)]
pub struct ProfileMutationEvent {
    pub change: ProfileEvent,
    pub profile_id: Option<String>,
    pub change_id: Option<String>,
    pub brew_type: BrewType,
}

/// Internal broadcast event fired whenever an espresso shot or Pour Over brew
/// is persisted to `history.sqlite` + disk.
#[derive(Debug, Clone)]
pub struct BrewCompletedEvent {
    pub id: String,
    pub brew_type: BrewType,
    pub file: String,
}

/// Canonical profile record returned by `/api/v2/profiles` and internal sync.
#[derive(Debug, Clone)]
pub struct UnifiedProfileRecord {
    pub id: String,
    pub brew_type: BrewType,
    pub name: String,
    pub content_hash: String,
    pub profile: Value,
}

impl UnifiedProfileRecord {
    pub fn to_envelope(&self, full: bool) -> Value {
        let mut profile = self.profile.clone();
        if !full
            && self.brew_type == BrewType::Espresso
            && let Some(map) = profile.as_object_mut()
        {
            map.shift_remove("stages");
        }
        json!({
            "id": self.id,
            "brew_type": self.brew_type.as_str(),
            "name": self.name,
            "content_hash": self.content_hash,
            "profile": profile,
        })
    }
}

/// Errors from unified profile operations.
#[derive(Debug)]
pub enum UnifiedProfileError {
    Espresso(ProfileError),
    PourOver(profile::PourOverProfileError),
    NotFound,
}

/// Key-sorted JSON stringification matching JavaScript `stableStringify`
/// (`src/lib/utils.ts`), including JS integer-valued float rendering
/// (`4.0` -> `4`, `-0.0` -> `0`).
pub fn stable_stringify(value: &Value) -> String {
    let mut out = String::new();
    write_stable_json(value, &mut out);
    out
}

fn write_stable_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    out.push_str("null");
                } else if f == 0.0 {
                    out.push('0');
                } else if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
                    out.push_str(&(f as i64).to_string());
                } else {
                    out.push_str(&n.to_string());
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_stable_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            for (index, (key, val)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(key) {
                    out.push_str(&encoded);
                } else {
                    out.push_str("\"\"");
                }
                out.push(':');
                write_stable_json(val, out);
            }
            out.push('}');
        }
    }
}

/// Content checksum identical to Community's `profileContentChecksum`.
pub fn profile_content_checksum(value: &Value) -> String {
    let cleaned = match value {
        Value::Object(map) => {
            let mut clone = Map::with_capacity(map.len());
            for (k, v) in map {
                if !VOLATILE_KEYS.contains(&k.as_str()) {
                    clone.insert(k.clone(), v.clone());
                }
            }
            Value::Object(clone)
        }
        other => other.clone(),
    };
    let canonical = stable_stringify(&cleaned);
    let digest = Md5::digest(canonical.as_bytes());
    hex::encode(digest)
}

fn record_from_value(profile: Value, brew_type: BrewType) -> UnifiedProfileRecord {
    let id = profile
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = profile
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let content_hash = profile_content_checksum(&profile);
    UnifiedProfileRecord {
        id,
        brew_type,
        name,
        content_hash,
        profile,
    }
}

/// List profiles across espresso and/or Pour Over.
pub fn list_profiles(
    app: &App,
    filter: Option<&[BrewType]>,
    include_pour_over_image: bool,
) -> Vec<UnifiedProfileRecord> {
    let include_espresso = filter.is_none_or(|f| f.is_empty() || f.contains(&BrewType::Espresso));
    let include_pour_over = filter.is_none_or(|f| f.is_empty() || f.contains(&BrewType::PourOver));

    let mut records = Vec::new();

    if include_espresso {
        let profiles = if crate::limited_access::is_limited_access(&app.config) {
            app.simple_profile.list(true)
        } else {
            app.profiles
                .list_profiles()
                .into_iter()
                .filter(|p| p.get("manual") != Some(&Value::Bool(true)))
                .collect()
        };
        for profile in profiles {
            records.push(record_from_value(profile, BrewType::Espresso));
        }
    }

    if include_pour_over
        && app.pour_over.is_available()
        && let Ok(summaries) = app.pour_over.list_profiles()
    {
        for summary in summaries {
            let Some(id) = summary.get("id").and_then(Value::as_str) else {
                continue;
            };
            match app.pour_over.get_profile(id, include_pour_over_image) {
                Ok(Some(full_profile)) => {
                    records.push(record_from_value(full_profile, BrewType::PourOver));
                }
                _ => {
                    records.push(record_from_value(summary, BrewType::PourOver));
                }
            }
        }
    }

    records
}

/// Look up any profile (espresso or Pour Over) by UUID.
pub fn get_profile(
    app: &App,
    id: &str,
    include_image: bool,
) -> Result<Option<UnifiedProfileRecord>, UnifiedProfileError> {
    if let Some(espresso) = app.profiles.get_profile(id) {
        return Ok(Some(record_from_value(espresso, BrewType::Espresso)));
    }
    if app.pour_over.is_available() {
        match app.pour_over.get_profile(id, include_image) {
            Ok(Some(po)) => return Ok(Some(record_from_value(po, BrewType::PourOver))),
            Ok(None) => {}
            Err(error) => return Err(UnifiedProfileError::PourOver(error)),
        }
    }
    Ok(None)
}

/// Save an espresso or Pour Over profile via the appropriate backing store.
pub fn save_profile(
    app: &App,
    data: Value,
    change_id: Option<String>,
) -> Result<(UnifiedProfileRecord, String), UnifiedProfileError> {
    let brew_type = BrewType::from_profile_json(&data);
    match brew_type {
        BrewType::PourOver => {
            let mut saved = app
                .pour_over
                .save_profile(app, data, change_id)
                .map_err(UnifiedProfileError::PourOver)?;
            let cid = saved
                .get("change_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let profile = saved["profile"].take();
            Ok((record_from_value(profile, BrewType::PourOver), cid))
        }
        BrewType::Espresso => {
            let mut saved = app
                .profiles
                .save_profile(app, data, false, change_id, false)
                .map_err(UnifiedProfileError::Espresso)?;
            let cid = saved
                .get("change_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let profile = saved["profile"].take();
            Ok((record_from_value(profile, BrewType::Espresso), cid))
        }
    }
}

/// Delete an espresso or Pour Over profile by UUID.
pub fn delete_profile(
    app: &App,
    id: &str,
    change_id: Option<String>,
) -> Result<(UnifiedProfileRecord, String), UnifiedProfileError> {
    if let Some(mut deleted) = app
        .profiles
        .delete_profile(id, change_id.clone())
        .map_err(UnifiedProfileError::Espresso)?
    {
        let cid = deleted
            .get("change_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let profile = deleted["profile"].take();
        return Ok((record_from_value(profile, BrewType::Espresso), cid));
    }
    if app.pour_over.is_available()
        && let Some(mut deleted) = app
            .pour_over
            .delete_profile(app, id, change_id)
            .map_err(UnifiedProfileError::PourOver)?
    {
        let cid = deleted
            .get("change_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let profile = deleted["profile"].take();
        return Ok((record_from_value(profile, BrewType::PourOver), cid));
    }
    Err(UnifiedProfileError::NotFound)
}

/// Read the raw image bytes and content-type for any espresso or Pour Over profile.
pub fn get_profile_image(
    app: &App,
    id: &str,
) -> Result<Option<(Vec<u8>, &'static str)>, UnifiedProfileError> {
    if let Some(espresso) = app.profiles.get_profile(id) {
        let Some(image_ref) = espresso
            .get("display")
            .and_then(|d| d.get("image"))
            .and_then(Value::as_str)
        else {
            return Ok(None);
        };
        let path_part = image_ref.split(['?', '#']).next().unwrap_or("");
        let filename = path_part.rsplit('/').next().unwrap_or("");
        if filename.is_empty() || filename.contains("..") || filename.contains('/') {
            return Ok(None);
        }
        let candidates = [
            app.env.paths.images.join(filename),
            app.env.paths.default_images.join(filename),
        ];
        for path in candidates {
            if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                let content_type = match path.extension().and_then(|e| e.to_str()) {
                    Some("png") => "image/png",
                    Some("webp") => "image/webp",
                    Some("svg") => "image/svg+xml",
                    _ => "image/jpeg",
                };
                return Ok(Some((bytes, content_type)));
            }
        }
        return Ok(None);
    }

    if app.pour_over.is_available() {
        return match app.pour_over.get_profile_image(id) {
            Ok(Some(bytes)) => Ok(Some((bytes, "image/jpeg"))),
            Ok(None) => Ok(None),
            Err(error) => Err(UnifiedProfileError::PourOver(error)),
        };
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_ignores_volatile_keys_and_key_order() {
        let a = json!({
            "name": "Bloom",
            "id": "00000000-0000-4000-8000-000000000001",
            "temperature": 93.0,
            "isLast": true,
            "last_changed": 12345.0,
            "temporary": false,
            "stages": [{"b": 2.0, "a": 1}]
        });
        let b = json!({
            "stages": [{"a": 1.0, "b": 2}],
            "temperature": 93,
            "id": "00000000-0000-4000-8000-000000000001",
            "name": "Bloom"
        });
        assert_eq!(profile_content_checksum(&a), profile_content_checksum(&b));
        assert_eq!(
            stable_stringify(&json!({"b": 4.0, "a": -0.0, "c": 4.56})),
            r#"{"a":0,"b":4,"c":4.56}"#
        );
    }
}
