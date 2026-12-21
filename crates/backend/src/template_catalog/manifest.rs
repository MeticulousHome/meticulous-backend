//! One channel's manifest of the template catalog: what
//! `<base>/<channel>/manifest.json` holds, and what makes one acceptable.
//!
//! The same checks run on the snapshot in the package, on the cached copy and
//! on a manifest just fetched, so the list a machine serves never depends on
//! where it came from. A manifest is taken whole or not at all.

use std::collections::HashSet;

use serde_json::Value;

/// The `schema` this backend reads.
pub const SCHEMA: u64 = 1;
/// The route a template's `display.image` points at.
pub const IMAGE_ROUTE: &str = "/api/v1/profile/image/";
/// A manifest larger than this is not read.
pub const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
/// A manifest listing more artwork than this is refused.
pub const MAX_IMAGES: usize = 256;
/// The largest artwork file a manifest may list.
pub const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// The most artwork, in bytes, a manifest may list in all.
pub const MAX_ARTWORK_BYTES: u64 = 64 * 1024 * 1024;
/// The backend's own version, what `min_backend` is compared with.
pub const BACKEND_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A template and what it needs from the machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The profile as published, served as it is.
    pub profile: Value,
    /// Whether a new machine's carousel starts with it. Carried, not acted on.
    pub seed: bool,
    pub min_backend: Option<String>,
    pub min_firmware: Option<String>,
}

/// An artwork file: `<md5>.png`, named by the MD5 of its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub name: String,
    pub md5: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub channel: String,
    pub version: u64,
    pub default: Vec<Entry>,
    pub community: Vec<Entry>,
    pub images: Vec<Image>,
}

impl Manifest {
    /// Parse `text` as the manifest of `channel`. The error says what is
    /// wrong, for the log.
    pub fn parse(text: &str, channel: &str) -> Result<Manifest, String> {
        if text.len() > MAX_MANIFEST_BYTES {
            return Err(format!("larger than {MAX_MANIFEST_BYTES} bytes"));
        }
        let document: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let Value::Object(document) = document else {
            return Err("not a JSON object".into());
        };
        match document.get("schema").and_then(Value::as_u64) {
            Some(SCHEMA) => {}
            _ => {
                return Err(format!(
                    "schema is {}, this backend reads {SCHEMA}",
                    document.get("schema").unwrap_or(&Value::Null)
                ));
            }
        }
        if document.get("channel").and_then(Value::as_str) != Some(channel) {
            return Err(format!(
                "channel is {}, expected \"{channel}\"",
                document.get("channel").unwrap_or(&Value::Null)
            ));
        }
        let version = document
            .get("version")
            .and_then(Value::as_u64)
            .filter(|v| *v > 0)
            .ok_or("version is not a positive integer")?;
        let images = parse_images(document.get("images"))?;
        let listed: HashSet<&str> = images.iter().map(|i| i.name.as_str()).collect();
        let mut ids = HashSet::new();
        let default = parse_entries("default", document.get("default"), &listed, &mut ids)?;
        let community = parse_entries("community", document.get("community"), &listed, &mut ids)?;
        Ok(Manifest {
            channel: channel.to_string(),
            version,
            default,
            community,
            images,
        })
    }
}

fn parse_images(value: Option<&Value>) -> Result<Vec<Image>, String> {
    let Some(Value::Array(items)) = value else {
        return Err("images is not a list".into());
    };
    if items.len() > MAX_IMAGES {
        return Err(format!("lists more than {MAX_IMAGES} images"));
    }
    let mut images: Vec<Image> = Vec::with_capacity(items.len());
    for item in items {
        let text = |key: &str| item.get(key).and_then(Value::as_str);
        let (Some(name), Some(md5), Some(bytes)) = (
            text("name"),
            text("md5"),
            item.get("bytes").and_then(Value::as_u64),
        ) else {
            return Err("an image lacks its name, md5 or bytes".into());
        };
        let is_md5 = md5.len() == 32
            && md5
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        // The name becomes a file name on the machine: nothing but the hash.
        if !is_md5 || name != format!("{md5}.png") {
            return Err(format!("image {name:?} is not named <md5>.png"));
        }
        if bytes == 0 || bytes > MAX_IMAGE_BYTES {
            return Err(format!(
                "image {name} is {bytes} bytes, the limit is {MAX_IMAGE_BYTES}"
            ));
        }
        if images.iter().any(|known| known.name == name) {
            return Err(format!("image {name} is listed twice"));
        }
        images.push(Image {
            name: name.to_string(),
            md5: md5.to_string(),
            bytes,
        });
    }
    if images.iter().map(|image| image.bytes).sum::<u64>() > MAX_ARTWORK_BYTES {
        return Err(format!(
            "lists more than {MAX_ARTWORK_BYTES} bytes of artwork"
        ));
    }
    Ok(images)
}

