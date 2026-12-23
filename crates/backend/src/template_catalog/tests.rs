//! The template catalog behind `GET /api/v1/profile/defaults` (the Dial's
//! `+`), through the real route table, with a loopback server standing in for
//! the published catalog. No test reaches the network.
//!
//! 1. **Regression that would reach a customer:** the `+` list shows the
//!    wrong channel's templates, loses templates because a download failed,
//!    keeps a template that was withdrawn, shows nothing at all, makes the
//!    Dial wait for the network when the menu opens, a catalog update changes
//!    or deletes a profile the user saved, a machine never gets an update
//!    because its one look a day failed, a Dial without the template
//!    picker starts new profiles from the wrong template, a new machine opens
//!    on an empty carousel, or one in use gets profiles nobody asked for.
//! 2. **Where the expected values come from:** the catalog contract this
//!    module's documentation states (`schema` 1, one manifest per channel, a
//!    higher `version` wins, artwork named by its MD5), the snapshot shipped
//!    in `profile_catalog/`, `simple_profile.json` for the fallback, the
//!    schedule `refresh.rs` documents, and the constants named in each
//!    assertion ([`REQUEST_COOLDOWN`], the limits in `manifest.rs`).
//! 3. **Bugs these catch that the rest of the suite does not:** the existing
//!    tests only ask for the list on a `stable` image and never publish
//!    anything, so they pass with the refresh removed, with every answer
//!    accepted, or with the handler waiting for the fetch.
//!
//! The tests that publish and fetch build their own package snapshot, so
//! refreshing `profile_catalog/` does not change what they assert. The ones
//! about the shipped snapshot say so in their name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use http::Method;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::manifest::{
    BACKEND_VERSION, IMAGE_ROUTE, MAX_IMAGE_BYTES, MAX_MANIFEST_BYTES, Manifest, firmware_meets,
    is_canonical_uuid, version_at_least,
};
use super::refresh::{Outcome, Schedule, http_client, refresh_on};
use super::{
    BASE_URL_VARIABLE, CHANNELS, REQUEST_COOLDOWN, TemplateCatalog, channel_for, is_intact,
    md5_hex, run_refresher,
};
use crate::app::App;
use crate::config::keys;
use crate::env::{BackendMode, Env};
use crate::testing::{call, json as reply_json};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn repo_json(relative: &str) -> Value {
    let text = std::fs::read_to_string(repo().join(relative)).expect(relative);
    serde_json::from_str(&text).expect(relative)
}

fn simple() -> Value {
    repo_json("simple_profile.json")
}

fn shipped_text(channel: &str) -> String {
    let path = repo().join(format!("profile_catalog/{channel}/manifest.json"));
    std::fs::read_to_string(path).expect("shipped manifest")
}

fn shipped_version(channel: &str) -> u64 {
    repo_json(&format!("profile_catalog/{channel}/manifest.json"))["version"]
        .as_u64()
        .expect("version")
}

/// The profiles of one list of the snapshot the package ships.
fn shipped(channel: &str, list: &str) -> Vec<Value> {
    repo_json(&format!("profile_catalog/{channel}/manifest.json"))[list]
        .as_array()
        .expect("list")
        .iter()
        .map(|entry| entry["profile"].clone())
        .collect()
}

fn shipped_lists(channel: &str) -> Value {
    json!({"default": shipped(channel, "default"), "community": shipped(channel, "community")})
}

/// A canonical UUID of our own, different for each `n`.
fn id(n: u8) -> String {
    format!("7e1d5a00-0000-4000-8000-0000000000{n:02x}")
}

fn artwork(tag: &str) -> Vec<u8> {
    format!("\u{89}PNG\r\n\u{1a}\n-{tag}").into_bytes()
}

fn file_name(artwork: &[u8]) -> String {
    format!("{}.png", md5_hex(artwork))
}

/// The `images` item of an artwork file.
fn listed(artwork: &[u8]) -> Value {
    json!({"name": file_name(artwork), "md5": md5_hex(artwork), "bytes": artwork.len()})
}

/// A valid profile of its own: Simple under another id and name, showing
/// `artwork` or no image.
fn template(id: &str, name: &str, artwork: Option<&[u8]>) -> Value {
    let mut profile = simple();
    profile["id"] = json!(id);
    profile["name"] = json!(name);
    let display = profile["display"].as_object_mut().expect("display");
    match artwork {
        Some(bytes) => display.insert(
            "image".into(),
            json!(format!("{IMAGE_ROUTE}{}", file_name(bytes))),
        ),
        None => display.shift_remove("image"),
    };
    profile
}

fn entry(profile: Value) -> Value {
    json!({"profile": profile, "seed": false, "min_backend": null, "min_firmware": null})
}

/// A template a new machine's carousel starts with.
fn seeded(profile: &Value) -> Value {
    json!({"profile": profile, "seed": true, "min_backend": null, "min_firmware": null})
}

fn requiring(profile: Value, min_backend: Option<&str>, min_firmware: Option<&str>) -> Value {
    json!({
        "profile": profile,
        "seed": false,
        "min_backend": min_backend,
        "min_firmware": min_firmware,
    })
}

fn manifest(
    channel: &str,
    version: u64,
    default: Vec<Value>,
    community: Vec<Value>,
    images: Vec<Value>,
) -> String {
    json!({
        "schema": 1,
        "channel": channel,
        "version": version,
        "generated_at": "2026-12-17T00:00:00Z",
        "source_commit": "0000000000000000000000000000000000000000",
        "default": default,
        "community": community,
        "images": images,
    })
    .to_string()
}

/// A manifest offering `templates` in `default`, listing `images`.
fn offering(channel: &str, version: u64, templates: &[&Value], images: &[&[u8]]) -> String {
    manifest(
        channel,
        version,
        templates.iter().map(|t| entry((*t).clone())).collect(),
        vec![],
        images.iter().map(|bytes| listed(bytes)).collect(),
    )
}

/// A package snapshot of our own making under `dir`.
fn write_package(dir: &Path, manifests: &[(&str, String)], images: &[&[u8]]) {
    for (channel, text) in manifests {
        std::fs::create_dir_all(dir.join(channel)).expect("channel folder");
        std::fs::write(dir.join(channel).join("manifest.json"), text).expect("manifest");
    }
    std::fs::create_dir_all(dir.join("images")).expect("images folder");
    for bytes in images {
        std::fs::write(dir.join("images").join(file_name(bytes)), bytes).expect("artwork");
    }
}

/// A backend on `root`, as `testing::app()` builds one, looking for its
/// catalog at `base` (nowhere when `None`). Booting twice on one `root` is a
/// restart.
fn boot(root: &Path, base: Option<&str>, configure: impl FnOnce(&mut Env)) -> Arc<App> {
    let mut env = Env::for_tests(root, BackendMode::Emulator);
    configure(&mut env);
    let base = base.map(str::to_string);
    App::new_with_lookup(
        env,
        Arc::new(crate::logging::LogHooks::default()),
        crate::sentry_reporting::Reporting::init(false),
        move |name| base.clone().filter(|_| name == BASE_URL_VARIABLE),
    )
}

/// The image says which channel it was built for (`/opt/image-build-channel`).
fn built_for(env: &Env, channel: &str) {
    let file = &env.paths.system.image_build_channel;
    std::fs::create_dir_all(file.parent().expect("opt")).expect("opt folder");
    std::fs::write(file, format!("{channel}\n")).expect("image channel");
}

async fn offered(app: &Arc<App>) -> Value {
    let reply = call(app, Method::GET, "/api/v1/profile/defaults", "").await;
    assert_eq!(reply.status_code(), 200);
    reply_json(&reply)
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .expect("list")
        .iter()
        .map(|profile| profile["name"].as_str().expect("name"))
        .collect()
}

async fn image_status(app: &Arc<App>, name: &str) -> u16 {
    call(app, Method::GET, &format!("{IMAGE_ROUTE}{name}"), "")
        .await
        .status_code()
}

