//! The template catalog: the profiles a user creates a new one from, the list
//! behind the Dial's `+` (`GET /api/v1/profile/defaults`).
//!
//! The list is one manifest per channel (`stable`, `beta`, `nightly`),
//! authored in the ProfileDefaults repository and published as
//! `<base>/<channel>/manifest.json` with its artwork under `<base>/images/`.
//! A machine has two copies of its channel's manifest and serves the valid
//! one with the highest `version`:
//!
//! - the snapshot the package ships (`profile_catalog/`, the manifests also
//!   built into the binary), so a machine that never goes online has the
//!   templates its image was built with;
//! - the last manifest it fetched, kept under the user data
//!   ([`refresh`](self::refresh) writes it).
//!
//! With neither, or with nothing to offer in `default`, the list is the
//! built-in Simple profile alone, so the `+` screen always has a way forward.
//!
//! A manifest whose `default` does not start with the template every Dial
//! without a picker builds new profiles from (`default[0]`, Simple today) is
//! the authoring side's to avoid; the shipped snapshot is tested for it.
//!
//! Templates only feed that list. A profile the user made from one is theirs:
//! nothing here reads, changes or deletes a saved profile. The templates
//! marked `seed` are also the profiles a new machine's carousel starts with:
//! [`TemplateCatalog::seeds`] names them and
//! [`ProfileManager::init`](crate::profiles::ProfileManager::init) saves them,
//! once.

pub mod manifest;
mod refresh;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use md5::{Digest, Md5};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::app::App;
use crate::config::write_atomically;
use crate::env::Paths;
use crate::ota::UpdateManager;

use manifest::{Entry, Image, MAX_MANIFEST_BYTES, Manifest, backend_meets, firmware_meets};
pub use refresh::run_refresher;

/// Where the catalog is published: `<base>/<channel>/manifest.json` and
/// `<base>/images/<md5>.png`, in a public storage bucket that needs no key.
/// The one place that names it; [`BASE_URL_VARIABLE`] points a development
/// machine somewhere else.
pub const DEFAULT_BASE_URL: &str =
    "https://kdzdcuhidmhnwcjedgez.supabase.co/storage/v1/object/public/profile-catalog/v1";
/// The environment variable that replaces [`DEFAULT_BASE_URL`].
pub const BASE_URL_VARIABLE: &str = "PROFILE_CATALOG_URL";
/// A base URL holding this is not a real one: nothing is fetched from it.
pub const PLACEHOLDER_MARKER: &str = "PLACEHOLDER";
/// The channels the catalog is published for.
pub const CHANNELS: [&str; 3] = ["stable", "beta", "nightly"];
/// Asking for the list looks for a newer one at most this often.
pub const REQUEST_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// The catalog channel of an image built for `image_channel`: its own when
/// the catalog is published for it, `stable` for any other (`temperature`,
/// `factory`, a development build) and for an image that names none.
pub fn channel_for(image_channel: Option<&str>) -> &'static str {
    CHANNELS
        .into_iter()
        .find(|channel| Some(*channel) == image_channel)
        .unwrap_or(CHANNELS[0])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The package's `profile_catalog/`, or the copy built into the binary.
    Snapshot,
    /// The last manifest fetched, under the user data.
    Cache,
}

struct Active {
    manifest: Manifest,
    origin: Origin,
}

#[derive(Default)]
struct State {
    /// `None` until the sources were read.
    channel: Option<&'static str>,
    active: Option<Arc<Active>>,
    /// When a newer list was last looked for; `None` before the first look.
    last_look: Option<Instant>,
}

pub struct TemplateCatalog {
    base_url: String,
    /// The base came from [`BASE_URL_VARIABLE`], not from the build.
    explicit_base: bool,
    online: bool,
    snapshot_dir: PathBuf,
    cache_dir: PathBuf,
    /// Where `/api/v1/profile/image/<name>` is served from.
    images_dir: PathBuf,
    ota: Arc<UpdateManager>,
    state: Mutex<State>,
    wake: tokio::sync::Notify,
}