fn parse_entries(
    list: &str,
    value: Option<&Value>,
    images: &HashSet<&str>,
    ids: &mut HashSet<String>,
) -> Result<Vec<Entry>, String> {
    let Some(Value::Array(items)) = value else {
        return Err(format!("{list} is not a list"));
    };
    let mut entries = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let entry = parse_entry(item, images).map_err(|e| format!("{list}[{index}]: {e}"))?;
        let id = entry.profile["id"].as_str().unwrap_or_default();
        if !ids.insert(id.to_string()) {
            return Err(format!("{list}[{index}]: profile {id} is listed twice"));
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn parse_entry(item: &Value, images: &HashSet<&str>) -> Result<Entry, String> {
    let Some(profile @ Value::Object(_)) = item.get("profile") else {
        return Err("no profile object".into());
    };
    let id = match profile.get("id") {
        Some(Value::String(id)) if is_canonical_uuid(id) => id,
        Some(id) => {
            return Err(format!(
                "the profile id {id} is not a UUID in canonical form"
            ));
        }
        None => return Err("the profile has no id".into()),
    };
    let seed = match item.get("seed") {
        None => false,
        Some(Value::Bool(seed)) => *seed,
        Some(_) => return Err(format!("profile {id}: seed is not a boolean")),
    };
    let requirement = |key: &str| match item.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(version)) => Ok(Some(version.clone())),
        Some(_) => Err(format!("profile {id}: {key} is not a string or null")),
    };
    let min_backend = requirement("min_backend")?;
    let min_firmware = requirement("min_firmware")?;
    match profile.get("display").and_then(|d| d.get("image")) {
        None | Some(Value::Null) => {}
        Some(Value::String(image)) if image.is_empty() => {}
        Some(Value::String(image)) => {
            let listed = image
                .strip_prefix(IMAGE_ROUTE)
                .is_some_and(|name| images.contains(name));
            if !listed {
                return Err(format!(
                    "profile {id}: image {image} is not in the images list"
                ));
            }
        }
        Some(_) => return Err(format!("profile {id}: display.image is not a string")),
    }
    // A template that asks for a newer backend is never served by this one,
    // and may use a schema this one does not know: it must not cost the
    // machine the rest of the list.
    if backend_meets(min_backend.as_deref()) {
        if let Err(error) = profile::validate_profile(profile) {
            return Err(format!("profile {id} is not valid: {error}"));
        }
        if let Err(error) = profile::validate_piston_position_curves(profile) {
            return Err(format!("profile {id} is not valid: {error}"));
        }
    }
    Ok(Entry {
        profile: profile.clone(),
        seed,
        min_backend,
        min_firmware,
    })
}

/// `8-4-4-4-12` lowercase hexadecimal digits: what a template's id must be.
/// The schema's `format: uuid` is not asserted by the validator, and a client
/// saves the profile made from a template as `<profiles>/<id>.json`, so an id
/// must never be something that names another path.
pub fn is_canonical_uuid(id: &str) -> bool {
    uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

/// `1.4` as `[1, 4]`; `None` for anything but dotted numbers.
fn dotted(version: &str) -> Option<Vec<u64>> {
    version
        .trim()
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect()
}

/// Whether `current` is at least `required`, number by number (`0.2` is
/// `0.2.0`). A requirement that cannot be read, an empty string included, is
/// not met.
pub fn version_at_least(current: &str, required: &str) -> bool {
    let (Some(mut current), Some(mut required)) = (dotted(current), dotted(required)) else {
        return false;
    };
    let length = current.len().max(required.len());
    current.resize(length, 0);
    required.resize(length, 0);
    current >= required
}

/// `min_backend` against this backend's version; no requirement (null) is
/// met.
///
/// A known limit: the version is the workspace package's, which every build
/// so far carries unchanged, so this cannot yet tell two releases apart. It
/// starts to once the package version moves with the releases.
pub fn backend_meets(required: Option<&str>) -> bool {
    required.is_none_or(|required| version_at_least(BACKEND_VERSION, required))
}

/// `min_firmware` against the release of the firmware the ESP32 reports
/// (`1.4.2` of `1.4.2-beta-...`). Unknown firmware meets no requirement, and
/// a requirement that cannot be read, an empty string included, is not met.
pub fn firmware_meets(running: Option<&str>, required: Option<&str>) -> bool {
    let Some(required) = required else {
        return true;
    };
    let (Some(running), Ok(required)) = (
        esp::parse_version_string(running),
        esp::Pep440Version::parse(required.trim()),
    ) else {
        return false;
    };
    running.release >= required
}