/// Every file under `dir`, as its path from there.
fn files_under(dir: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, from: &Path, found: &mut BTreeSet<String>) {
        for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = file.path();
            if path.is_dir() {
                walk(&path, from, found);
            } else if let Ok(relative) = path.strip_prefix(from) {
                found.insert(relative.to_string_lossy().to_string());
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(dir, dir, &mut found);
    found
}

async fn wait_until(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

fn exactly(delay: Duration) -> RangeInclusive<Duration> {
    delay..=delay
}

const MS: Duration = Duration::from_millis(1);
const HOUR: Duration = Duration::from_secs(3600);

#[derive(Clone)]
struct Answer {
    status: StatusCode,
    location: Option<String>,
    body: Vec<u8>,
}

#[derive(Default)]
struct Shelf {
    files: HashMap<String, Answer>,
    requests: Vec<(String, Instant)>,
    stalled: bool,
}

/// The published catalog: a loopback server answering what the test put on
/// its shelf, 404 for the rest, and recording what was asked for and when.
struct Published {
    base: String,
    shelf: Arc<Mutex<Shelf>>,
    server: tokio::task::JoinHandle<()>,
}

impl Published {
    async fn start() -> Published {
        let shelf = Arc::new(Mutex::new(Shelf::default()));
        let served = shelf.clone();
        let router = Router::new().fallback(move |uri: Uri| {
            let shelf = served.clone();
            async move {
                let (stalled, answer) = {
                    let mut shelf = shelf.lock();
                    let arrived = Instant::now();
                    shelf.requests.push((uri.path().to_string(), arrived));
                    (shelf.stalled, shelf.files.get(uri.path()).cloned())
                };
                if stalled {
                    std::future::pending::<()>().await;
                }
                let answer = answer.unwrap_or(Answer {
                    status: StatusCode::NOT_FOUND,
                    location: None,
                    body: b"not found".to_vec(),
                });
                let mut headers = HeaderMap::new();
                if let Some(location) = answer.location.and_then(|l| l.parse().ok()) {
                    headers.insert(header::LOCATION, location);
                }
                (answer.status, headers, answer.body)
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Published {
            base: format!("http://{address}/v1"),
            shelf,
            server,
        }
    }

    fn answer(&self, path: &str, status: StatusCode, body: impl Into<Vec<u8>>) {
        let answer = Answer {
            status,
            location: None,
            body: body.into(),
        };
        self.shelf
            .lock()
            .files
            .insert(format!("/v1/{path}"), answer);
    }

    fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.answer(path, StatusCode::OK, body);
    }

    fn put_artwork(&self, bytes: &[u8]) {
        self.put(&format!("images/{}", file_name(bytes)), bytes);
    }

    /// Answer `path` with a redirect to `to`, another path of this server.
    fn redirect(&self, path: &str, status: StatusCode, to: &str) {
        let answer = Answer {
            status,
            location: Some(format!("{}/{to}", self.base)),
            body: Vec::new(),
        };
        self.shelf
            .lock()
            .files
            .insert(format!("/v1/{path}"), answer);
    }

    fn clear(&self) {
        let mut shelf = self.shelf.lock();
        shelf.files.clear();
        shelf.requests.clear();
    }

    fn requests(&self) -> Vec<String> {
        let shelf = self.shelf.lock();
        shelf
            .requests
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn arrivals(&self) -> Vec<Instant> {
        let shelf = self.shelf.lock();
        shelf.requests.iter().map(|(_, at)| *at).collect()
    }

    /// From now on every request is received and never answered.
    fn stall(&self) {
        self.shelf.lock().stalled = true;
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A machine on `beta` whose package offers `templates` at version 5, looking
/// for its catalog at `published`.
struct Machine {
    _root: tempfile::TempDir,
    _package: tempfile::TempDir,
    app: Arc<App>,
}

impl Machine {
    fn new(published: &Published, templates: &[&Value], images: &[&[u8]]) -> Machine {
        let package = tempfile::tempdir().expect("package");
        write_package(
            package.path(),
            &[("beta", offering("beta", 5, templates, images))],
            images,
        );
        let root = tempfile::tempdir().expect("root");
        let app = boot(root.path(), Some(&published.base), |env| {
            env.paths.template_catalog = package.path().to_path_buf();
            built_for(env, "beta");
        });
        app.profiles.init(&app);
        Machine {
            _root: root,
            _package: package,
            app,
        }
    }

    fn cache(&self) -> PathBuf {
        self.app.env.paths.template_catalog_cache.clone()
    }
}

// --- which list is served ---------------------------------------------------

/// Regression: a machine on a channel the catalog is not published for (the
/// `temperature` builds, a factory image, a development build without the
/// file) gets no templates, or another channel's.
/// Expected: [`CHANNELS`] and the rule in [`channel_for`]'s documentation;
/// each image must serve the manifest its package holds for that channel.
/// Catches: serving `stable` to every image, or an unknown channel resolving
/// to no manifest and falling to Simple.
#[tokio::test]
async fn the_channel_follows_the_image_and_any_other_uses_stable() {
    assert_eq!(CHANNELS, ["stable", "beta", "nightly"]);
    for (image, channel) in [
        (Some("stable"), "stable"),
        (Some("beta"), "beta"),
        (Some("nightly"), "nightly"),
        (Some("temperature"), "stable"),
        (Some("factory"), "stable"),
        (Some(""), "stable"),
        (None, "stable"),
    ] {
        assert_eq!(channel_for(image), channel, "{image:?}");
    }

    let package = tempfile::tempdir().expect("package");
    let manifests: Vec<(&str, String)> = CHANNELS
        .iter()
        .zip(1..)
        .map(|(channel, n)| {
            let only = template(&id(n), &format!("Only on {channel}"), None);
            (*channel, offering(channel, 3, &[&only], &[]))
        })
        .collect();
    write_package(package.path(), &manifests, &[]);

    for (image, expected) in [
        (Some("beta"), "Only on beta"),
        (Some("nightly"), "Only on nightly"),
        (Some("stable"), "Only on stable"),
        (Some("temperature"), "Only on stable"),
        (None, "Only on stable"),
    ] {
        let root = tempfile::tempdir().expect("root");
        let app = boot(root.path(), None, |env| {
            env.paths.template_catalog = package.path().to_path_buf();
            if let Some(image) = image {
                built_for(env, image);
            }
        });
        let list = offered(&app).await;
        assert_eq!(names(&list["default"]), [expected], "image {image:?}");
        assert_eq!(list["community"], json!([]));
    }
}

/// Regression: a machine that never goes online offers Simple alone, or
/// templates without artwork, because the snapshot in the package is not what
/// the backend accepts (a hand edit, a refresh from a broken publish).
/// Expected: the catalog contract (`index.json` lists the channels and every
/// artwork file; each manifest passes [`Manifest::parse`]; artwork is named
/// by the MD5 of its bytes), and that a template loads into the machine
/// (`profile::prepare_for_esp32`, what choosing it runs).
/// Catches: a manifest of the wrong schema or channel, an invalid profile, a
/// profile that does not compile for the ESP32, artwork missing from the
/// package or changed without its name.
#[test]
fn the_shipped_snapshot_is_a_valid_catalog_with_its_artwork() {
    let catalog = repo().join("profile_catalog");
    let index = repo_json("profile_catalog/index.json");
    assert_eq!(index["schema"], 1);
    assert_eq!(index["channels"], json!(CHANNELS));
    let indexed: Vec<&str> = index["images"]
        .as_array()
        .expect("images")
        .iter()
        .map(|image| image["name"].as_str().expect("name"))
        .collect();

    for channel in CHANNELS {
        let text = shipped_text(channel);
        assert_eq!(text, crate::bundled::template_manifest(channel));
        let manifest = Manifest::parse(&text, channel)
            .unwrap_or_else(|error| panic!("{channel}/manifest.json: {error}"));
        assert!(!manifest.default.is_empty(), "{channel} offers nothing");
        for image in &manifest.images {
            assert!(
                is_intact(&catalog.join("images").join(&image.name), image),
                "{channel}: artwork {} is missing or does not match its MD5",
                image.name
            );
            assert!(indexed.contains(&image.name.as_str()), "{}", image.name);
        }
        for template in manifest.default.iter().chain(&manifest.community) {
            let id = &template.profile["id"];
            assert!(
                template.profile["display"]["image"].is_string(),
                "{channel}: template {id} has no artwork"
            );
            profile::prepare_for_esp32(
                &template.profile,
                &profile::ProgramSettings::default(),
                &mut profile::ReferenceIds::default(),
            )
            .unwrap_or_else(|error| panic!("{channel}: template {id} does not load: {error}"));
        }
    }
    let files = files_under(&catalog.join("images"));
    let expected: BTreeSet<String> = indexed.iter().map(|name| name.to_string()).collect();
    assert_eq!(files, expected, "artwork the index does not list, or lacks");
}

/// Regression: on a machine whose Dial has no template picker, `+` starts a
/// new profile from another template than Simple, and the Dial journeys of
/// the integration suite lose the profile they build on. Every such Dial
/// takes `default[0]` as the template of a new profile
/// (`qt/qml/Dial/Core/Profiles.qml`, `simpleProfile`).
/// Expected: the id of `simple_profile.json` and the name `Simple` first in
/// `default` on every channel of the shipped snapshot.
/// Catches: a snapshot refreshed from a publish that moved Simple down the
/// list.
#[test]
fn the_shipped_snapshot_offers_simple_first() {
    let simple = simple();
    for channel in CHANNELS {
        let first = &shipped(channel, "default")[0];
        assert_eq!(first["id"], simple["id"], "{channel}");
        assert_eq!(first["name"], "Simple", "{channel}");
    }
}

/// Regression: a new machine opens on an empty carousel, or on another profile
/// than Simple. It has never been online, so it starts with what the snapshot
/// in its package seeds, whatever is published by then.
/// Expected: Simple first and other profiles after it, on every channel's
/// image. Which ones is ProfileDefaults' choice (`seed` in its catalog.json),
/// so the list is not repeated here.
/// Catches: a snapshot refreshed from a publish without seeds, or with another
/// one ahead of Simple.
#[tokio::test]
async fn a_new_machine_starts_on_simple_with_the_shipped_snapshot() {
    for channel in CHANNELS {
        let root = tempfile::tempdir().expect("root");
        let app = boot(root.path(), None, |env| built_for(env, channel));
        app.profiles.init(&app);
        let list = carousel(&app).await;
        assert_eq!(names(&list)[0], "Simple", "{channel}");
        assert!(names(&list).len() > 1, "{channel}");
        assert_eq!(app.profiles.hover().to_value()["id"], simple()["id"]);
    }
}

/// Regression: a package that lost `profile_catalog/` (as a Python .deb once
/// lost a data folder) offers Simple alone instead of its channel's
/// templates.
/// Expected: the manifests built into the binary are the shipped files, so
/// the answer equals the shipped `beta` lists.
/// Catches: the built-in fallback missing for a channel, or wired to the
/// wrong one.
#[tokio::test]
async fn a_package_without_the_catalog_serves_the_built_in_manifest() {
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| {
        env.paths.template_catalog = env.paths.package_root.join("no-such-folder");
        built_for(env, "beta");
    });
    assert_eq!(offered(&app).await, shipped_lists("beta"));
}

/// Regression: the `+` screen is empty, with no way to make a profile, when
/// the package's manifest is unreadable and nothing was ever fetched.
/// Expected: `simple_profile.json`, the profile built into the backend.
/// Catches: an unusable catalog answering `"default": []`.
#[tokio::test]
async fn without_a_usable_manifest_the_list_is_the_built_in_simple() {
    let package = tempfile::tempdir().expect("package");
    write_package(package.path(), &[("stable", "{not json".into())], &[]);
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| {
        env.paths.template_catalog = package.path().to_path_buf();
    });
    assert_eq!(app.templates.version(), None);
    assert_eq!(
        offered(&app).await,
        json!({"default": [simple()], "community": []})
    );
}

/// Regression: a factory machine in limited access offers the catalog's
/// templates instead of the one profile it is allowed to run.
/// Expected: `simple_profile.json` alone, as `SimpleProfile::defaults`
/// answers, on a machine whose catalog holds two other templates.
/// Catches: the catalog answering before the limited-access check.
#[tokio::test]
async fn limited_access_offers_simple_alone_whatever_the_catalog_holds() {
    let published = Published::start().await;
    let (one, two) = (template(&id(1), "One", None), template(&id(2), "Two", None));
    let machine = Machine::new(&published, &[&one, &two], &[]);
    let app = &machine.app;
    assert_eq!(names(&offered(app).await["default"]), ["One", "Two"]);
    app.config
        .set(keys::USER, keys::UPDATE_CHANNEL, json!("factory"));
    assert_eq!(
        offered(app).await,
        json!({"default": [simple()], "community": []})
    );
}

/// Regression: a template that needs a newer backend or firmware is offered
/// on a machine that cannot run it; or one such template, written for a
/// schema this backend does not know, costs older machines the whole list.
/// Expected: the manifest's order without the entries whose `min_backend`
/// ([`BACKEND_VERSION`], number by number) or `min_firmware` (the release the
/// ESP32 reports) is not met; null asks for nothing; unknown firmware meets
/// no requirement; a requirement that cannot be read, an empty string
/// included, is not met.
/// Catches: requirements ignored, compared as text (`0.10` below `0.9`), an
/// empty requirement read as none, or a gated template validated against
/// this backend's schema.
#[tokio::test]
async fn templates_asking_for_more_than_the_machine_has_are_left_out() {
    assert!(version_at_least("0.1.0", "0.1"));
    assert!(version_at_least("0.10.0", "0.9"));
    assert!(!version_at_least("0.1.0", "0.1.1"));
    assert!(!version_at_least("0.1.0", "soon"));
    assert!(!version_at_least("0.1.0", ""));
    assert!(!version_at_least("0.1.0", " "));
    assert!(firmware_meets(None, None));
    assert!(!firmware_meets(None, Some("1.0.0")));
    assert!(firmware_meets(Some("1.10.0-beta-3-gabc"), Some("1.9")));
    assert!(!firmware_meets(Some("1.4.2"), Some("not a version")));
    assert!(!firmware_meets(Some("1.4.2"), Some("")));

    let package = tempfile::tempdir().expect("package");
    let from_the_future = json!({"id": id(2), "name": "Future", "stages": "a newer schema"});
    write_package(
        package.path(),
        &[(
            "stable",
            manifest(
                "stable",
                2,
                vec![
                    entry(template(&id(1), "Any", None)),
                    requiring(from_the_future, Some("99.0"), None),
                    requiring(
                        template(&id(3), "This backend", None),
                        Some(BACKEND_VERSION),
                        None,
                    ),
                    requiring(template(&id(4), "Firmware 1.5", None), None, Some("1.5.0")),
                    requiring(template(&id(5), "Firmware 1.0", None), None, Some("1.0")),
                    requiring(template(&id(7), "Empty backend", None), Some(""), None),
                    requiring(template(&id(8), "Empty firmware", None), None, Some("")),
                ],
                vec![requiring(
                    template(&id(6), "Shared 1.5", None),
                    None,
                    Some("1.5"),
                )],
                vec![],
            ),
        )],
        &[],
    );
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| {
        env.paths.template_catalog = package.path().to_path_buf();
    });
    let reports = |firmware: &str| {
        app.machine.state.lock().esp_info = Some(esp::EspInfo {
            firmware_v: firmware.into(),
            ..esp::EspInfo::default()
        });
    };

    let list = offered(&app).await;
    assert_eq!(names(&list["default"]), ["Any", "This backend"]);
    assert_eq!(list["community"], json!([]));

    reports("1.4.2-beta-12-gabcdef0");
    assert_eq!(
        names(&offered(&app).await["default"]),
        ["Any", "This backend", "Firmware 1.0"]
    );

    reports("1.5.0");
    let list = offered(&app).await;
    assert_eq!(
        names(&list["default"]),
        ["Any", "This backend", "Firmware 1.5", "Firmware 1.0"]
    );
    assert_eq!(names(&list["community"]), ["Shared 1.5"]);
}

// --- artwork ----------------------------------------------------------------

/// Regression: the templates in the `+` list show no image, at once or after
/// the first profile is deleted: the image cleanup removes every file no
/// saved profile uses, and no saved profile uses a template's artwork.
/// Expected: each shipped `beta` template's `display.image` answers 200 with
/// the bytes its name is the MD5 of, before and after the cleanup runs.
/// Catches: artwork not copied to the image folder at boot, or not kept by
/// `delete_unused_images` (the second run deletes it then).
#[tokio::test]
async fn template_artwork_is_served_and_survives_the_image_cleanup() {
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| built_for(env, "beta"));
    app.profiles.init(&app);
    app.profiles.delete_unused_images();
    app.profiles.delete_unused_images();

    let list = offered(&app).await;
    let templates = list["default"].as_array().expect("default");
    assert_eq!(templates, &shipped("beta", "default"));
    for template in templates {
        let image = template["display"]["image"].as_str().expect("image");
        let reply = call(&app, Method::GET, image, "").await;
        assert_eq!(reply.status_code(), 200, "{image}");
        assert_eq!(format!("{IMAGE_ROUTE}{}.png", md5_hex(reply.body())), image);
    }
}

// --- taking a newer list ----------------------------------------------------

/// Regression: a template published after the image was built never reaches
/// the machine, a template withdrawn stays in the `+` list, or the new one
/// shows without its image.
/// Expected: the published manifest, in its order; the contract's paths
/// (`<base>/<channel>/manifest.json`, `<base>/images/<name>`); artwork the
/// package already has is not downloaded again; the cache holds the manifest
/// and exactly its artwork.
/// Catches: a refresh that fetches and does not switch, that merges instead
/// of replacing (removals lost), that asks for another channel, that
/// downloads what it has, or that does not make new artwork servable.
#[tokio::test]
async fn a_newer_manifest_replaces_the_list_and_can_remove_templates() {
    let published = Published::start().await;
    let (kept_art, withdrawn_art, fresh_art) =
        (artwork("kept"), artwork("withdrawn"), artwork("fresh"));
    let kept = template(&id(1), "Kept", Some(&kept_art));
    let withdrawn = template(&id(2), "Withdrawn", Some(&withdrawn_art));
    let machine = Machine::new(
        &published,
        &[&kept, &withdrawn],
        &[&kept_art, &withdrawn_art],
    );
    let app = &machine.app;
    assert_eq!(app.templates.channel(), "beta");
    assert_eq!(app.templates.version(), Some(5));
    assert_eq!(
        offered(app).await,
        json!({"default": [kept, withdrawn], "community": []})
    );

    let fresh = template(&id(3), "Fresh", Some(&fresh_art));
    let shared = template(&id(4), "Shared", None);
    let text = manifest(
        "beta",
        6,
        vec![entry(kept.clone()), entry(fresh.clone())],
        vec![entry(shared.clone())],
        vec![listed(&kept_art), listed(&fresh_art)],
    );
    published.put("beta/manifest.json", text.clone());
    published.put_artwork(&fresh_art);

    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(6));

    assert_eq!(
        offered(app).await,
        json!({"default": [kept, fresh], "community": [shared]})
    );
    let image = call(
        app,
        Method::GET,
        &format!("{IMAGE_ROUTE}{}", file_name(&fresh_art)),
        "",
    )
    .await;
    assert_eq!(image.status_code(), 200);
    assert_eq!(image.body(), fresh_art);
    assert_eq!(
        published.requests(),
        [
            "/v1/beta/manifest.json".to_string(),
            format!("/v1/images/{}", file_name(&fresh_art)),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(machine.cache().join("beta/manifest.json")).expect("cached"),
        text
    );
    assert_eq!(
        files_under(&machine.cache()),
        BTreeSet::from([
            "beta/manifest.json".to_string(),
            format!("images/{}", file_name(&kept_art)),
            format!("images/{}", file_name(&fresh_art)),
        ])
    );

    // The next list withdraws Fresh: its artwork leaves the cache with it.
    published.put(
        "beta/manifest.json",
        offering("beta", 7, &[&kept], &[&kept_art]),
    );
    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(7));
    assert_eq!(
        files_under(&machine.cache()),
        BTreeSet::from([
            "beta/manifest.json".to_string(),
            format!("images/{}", file_name(&kept_art)),
        ])
    );
}

/// Regression: a failed, empty, stale or broken answer from the catalog
/// empties or changes the `+` list (a removal must only come from a valid,
/// newer manifest); artwork that is not what the manifest names is kept; a
/// template whose id is not a UUID is served (a client saves the profile
/// made from it as `<profiles>/<id>.json`); or what a refused manifest
/// brought stays on the disk for good.
/// Expected: the acceptance rule in `refresh.rs`: 200, parses, `schema` 1,
/// this channel, a higher `version`, every profile valid with a canonical
/// UUID as its id, every image listed and matching its size and MD5, within
/// [`MAX_MANIFEST_BYTES`] and [`MAX_IMAGE_BYTES`]. The last step publishes an
/// acceptable manifest on the same setup, so each refusal is the planted
/// defect and not the fixture.
/// Catches: any of these checks dropped; each case fails alone when its
/// check is removed.
#[tokio::test]
async fn an_unacceptable_answer_changes_nothing() {
    let published = Published::start().await;
    let first = template(&id(1), "First", None);
    let second = template(&id(2), "Second", None);
    let machine = Machine::new(&published, &[&first, &second], &[]);
    let app = &machine.app;
    let before = offered(app).await;
    assert_eq!(before, json!({"default": [first, second], "community": []}));

    let art = artwork("art");
    let other = template(&id(3), "Other", Some(&art));
    let acceptable = |version: u64| offering("beta", version, &[&other], &[&art]);
    let with = |profile: &Value| offering("beta", 6, &[profile], &[&art]).into_bytes();
    let mut broken_profile = other.clone();
    broken_profile["stages"] = json!("not a list");
    let mut unlisted_image = other.clone();
    unlisted_image["display"]["image"] = json!(format!("{IMAGE_ROUTE}{}", file_name(b"nowhere")));
    let mut path_as_id = other.clone();
    path_as_id["id"] = json!("../../evil");
    let mut shouted_id = other.clone();
    shouted_id["id"] = json!(id(3).to_uppercase());
    let mut numbered_id = other.clone();
    numbered_id["id"] = json!(3);
    let padded = format!("{}{}", acceptable(6), " ".repeat(MAX_MANIFEST_BYTES));
    let same_size_wrong_bytes = artwork("ART");
    assert_eq!(same_size_wrong_bytes.len(), art.len());
    let also_listing = |image: Value| {
        manifest(
            "beta",
            6,
            vec![entry(other.clone())],
            vec![],
            vec![listed(&art), image],
        )
        .into_bytes()
    };

    type Case = (&'static str, StatusCode, Vec<u8>, Option<Vec<u8>>, bool);
    let good_art = Some(art.clone());
    let ok = StatusCode::OK;
    let cases: Vec<Case> = vec![
        (
            "nothing published",
            StatusCode::NOT_FOUND,
            vec![],
            None,
            false,
        ),
        (
            "an error page with a good manifest in it",
            StatusCode::INTERNAL_SERVER_ERROR,
            acceptable(6).into(),
            good_art.clone(),
            false,
        ),
        ("an empty body", ok, vec![], good_art.clone(), false),
        ("not JSON", ok, b"<html>".to_vec(), good_art.clone(), false),
        ("a list", ok, b"[]".to_vec(), good_art.clone(), false),
        (
            "another schema",
            ok,
            acceptable(6).replace("\"schema\":1", "\"schema\":2").into(),
            good_art.clone(),
            false,
        ),
        (
            "another channel's manifest",
            ok,
            acceptable(6)
                .replace("\"channel\":\"beta\"", "\"channel\":\"stable\"")
                .into(),
            good_art.clone(),
            false,
        ),
        (
            "the same version",
            ok,
            acceptable(5).into(),
            good_art.clone(),
            true,
        ),
        (
            "an older version",
            ok,
            acceptable(4).into(),
            good_art.clone(),
            true,
        ),
        (
            "a profile the schema refuses",
            ok,
            with(&broken_profile),
            good_art.clone(),
            false,
        ),
        (
            "an image the manifest does not list",
            ok,
            with(&unlisted_image),
            good_art.clone(),
            false,
        ),
        (
            "a profile id that is a path",
            ok,
            with(&path_as_id),
            good_art.clone(),
            false,
        ),
        (
            "a profile id in capitals",
            ok,
            with(&shouted_id),
            good_art.clone(),
            false,
        ),
        (
            "a profile id that is a number",
            ok,
            with(&numbered_id),
            good_art.clone(),
            false,
        ),
        (
            "the same profile twice",
            ok,
            offering("beta", 6, &[&other, &other], &[&art]).into(),
            good_art.clone(),
            false,
        ),
        (
            "an image name that is a path",
            ok,
            also_listing(
                json!({"name": "../../evil.png", "md5": md5_hex(&art), "bytes": art.len()}),
            ),
            good_art.clone(),
            false,
        ),
        (
            "an image over the size limit",
            ok,
            also_listing(json!({
                "name": file_name(b"huge"),
                "md5": md5_hex(b"huge"),
                "bytes": MAX_IMAGE_BYTES + 1,
            })),
            good_art.clone(),
            false,
        ),
        (
            "a manifest over the size limit",
            ok,
            padded.into(),
            good_art,
            false,
        ),
        (
            "artwork that is not published",
            ok,
            acceptable(6).into(),
            None,
            false,
        ),
        (
            "artwork with other bytes",
            ok,
            acceptable(6).into(),
            Some(same_size_wrong_bytes),
            false,
        ),
        (
            "artwork cut short",
            ok,
            acceptable(6).into(),
            Some(art[..art.len() - 1].to_vec()),
            false,
        ),
        (
            "artwork longer than listed",
            ok,
            acceptable(6).into(),
            Some([art.as_slice(), b"more"].concat()),
            false,
        ),
    ];
    let unchanged = async |case: &str| {
        assert_eq!(offered(app).await, before, "{case}");
        assert_eq!(app.templates.version(), Some(5), "{case}");
        assert_eq!(
            files_under(&machine.cache()),
            BTreeSet::new(),
            "{case}: something stayed in the cache"
        );
        assert_eq!(image_status(app, &file_name(&art)).await, 404, "{case}");
    };
    for (case, status, body, served_art, not_newer) in cases {
        published.clear();
        published.answer("beta/manifest.json", status, body);
        if let Some(bytes) = served_art {
            published.put(&format!("images/{}", file_name(&art)), bytes);
        }
        let outcome = app.templates.check_now(app).await;
        if not_newer {
            assert_eq!(outcome, Outcome::NotNewer, "{case}");
        } else {
            assert!(matches!(outcome, Outcome::Failed(_)), "{case}: {outcome:?}");
        }
        unchanged(case).await;
    }
    let user_data = machine.cache().parent().expect("user data").to_path_buf();
    assert!(!user_data.join("evil.png").exists());

    // Two artwork files, the second never published: the first one, fetched
    // and good, does not stay behind.
    let second_art = artwork("second");
    let also = template(&id(4), "Also", Some(&second_art));
    published.clear();
    published.put(
        "beta/manifest.json",
        offering("beta", 6, &[&other, &also], &[&art, &second_art]),
    );
    published.put_artwork(&art);
    let outcome = app.templates.check_now(app).await;
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    assert_eq!(
        published.requests(),
        [
            "/v1/beta/manifest.json".to_string(),
            format!("/v1/images/{}", file_name(&art)),
            format!("/v1/images/{}", file_name(&second_art)),
        ]
    );
    unchanged("the second artwork missing").await;

    published.clear();
    published.put("beta/manifest.json", acceptable(6));
    published.put_artwork(&art);
    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(6));
    assert_eq!(
        offered(app).await,
        json!({"default": [other], "community": []})
    );
}

/// Regression: the catalog is fetched from wherever an answer points, another
/// host or plain http included, so whoever can answer for the catalog's
/// address once can serve a machine its templates from anywhere.
/// Expected: a redirect is an answer that is not 200: refused, its target
/// never asked for, for the manifest and for artwork alike; and without an
/// explicit base the client speaks https only ([`http_client`]).
/// Catches: redirects followed (reqwest's default), or plain http accepted
/// for the built-in address.
#[tokio::test]
async fn a_redirect_is_refused_and_plain_http_only_spoken_to_an_explicit_base() {
    let published = Published::start().await;
    let first = template(&id(1), "First", None);
    let machine = Machine::new(&published, &[&first], &[]);
    let app = &machine.app;
    let before = offered(app).await;
    let art = artwork("art");
    let other = template(&id(2), "Other", Some(&art));
    let newer = offering("beta", 6, &[&other], &[&art]);

    for status in [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ] {
        published.clear();
        published.redirect("beta/manifest.json", status, "moved/manifest.json");
        published.put("moved/manifest.json", newer.clone());
        published.put_artwork(&art);
        let outcome = app.templates.check_now(app).await;
        assert!(
            matches!(outcome, Outcome::Failed(_)),
            "{status}: {outcome:?}"
        );
        assert_eq!(published.requests(), ["/v1/beta/manifest.json"], "{status}");
        assert_eq!(offered(app).await, before, "{status}");
    }

    // The manifest is good and its artwork answers with a redirect.
    published.clear();
    published.put("beta/manifest.json", newer.clone());
    let image = format!("images/{}", file_name(&art));
    published.redirect(&image, StatusCode::FOUND, "moved/art.png");
    published.put("moved/art.png", art.clone());
    let outcome = app.templates.check_now(app).await;
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    assert_eq!(
        published.requests(),
        ["/v1/beta/manifest.json".to_string(), format!("/v1/{image}")]
    );
    assert_eq!(offered(app).await, before);
    assert_eq!(files_under(&machine.cache()), BTreeSet::new());

    // The same server, asked the way the built-in address is: not even
    // connected to, because it is not https.
    published.clear();
    published.put("beta/manifest.json", newer);
    let url = format!("{}/beta/manifest.json", published.base);
    let strict = http_client(true).expect("client");
    assert!(strict.get(&url).send().await.is_err());
    assert_eq!(published.requests(), Vec::<String>::new());
    let lenient = http_client(false).expect("client");
    let answer = lenient.get(&url).send().await.expect("answer");
    assert_eq!(answer.status(), StatusCode::OK);
}

/// Regression: a manifest published with nothing in it (every template
/// withdrawn, or a publishing mistake) leaves the `+` screen with no way to
/// create a profile.
/// Expected: the manifest is acceptable, so it is taken (version 6), and the
/// list falls back to `simple_profile.json`.
/// Catches: answering `"default": []`, or refusing the manifest and keeping
/// templates that were withdrawn.
#[tokio::test]
async fn a_newer_manifest_with_empty_lists_offers_simple_alone() {
    let published = Published::start().await;
    let (one, two) = (template(&id(1), "One", None), template(&id(2), "Two", None));
    let machine = Machine::new(&published, &[&one, &two], &[]);
    let app = &machine.app;
    assert_eq!(names(&offered(app).await["default"]), ["One", "Two"]);

    published.put("beta/manifest.json", offering("beta", 6, &[], &[]));
    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(6));
    assert_eq!(app.templates.version(), Some(6));
    assert_eq!(
        offered(app).await,
        json!({"default": [simple()], "community": []})
    );
}

/// Regression: a catalog update rewrites, renames or deletes a profile the
/// user saved (one made from a template keeps the template's id when the
/// client does not change it), reorders the carousel, or takes away the
/// image a saved profile shows when its template is withdrawn.
/// Expected: the profile files, `GET /profile/list` and the stored order are
/// byte for byte what they were; only `/profile/defaults` changes.
/// Catches: an update that goes through `save_profile` or `delete_profile`,
/// or that removes artwork still in use; and, the other way, artwork of a
/// withdrawn template nobody uses being kept forever.
#[tokio::test]
async fn a_catalog_update_leaves_saved_profiles_alone() {
    let published = Published::start().await;
    let (revised_art, used_art, unused_art) =
        (artwork("revised"), artwork("used"), artwork("unused"));
    let original = template(&id(1), "Original", Some(&revised_art));
    let used = template(&id(2), "Used", Some(&used_art));
    let unused = template(&id(3), "Unused", Some(&unused_art));
    let machine = Machine::new(
        &published,
        &[&original, &used, &unused],
        &[&revised_art, &used_art, &unused_art],
    );
    let app = &machine.app;

    // One saved under the template's own id, one under a new id.
    let mut mine = original.clone();
    mine["name"] = json!("Mine");
    let mut from_used = used.clone();
    from_used["id"] = json!(id(9));
    from_used["name"] = json!("From Used");
    for profile in [&mine, &from_used] {
        let saved = call(
            app,
            Method::POST,
            "/api/v1/profile/save",
            profile.to_string(),
        )
        .await;
        assert_eq!(saved.status_code(), 200);
    }
    let files = || -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(&app.env.paths.profiles)
            .expect("profiles")
            .map(|file| {
                let path = file.expect("file").path();
                let name = path
                    .file_name()
                    .expect("name")
                    .to_string_lossy()
                    .to_string();
                (name, std::fs::read(&path).expect("profile file"))
            })
            .collect()
    };
    let saved_files = files();
    assert_eq!(saved_files.len(), 3, "the two saved and Manual mode");
    let listed_before = call(app, Method::GET, "/api/v1/profile/list?full=true", "").await;
    let order_before = app.config.get(keys::USER, keys::PROFILE_ORDER);
    assert_eq!(image_status(app, &file_name(&unused_art)).await, 200);

    // The first template changes, the other two are withdrawn.
    let mut revised = original.clone();
    revised["name"] = json!("Revised");
    revised["temperature"] = json!(91);
    published.put(
        "beta/manifest.json",
        offering("beta", 6, &[&revised], &[&revised_art]),
    );
    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(6));
    app.profiles.delete_unused_images();

    assert_eq!(names(&offered(app).await["default"]), ["Revised"]);
    assert_eq!(files(), saved_files);
    let listed_after = call(app, Method::GET, "/api/v1/profile/list?full=true", "").await;
    assert_eq!(listed_after.body(), listed_before.body());
    assert_eq!(
        app.config.get(keys::USER, keys::PROFILE_ORDER),
        order_before
    );
    let kept = call(
        app,
        Method::GET,
        &format!("/api/v1/profile/get/{}", id(1)),
        "",
    )
    .await;
    assert_eq!(reply_json(&kept)["name"], "Mine");
    assert_eq!(reply_json(&kept)["temperature"], mine["temperature"]);
    // Still shown by a saved profile, and shown by nobody.
    assert_eq!(image_status(app, &file_name(&used_art)).await, 200);
    assert_eq!(image_status(app, &file_name(&unused_art)).await, 404);
}