impl TemplateCatalog {
    /// A machine refreshes its list online; an emulated backend or one with
    /// the hardware faked (the test harnesses) only does when the environment
    /// names a base URL.
    pub fn new(
        paths: &Paths,
        ota: Arc<UpdateManager>,
        emulated: bool,
        fake_hardware: bool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> TemplateCatalog {
        let explicit = lookup(BASE_URL_VARIABLE)
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());
        let on_a_machine = !emulated && !fake_hardware;
        let base_url = explicit
            .clone()
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        TemplateCatalog {
            online: (explicit.is_some() || on_a_machine) && !base_url.contains(PLACEHOLDER_MARKER),
            explicit_base: explicit.is_some(),
            base_url,
            snapshot_dir: paths.template_catalog.clone(),
            cache_dir: paths.template_catalog_cache.clone(),
            images_dir: paths.images.clone(),
            ota,
            state: Mutex::new(State::default()),
            wake: tokio::sync::Notify::new(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Whether this backend looks for newer lists online.
    pub fn is_online(&self) -> bool {
        self.online
    }

    /// Whether the catalog may only be fetched over https: always, except
    /// from a base the environment names (a developer's or a test's server).
    pub(crate) fn https_only(&self) -> bool {
        !self.explicit_base
    }

    /// When a newer list was last looked for.
    pub(crate) fn last_look(&self) -> Option<Instant> {
        self.state.lock().last_look
    }

    /// Read the snapshot and the cached manifest of this image's channel and
    /// make the valid one with the highest version the list served.
    pub fn load(&self) {
        let channel = channel_for(self.ota.image_channel().as_deref());
        let snapshot = self.read_snapshot(channel);
        let cached = self.read_cache(channel);
        let active = match (snapshot, cached) {
            (Some(snapshot), Some(cached)) if cached.version > snapshot.version => {
                Some((cached, Origin::Cache))
            }
            (Some(snapshot), _) => Some((snapshot, Origin::Snapshot)),
            (None, Some(cached)) => Some((cached, Origin::Cache)),
            (None, None) => None,
        };
        match &active {
            Some((manifest, origin)) => tracing::info!(
                "Template catalog: channel {channel}, version {} from the {}, {} default and {} community templates",
                manifest.version,
                match origin {
                    Origin::Snapshot => "package",
                    Origin::Cache => "last update",
                },
                manifest.default.len(),
                manifest.community.len()
            ),
            None => tracing::error!(
                "No usable template catalog for channel {channel}: offering the built-in Simple profile only"
            ),
        }
        let mut state = self.state.lock();
        state.channel = Some(channel);
        state.active = active.map(|(manifest, origin)| Arc::new(Active { manifest, origin }));
    }

    /// The channel and the manifest served, reading the sources on first use.
    fn current(&self) -> (&'static str, Option<Arc<Active>>) {
        {
            let state = self.state.lock();
            if let Some(channel) = state.channel {
                return (channel, state.active.clone());
            }
        }
        self.load();
        let state = self.state.lock();
        (state.channel.unwrap_or(CHANNELS[0]), state.active.clone())
    }

    /// The catalog channel of this machine.
    pub fn channel(&self) -> &'static str {
        self.current().0
    }

    /// The version of the manifest served, `None` when there is none.
    pub fn version(&self) -> Option<u64> {
        self.current().1.map(|active| active.manifest.version)
    }

    /// The package's manifest; the copy built into the binary when the file
    /// is not there. A file that is there and cannot be used is reported:
    /// it is somebody's override.
    fn read_snapshot(&self, channel: &'static str) -> Option<Manifest> {
        let path = self.snapshot_dir.join(channel).join("manifest.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => Cow::Owned(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "No template catalog at {}, using the built-in one",
                    path.display()
                );
                Cow::Borrowed(crate::bundled::template_manifest(channel))
            }
            Err(error) => {
                tracing::error!(
                    "Could not read the template catalog {}: {error}",
                    path.display()
                );
                return None;
            }
        };
        match Manifest::parse(&text, channel) {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                tracing::error!(
                    "The template catalog {} is not usable: {error}",
                    path.display()
                );
                None
            }
        }
    }

    /// The last manifest fetched, when it and every artwork file it lists
    /// are still intact. Anything else is left for the next update to
    /// replace.
    fn read_cache(&self, channel: &'static str) -> Option<Manifest> {
        self.read_cache_with(channel, Manifest::parse)
    }

    /// [`read_cache`](Self::read_cache) with the parser to use. The cached
    /// file is whatever was last left on the disk, read while the backend
    /// starts: if reading it panics (a parser or validator bug on that very
    /// input) the cache is not usable, and the machine still starts on its
    /// package's list.
    fn read_cache_with(
        &self,
        channel: &'static str,
        parse: impl Fn(&str, &str) -> Result<Manifest, String>,
    ) -> Option<Manifest> {
        let read = std::panic::AssertUnwindSafe(|| self.read_cache_unguarded(channel, parse));
        std::panic::catch_unwind(read).unwrap_or_else(|_| {
            tracing::error!("Ignoring the cached template catalog: reading it panicked");
            None
        })
    }

    fn read_cache_unguarded(
        &self,
        channel: &'static str,
        parse: impl Fn(&str, &str) -> Result<Manifest, String>,
    ) -> Option<Manifest> {
        let path = self.cached_manifest(channel);
        let size = std::fs::metadata(&path).ok()?.len();
        let text = if size > MAX_MANIFEST_BYTES as u64 {
            Err("it is too large".to_string())
        } else {
            std::fs::read_to_string(&path).map_err(|e| e.to_string())
        };
        let manifest = match text.and_then(|text| parse(&text, channel)) {
            Ok(manifest) => manifest,
            Err(error) => {
                tracing::warn!("Ignoring the cached template catalog: {error}");
                return None;
            }
        };
        let artwork = self.cached_artwork();
        if let Some(image) = manifest
            .images
            .iter()
            .find(|image| !is_intact(&artwork.join(&image.name), image))
        {
            tracing::warn!(
                "Ignoring the cached template catalog: its artwork {} is missing or damaged",
                image.name
            );
            return None;
        }
        Some(manifest)
    }

    fn cached_manifest(&self, channel: &str) -> PathBuf {
        self.cache_dir.join(channel).join("manifest.json")
    }

    /// The artwork of every cached manifest: one folder for all channels,
    /// the files being named by their content.
    fn cached_artwork(&self) -> PathBuf {
        self.cache_dir.join("images")
    }

    /// Where the artwork of a manifest being fetched waits until all of it
    /// is there.
    fn staged_artwork(&self) -> PathBuf {
        self.cache_dir.join("incoming")
    }

    /// The artwork files the cached manifests list, whatever their channel:
    /// an image built for another channel may have left one that is still
    /// good when the machine returns to it.
    fn cached_artwork_in_use(&self) -> HashSet<String> {
        CHANNELS
            .iter()
            .filter_map(|channel| std::fs::read_to_string(self.cached_manifest(channel)).ok())
            .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
            .flat_map(|manifest| manifest["images"].as_array().cloned().unwrap_or_default())
            .filter_map(|image| image["name"].as_str().map(str::to_string))
            .collect()
    }

    /// `ProfileManager::init`: read the sources and make the artwork of the
    /// list served available at its `display.image` paths.
    pub fn activate(&self, app: &App) {
        self.load();
        match self.current().1 {
            Some(active) => self.publish_artwork(app, &active),
            None => app.profiles.protect_template_images(Vec::new()),
        }
    }

    /// Copy the artwork of `active` to where the image route reads it, and
    /// tell the profile manager to keep those files: its cleanup deletes
    /// every image no saved profile uses.
    fn publish_artwork(&self, app: &App, active: &Active) {
        let source = match active.origin {
            Origin::Snapshot => self.snapshot_dir.join("images"),
            Origin::Cache => self.cached_artwork(),
        };
        let _ = std::fs::create_dir_all(&self.images_dir);
        let mut missing = Vec::new();
        for image in &active.manifest.images {
            let target = self.images_dir.join(&image.name);
            match std::fs::read(source.join(&image.name)) {
                Ok(bytes) => {
                    let served = std::fs::read(&target).is_ok_and(|current| current == bytes);
                    if !served && let Err(error) = write_atomically(&target, &bytes) {
                        tracing::warn!("Could not copy template artwork {}: {error}", image.name);
                    }
                }
                // Already served under that name: a default image is one.
                Err(_) if target.is_file() => {}
                Err(_) => missing.push(image.name.as_str()),
            }
        }
        if !missing.is_empty() {
            tracing::error!(
                "Template artwork missing from {}: {}",
                source.display(),
                missing.join(", ")
            );
        }
        app.profiles.protect_template_images(
            active
                .manifest
                .images
                .iter()
                .map(|image| image.name.clone())
                .collect(),
        );
    }

    /// What `GET /api/v1/profile/defaults` answers: the templates of the
    /// manifest served, in its order, without those that need a newer
    /// backend or firmware than this machine runs.
    pub fn defaults(&self, app: &App) -> Value {
        let active = self.current().1;
        let firmware = app.machine.esp_info().map(|info| info.firmware_v);
        let offered = |entries: &[Entry]| -> Vec<Value> {
            entries
                .iter()
                .filter(|entry| runs_here(entry, firmware.as_deref()))
                .map(|entry| entry.profile.clone())
                .collect()
        };
        let (mut default, community) = match &active {
            Some(active) => (
                offered(&active.manifest.default),
                offered(&active.manifest.community),
            ),
            None => (Vec::new(), Vec::new()),
        };
        if default.is_empty() {
            default.extend(
                app.simple_profile
                    .get()
                    .or_else(|| serde_json::from_str(crate::bundled::SIMPLE_PROFILE).ok()),
            );
        }
        json!({"default": default, "community": community})
    }

    /// The profiles a new machine's carousel starts with: the templates of
    /// the manifest served marked `seed`, `default` before `community`, each
    /// in its order. Asked for as the backend starts, when the ESP32 may not
    /// have said its firmware yet: a template with a `min_firmware` is then
    /// left out.
    pub fn seeds(&self, app: &App) -> Vec<Value> {
        let Some(active) = self.current().1 else {
            return Vec::new();
        };
        let firmware = app.machine.esp_info().map(|info| info.firmware_v);
        let Manifest {
            default, community, ..
        } = &active.manifest;
        default
            .iter()
            .chain(community)
            .filter(|entry| entry.seed && runs_here(entry, firmware.as_deref()))
            .map(|entry| entry.profile.clone())
            .collect()
    }

    /// The list was asked for: have [`run_refresher`] look for a newer one,
    /// unless one was looked for within [`REQUEST_COOLDOWN`]. Returns at
    /// once, whether a look was asked for; the answer never waits for it.
    ///
    /// Before the first look nothing is asked for. The Dial requests the
    /// list as it starts and on every reconnect, so a request arrives
    /// seconds after every start; the first look keeps the random delay the
    /// refresher gave it, or machines that start together would all ask in
    /// the same seconds.
    pub fn request_refresh(&self) -> bool {
        self.request_refresh_at(Instant::now())
    }

    pub(crate) fn request_refresh_at(&self, now: Instant) -> bool {
        if !self.online {
            return false;
        }
        {
            let mut state = self.state.lock();
            let due = state
                .last_look
                .is_some_and(|at| now.saturating_duration_since(at) >= REQUEST_COOLDOWN);
            if !due {
                return false;
            }
            state.last_look = Some(now);
        }
        self.wake.notify_one();
        true
    }
}

/// Whether this machine has the backend and the firmware `entry` asks for.
fn runs_here(entry: &Entry, firmware: Option<&str>) -> bool {
    backend_meets(entry.min_backend.as_deref())
        && firmware_meets(firmware, entry.min_firmware.as_deref())
}

fn md5_hex(bytes: &[u8]) -> String {
    hex::encode(Md5::digest(bytes))
}

/// Whether `path` holds exactly the artwork `image` names.
fn is_intact(path: &Path, image: &Image) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() == image.bytes)
        && std::fs::read(path).is_ok_and(|bytes| md5_hex(&bytes) == image.md5)
}