// --- the cache --------------------------------------------------------------

/// Regression: after a restart a machine goes back to the list its image was
/// built with (and withdrawn templates return) until it is online again; or
/// it serves a cached list whose artwork was damaged, another channel's, or
/// one older than the package a system update just installed.
/// Expected: the rule in this module's documentation: of the package's
/// manifest and the cached one for this channel, the valid one with the
/// higher version. The versions here are counted from the shipped ones.
/// Catches: the cache never read at boot, read without checking its artwork,
/// shared between channels, or preferred over a newer package.
#[tokio::test]
async fn the_last_list_fetched_is_served_after_a_restart_while_it_is_intact() {
    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let shipped_beta = shipped_version("beta");
    let art = artwork("cached");
    let fetched = template(&id(1), "Fetched", Some(&art));
    {
        let app = boot(root.path(), Some(&published.base), |env| {
            built_for(env, "beta")
        });
        published.put(
            "beta/manifest.json",
            offering("beta", shipped_beta + 7, &[&fetched], &[&art]),
        );
        published.put_artwork(&art);
        assert_eq!(
            app.templates.check_now(&app).await,
            Outcome::Updated(shipped_beta + 7)
        );
    }

    // Restarted with no network: the list it fetched, artwork included.
    let app = boot(root.path(), None, |env| built_for(env, "beta"));
    app.profiles.init(&app);
    assert_eq!(app.templates.version(), Some(shipped_beta + 7));
    assert_eq!(
        offered(&app).await,
        json!({"default": [fetched], "community": []})
    );
    assert_eq!(image_status(&app, &file_name(&art)).await, 200);

    // An image built for another channel does not serve beta's cache.
    let nightly = boot(root.path(), None, |env| built_for(env, "nightly"));
    assert_eq!(
        nightly.templates.version(),
        Some(shipped_version("nightly"))
    );
    assert_eq!(offered(&nightly).await, shipped_lists("nightly"));

    // A system update brought a package newer than the cache.
    let package = tempfile::tempdir().expect("package");
    let newer = template(&id(2), "Newer", None);
    write_package(
        package.path(),
        &[("beta", offering("beta", shipped_beta + 9, &[&newer], &[]))],
        &[],
    );
    let updated = boot(root.path(), None, |env| {
        env.paths.template_catalog = package.path().to_path_buf();
        built_for(env, "beta");
    });
    assert_eq!(updated.templates.version(), Some(shipped_beta + 9));
    assert_eq!(names(&offered(&updated).await["default"]), ["Newer"]);

    // Damaged artwork, then a damaged manifest: back to the package's list.
    let cache = app.env.paths.template_catalog_cache.clone();
    let cached_art = cache.join("images").join(file_name(&art));
    std::fs::write(&cached_art, artwork("CACHED")).expect("damage the artwork");
    let damaged = boot(root.path(), None, |env| built_for(env, "beta"));
    assert_eq!(damaged.templates.version(), Some(shipped_beta));
    assert_eq!(offered(&damaged).await, shipped_lists("beta"));
    std::fs::write(&cached_art, &art).expect("restore the artwork");
    std::fs::write(cache.join("beta/manifest.json"), "{\"schema\": 1, ").expect("cut the manifest");
    let cut = boot(root.path(), None, |env| built_for(env, "beta"));
    assert_eq!(cut.templates.version(), Some(shipped_beta));
}

/// Regression: the backend does not start (no Dial, no brewing) because the
/// manifest left in the cache makes the code that reads it panic: a damaged
/// file, or a validator bug that only that input meets, on every boot until
/// someone removes the file by hand.
/// Expected: a panic while reading the cache is an unusable cache
/// (`read_cache_with`'s documentation), and the same file is still read by a
/// reader that does not panic.
/// Catches: the cache read without the guard: the panic below would unwind
/// out of the call and fail the test.
#[tokio::test]
async fn a_cache_that_panics_its_reader_is_ignored() {
    let published = Published::start().await;
    let one = template(&id(1), "One", None);
    let machine = Machine::new(&published, &[&one], &[]);
    let app = &machine.app;
    let two = template(&id(2), "Two", None);
    published.put("beta/manifest.json", offering("beta", 6, &[&two], &[]));
    assert_eq!(app.templates.check_now(app).await, Outcome::Updated(6));

    let unreadable = app
        .templates
        .read_cache_with("beta", |_, _| panic!("a validator bug on this very input"));
    assert_eq!(unreadable, None);
    let readable = app.templates.read_cache("beta");
    assert_eq!(readable.map(|cached| cached.version), Some(6));
}

/// Regression: a machine whose image changed channel and came back (a beta
/// image, then a nightly one, then beta again) lost the artwork of the list
/// it had fetched for the first, so it fell back to its package's older
/// list.
/// Expected: the cache folder for artwork is shared by the channels, so an
/// update keeps every file a cached manifest lists, whichever its channel.
/// Catches: an update removing every file its own manifest does not list.
#[tokio::test]
async fn an_update_keeps_the_artwork_another_channels_cache_uses() {
    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let (beta_art, nightly_art) = (artwork("beta"), artwork("nightly"));
    let on_beta = template(&id(1), "On beta", Some(&beta_art));
    let on_nightly = template(&id(2), "On nightly", Some(&nightly_art));
    let (beta, nightly) = (shipped_version("beta") + 1, shipped_version("nightly") + 1);
    published.put(
        "beta/manifest.json",
        offering("beta", beta, &[&on_beta], &[&beta_art]),
    );
    published.put(
        "nightly/manifest.json",
        offering("nightly", nightly, &[&on_nightly], &[&nightly_art]),
    );
    published.put_artwork(&beta_art);
    published.put_artwork(&nightly_art);

    for (channel, version) in [("beta", beta), ("nightly", nightly)] {
        let app = boot(root.path(), Some(&published.base), |env| {
            built_for(env, channel)
        });
        let outcome = app.templates.check_now(&app).await;
        assert_eq!(outcome, Outcome::Updated(version), "{channel}");
    }

    let back = boot(root.path(), None, |env| built_for(env, "beta"));
    back.profiles.init(&back);
    assert_eq!(back.templates.version(), Some(beta));
    assert_eq!(names(&offered(&back).await["default"]), ["On beta"]);
    assert_eq!(image_status(&back, &file_name(&beta_art)).await, 200);
}

// --- when the refresher looks ------------------------------------------------

/// Regression: every machine that restarts at the same moment (a power cut,
/// the nightly restart) asks the catalog in the same seconds, because the
/// Dial requests the list as it starts and that request starts the look; or
/// the `+` screen freezes on a slow or captive network.
/// Expected: the first look comes no sooner than its own delay
/// ([`Schedule::first`], 600 ms here), whatever is requested before; the list
/// is answered at once, before the look and while it hangs; a request during
/// the look starts no other.
/// Catches: a request bringing the first look forward (it would arrive within
/// milliseconds), or the handler awaiting the fetch (the server here never
/// answers, so the request would not return).
#[tokio::test]
async fn the_first_look_keeps_its_delay_and_the_list_never_waits_for_one() {
    let published = Published::start().await;
    published.stall();
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    let first = 600 * MS;
    let schedule = Schedule {
        first: exactly(first),
        daily: exactly(HOUR),
        retry: vec![exactly(HOUR)],
    };
    let started = Instant::now();
    let refresher = tokio::spawn(refresh_on(app.clone(), schedule));

    // Asked at once, as the Dial does when it starts.
    for _ in 0..3 {
        let answer = tokio::time::timeout(Duration::from_secs(5), offered(&app))
            .await
            .expect("the list is answered without the network");
        assert_eq!(answer, shipped_lists("beta"));
    }
    assert!(!app.templates.request_refresh());
    assert!(wait_until(|| !published.requests().is_empty()).await);
    let waited = published.arrivals()[0].duration_since(started);
    assert!(waited >= first, "the first look came after {waited:?}");

    // The look is on its way and never answered.
    for _ in 0..3 {
        let answer = tokio::time::timeout(Duration::from_secs(5), offered(&app))
            .await
            .expect("the list is answered while a look hangs");
        assert_eq!(answer, shipped_lists("beta"));
    }
    tokio::time::sleep(300 * MS).await;
    assert_eq!(published.requests(), ["/v1/beta/manifest.json"]);
    refresher.abort();
}

/// Regression: every opening of the new-profile menu starts another
/// download; or, the other way, asking never starts one and a machine that
/// stays on only learns of a new list a day later.
/// Expected: [`REQUEST_COOLDOWN`] (30 minutes) from the last look, whether it
/// worked or not, to the next one a request can start; a request past it
/// starts exactly one, at once; before the first look a request starts
/// none, however long ago the machine started (that look has its own delay).
/// Catches: no cooldown, a cooldown that only starts on success, a request
/// that claims the look and does not wake the refresher, or one made before
/// the first look being kept and served right after it (two looks in a row
/// on every start).
#[tokio::test]
async fn asking_for_the_list_looks_online_once_per_cooldown() {
    assert_eq!(REQUEST_COOLDOWN, Duration::from_secs(30 * 60));
    let published = Published::start().await;
    // Valid and not newer: every look succeeds and changes nothing.
    published.put("beta/manifest.json", shipped_text("beta"));
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    // Before the first look: the Dial asks as it starts.
    offered(&app).await;
    assert!(!app.templates.request_refresh());
    assert!(
        !app.templates
            .request_refresh_at(Instant::now() + 2 * REQUEST_COOLDOWN)
    );
    assert_eq!(app.templates.last_look(), None);

    let schedule = Schedule {
        first: exactly(Duration::ZERO),
        daily: exactly(HOUR),
        retry: vec![exactly(HOUR)],
    };
    let refresher = tokio::spawn(refresh_on(app.clone(), schedule));
    assert!(wait_until(|| published.requests().len() == 1).await);
    let looked = app.templates.last_look().expect("the first look");

    offered(&app).await;
    let just_before = looked + REQUEST_COOLDOWN - Duration::from_secs(1);
    assert!(!app.templates.request_refresh_at(just_before));
    tokio::time::sleep(200 * MS).await;
    assert_eq!(published.requests().len(), 1);

    assert!(app.templates.request_refresh_at(looked + REQUEST_COOLDOWN));
    assert!(wait_until(|| published.requests().len() == 2).await);
    let looked = app.templates.last_look().expect("the second look");
    let just_before = looked + REQUEST_COOLDOWN - Duration::from_secs(1);
    assert!(!app.templates.request_refresh_at(just_before));
    tokio::time::sleep(200 * MS).await;
    assert_eq!(published.requests().len(), 2);
    refresher.abort();

    // A look that failed counts the same.
    let failing_root = tempfile::tempdir().expect("root");
    let failing = boot(failing_root.path(), Some("http://127.0.0.1:9/v1"), |_| {});
    let outcome = failing.templates.check_now(&failing).await;
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    let looked = failing.templates.last_look().expect("the failed look");
    let just_before = looked + REQUEST_COOLDOWN - Duration::from_secs(1);
    assert!(!failing.templates.request_refresh_at(just_before));
    assert!(
        failing
            .templates
            .request_refresh_at(looked + REQUEST_COOLDOWN)
    );
}

/// Regression: a machine that nobody opens the `+` menu on, or whose Dial
/// never asks, never learns of a new list: the scheduled looks do not happen
/// by themselves.
/// Expected: with no request at all, a first look after [`Schedule::first`]
/// and one more every [`Schedule::daily`] (400 ms here) after a look that got
/// a valid answer; "not newer" is a valid answer, so the retry delay (10 ms
/// here) is not used.
/// Catches: a refresher that only looks when woken, that stops after its
/// first look, or that treats "nothing newer" as a failure and retries.
#[tokio::test]
async fn the_refresher_looks_on_its_own_about_daily() {
    let published = Published::start().await;
    published.put("beta/manifest.json", shipped_text("beta"));
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    let daily = 400 * MS;
    let schedule = Schedule {
        first: exactly(50 * MS),
        daily: exactly(daily),
        retry: vec![exactly(10 * MS)],
    };
    let refresher = tokio::spawn(refresh_on(app.clone(), schedule));
    assert!(wait_until(|| published.requests().len() >= 3).await);
    refresher.abort();
    let looks = published.arrivals();
    for pair in looks.windows(2) {
        let apart = pair[1].duration_since(pair[0]);
        assert!(apart >= daily, "two looks only {apart:?} apart");
    }
    assert_eq!(app.templates.version(), Some(shipped_version("beta")));
}

/// Regression: a machine whose first look failed (the network or the clock
/// not ready when it started, the catalog briefly down) does not try again
/// for a day, so one that is switched on for a few hours at a time never
/// gets an update.
/// Expected: the schedule `refresh.rs` documents: after a failed look, the
/// next after the first retry delay, then the second, the last one repeating
/// while the looks fail; a valid answer ends the retries and the next look is
/// a day away. On a machine: 30 to 300 seconds to the first look, 23 to 25
/// hours between looks, and retries about 2, 5 and 15 minutes after a
/// failure, then within every hour.
/// Catches: no retry after a failure, a retry that never backs off or never
/// stops once a look succeeds, and delays that drift from the ones agreed.
#[tokio::test]
async fn a_failed_look_is_retried_with_longer_waits_until_one_succeeds() {
    let seconds = |low: u64, high: u64| Duration::from_secs(low)..=Duration::from_secs(high);
    let machine = Schedule::machine();
    assert_eq!(machine.first, seconds(30, 300));
    assert_eq!(machine.daily, seconds(23 * 3600, 25 * 3600));
    for _ in 0..200 {
        for (failures, expected) in [
            (0, seconds(23 * 3600, 25 * 3600)),
            (1, seconds(100, 140)),
            (2, seconds(250, 350)),
            (3, seconds(750, 1050)),
            (4, seconds(3000, 3600)),
            (40, seconds(3000, 3600)),
        ] {
            let wait = machine.after(failures);
            assert!(expected.contains(&wait), "{failures} failures: {wait:?}");
        }
    }

    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    let (sooner, later) = (150 * MS, 500 * MS);
    let schedule = Schedule {
        first: exactly(Duration::ZERO),
        daily: exactly(HOUR),
        retry: vec![exactly(sooner), exactly(later)],
    };
    // Nothing is published: every look fails.
    let refresher = tokio::spawn(refresh_on(app.clone(), schedule));
    assert!(wait_until(|| published.requests().len() >= 4).await);
    let looks = published.arrivals();
    let apart = |n: usize| looks[n].duration_since(looks[n - 1]);
    assert!(apart(1) >= sooner, "first retry after {:?}", apart(1));
    assert!(apart(2) >= later, "second retry after {:?}", apart(2));
    assert!(apart(3) >= later, "third retry after {:?}", apart(3));

    // A valid answer, even with nothing newer in it: the retries stop.
    published.put("beta/manifest.json", shipped_text("beta"));
    let on_the_shelf = Instant::now();
    let answered = || published.arrivals().iter().any(|at| *at > on_the_shelf);
    assert!(wait_until(answered).await);
    let looks = published.requests().len();
    tokio::time::sleep(3 * later).await;
    assert_eq!(published.requests().len(), looks);
    refresher.abort();
}

/// Regression: the test harnesses or the emulator reach out to the internet;
/// or a real machine never looks for updates, because the refresh is off
/// everywhere or the build still carries a placeholder address.
/// Expected: the rule in [`TemplateCatalog::new`]: online on a machine, at
/// [`DEFAULT_BASE_URL`](super::DEFAULT_BASE_URL) and over https only, unless
/// `PROFILE_CATALOG_URL` names another base; elsewhere only when that
/// variable is set; never with a base holding `PLACEHOLDER`.
/// Catches: the boot harness fetching (it fakes the hardware and names no
/// base), the refresher running against a placeholder host, or a release
/// whose built-in address is a placeholder again (updates silently off).
#[tokio::test]
async fn only_a_machine_or_an_explicit_base_looks_online() {
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |_| {});
    let catalog = |emulated: bool, fake_hardware: bool, base: Option<&str>| {
        let base = base.map(str::to_string);
        TemplateCatalog::new(
            &app.env.paths,
            app.ota.clone(),
            emulated,
            fake_hardware,
            move |name| base.clone().filter(|_| name == BASE_URL_VARIABLE),
        )
    };
    let named = Some("http://catalog.example/v1/");
    assert!(catalog(false, false, named).is_online());
    assert_eq!(
        catalog(false, false, named).base_url(),
        "http://catalog.example/v1"
    );
    assert!(!catalog(false, false, named).https_only());
    assert!(catalog(true, true, named).is_online());
    assert!(!catalog(true, false, None).is_online());
    assert!(!catalog(false, true, None).is_online());
    assert!(!catalog(false, false, Some("https://PLACEHOLDER.example/v1")).is_online());
    // A machine with nothing in its environment: the published catalog.
    let machine = catalog(false, false, None);
    assert_eq!(machine.base_url(), super::DEFAULT_BASE_URL);
    assert!(machine.base_url().starts_with("https://"));
    assert!(machine.is_online());
    assert!(machine.https_only());

    // The test app (emulated, hardware faked, no base): nothing to wake and
    // a refresher that ends at once.
    assert!(!app.templates.is_online());
    assert!(!app.templates.request_refresh());
    tokio::time::timeout(Duration::from_secs(5), run_refresher(app.clone()))
        .await
        .expect("the refresher ends where there is nothing to fetch");
}

/// The ids a template may have ([`is_canonical_uuid`]), form by form; the
/// regression and the bug are those of `an_unacceptable_answer_changes_nothing`,
/// which refuses a manifest on it.
/// Expected: RFC 4122's textual form, `8-4-4-4-12` lowercase hexadecimal; the
/// ids of the shipped templates are of that form.
#[test]
fn only_a_canonical_uuid_is_a_template_id() {
    for id in [
        "f5db85cc-ab0d-4c81-aee8-bcac7da77141",
        "a1e04b10-6c21-4d8a-9101-000000000001",
        "00000000-0000-0000-0000-000000000000",
    ] {
        assert!(is_canonical_uuid(id), "{id}");
    }
    for id in [
        "",
        "simple",
        "../../x",
        "f5db85cc-ab0d-4c81-aee8-bcac7da77141/../x",
        "F5DB85CC-AB0D-4C81-AEE8-BCAC7DA77141",
        "f5db85ccab0d4c81aee8bcac7da77141",
        "{f5db85cc-ab0d-4c81-aee8-bcac7da77141}",
        "urn:uuid:f5db85cc-ab0d-4c81-aee8-bcac7da77141",
        " f5db85cc-ab0d-4c81-aee8-bcac7da77141",
        "f5db85cc-ab0d-4c81-aee8-bcac7da7714",
    ] {
        assert!(!is_canonical_uuid(id), "{id:?}");
    }
}

// --- a new machine's carousel ------------------------------------------------

/// A backend started on `root` with the package at `package`, as `main` starts
/// the profiles. Starting twice on one `root` is a restart.
fn started(root: &Path, package: &Path) -> Arc<App> {
    let app = boot(root, None, |env| {
        env.paths.template_catalog = package.to_path_buf();
    });
    app.profiles.init(&app);
    app
}

/// What the Dial and the app show: the saved profiles, in the user's order.
async fn carousel(app: &Arc<App>) -> Value {
    let reply = call(app, Method::GET, "/api/v1/profile/list", "").await;
    assert_eq!(reply.status_code(), 200);
    let list = reply_json(&reply);
    let own = list.as_array().expect("list").iter();
    Value::Array(
        own.filter(|p| p["manual"] != json!(true))
            .cloned()
            .collect(),
    )
}

/// A package whose `stable` manifest seeds "One" and "Two" and offers "Three"
/// without seeding it.
fn seeding_package(two: &Value) -> tempfile::TempDir {
    let package = tempfile::tempdir().expect("package");
    let picture = artwork("one");
    let mut from_the_future = seeded(&template(&id(4), "Future", None));
    from_the_future["min_backend"] = json!("999.0");
    write_package(
        package.path(),
        &[(
            "stable",
            manifest(
                "stable",
                1,
                vec![
                    seeded(&template(&id(1), "One", Some(&picture))),
                    entry(template(&id(3), "Three", None)),
                    seeded(two),
                    from_the_future,
                ],
                vec![],
                vec![listed(&picture)],
            ),
        )],
        &[&picture],
    );
    package
}

/// Regression: a new machine opens on an empty carousel, opens on the hidden
/// Manual mode profile, or a profile its user deleted comes back at the next
/// start.
/// Expected: the templates the manifest marks `seed`, under their ids and in
/// its order, without the one that asks for a newer backend; the first one
/// focused, with its artwork served; after deleting it and restarting, on a
/// package that publishes another version of the other, the other alone, as
/// it was saved.
/// Catches: `seed` ignored or read as "every template", the last profile saved
/// left focused, or the seeding not recorded.
#[tokio::test]
async fn a_new_machine_starts_with_the_seeded_templates_once() {
    let root = tempfile::tempdir().expect("root");
    let package = seeding_package(&template(&id(2), "Two", None));
    let app = started(root.path(), package.path());
    let list = carousel(&app).await;
    assert_eq!(names(&list), ["One", "Two"]);
    assert_eq!(list[0]["id"], json!(id(1)));
    assert_eq!(app.profiles.hover().to_value()["id"], json!(id(1)));
    assert_eq!(image_status(&app, &file_name(&artwork("one"))).await, 200);

    let uri = format!("/api/v1/profile/delete/{}", id(1));
    let reply = call(&app, Method::DELETE, &uri, "").await;
    assert_eq!(reply.status_code(), 200);
    let left = carousel(&app).await;
    drop(app);

    let republished = seeding_package(&template(&id(2), "Two, retuned", None));
    let app = started(root.path(), republished.path());
    assert_eq!(carousel(&app).await, left);
    assert_eq!(names(&left), ["Two"]);
}

/// Regression: an update fills the carousel of a machine in use with profiles
/// its user never asked for, one with profiles or one whose user keeps it
/// empty.
/// Expected: the carousel as it was, on the update and on the next start.
/// Catches: every machine without the mark taken for a new one, or only the
/// saved profiles looked at.
#[tokio::test]
async fn a_machine_in_use_keeps_its_carousel() {
    let bare = tempfile::tempdir().expect("package");
    write_package(
        bare.path(),
        &[("stable", offering("stable", 1, &[], &[]))],
        &[],
    );
    let package = seeding_package(&template(&id(2), "Two", None));
    let mine = template(&id(9), "Mine", None);
    for keeps_it in [true, false] {
        let root = tempfile::tempdir().expect("root");
        // Before the update: the user makes a profile and, in one case, brews
        // it and deletes it.
        let app = started(root.path(), bare.path());
        let saved = call(&app, Method::POST, "/api/v1/profile/save", mine.to_string()).await;
        assert_eq!(saved.status_code(), 200);
        if !keeps_it {
            for (method, action) in [(Method::GET, "load"), (Method::DELETE, "delete")] {
                let uri = format!("/api/v1/profile/{action}/{}", id(9));
                let reply = call(&app, method, &uri, "").await;
                assert_eq!(reply.status_code(), 200, "{action}");
            }
        }
        let before = carousel(&app).await;
        assert_eq!(names(&before).len(), usize::from(keeps_it));
        drop(app);

        for _ in ["the update", "the next start"] {
            let app = started(root.path(), package.path());
            assert_eq!(carousel(&app).await, before);
        }
    }
}

/// Regression: a machine from the production line opens on an empty carousel,
/// because the line's test shots count as use; or a first start cut by the
/// power switch leaves half the profiles for good, or saves over the ones it
/// has.
/// Expected: both seeded templates, in order. The line's shots are legacy JSON
/// loads, which leave `legacy_dummy_profile` as the last profile; the cut start
/// left the first one saved and nothing recorded.
/// Catches: any last profile read as use, saved seeds read as the user's own
/// profiles, or the seeding starting over.
#[tokio::test]
async fn a_line_tested_or_interrupted_machine_is_still_new() {
    let package = seeding_package(&template(&id(2), "Two", None));

    let root = tempfile::tempdir().expect("root");
    let bare = tempfile::tempdir().expect("package");
    write_package(
        bare.path(),
        &[("stable", offering("stable", 1, &[], &[]))],
        &[],
    );
    let app = started(root.path(), bare.path());
    app.profiles
        .remember_last_profile(&crate::profiles::legacy_dummy_profile());
    drop(app);
    let app = started(root.path(), package.path());
    assert_eq!(names(&carousel(&app).await), ["One", "Two"]);
    assert_eq!(app.profiles.hover().to_value()["id"], json!(id(1)));

    let root = tempfile::tempdir().expect("root");
    let app = started(root.path(), bare.path());
    let first = template(&id(1), "One", Some(&artwork("one")));
    let saved = call(
        &app,
        Method::POST,
        "/api/v1/profile/save",
        first.to_string(),
    )
    .await;
    assert_eq!(saved.status_code(), 200);
    let before = carousel(&app).await;
    drop(app);
    let app = started(root.path(), package.path());
    let after = carousel(&app).await;
    assert_eq!(names(&after), ["One", "Two"]);
    assert_eq!(after[0], before[0]);
}
