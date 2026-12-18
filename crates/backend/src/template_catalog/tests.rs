//! The template catalog behind `GET /api/v1/profile/defaults` (the Dial's
//! `+`), through the real route table, with a loopback server standing in for
//! the published catalog. No test reaches the network.
//!
//! 1. **Regression that would reach a customer:** the `+` list shows the
//!    wrong channel's templates, loses templates because a download failed,
//!    keeps a template that was withdrawn, shows nothing at all, makes the
//!    Dial wait for the network when the menu opens, or a catalog update
//!    changes or deletes a profile the user saved.
//! 2. **Where the expected values come from:** the catalog contract this
//!    module's documentation states (`schema` 1, one manifest per channel, a
//!    higher `version` wins, artwork named by its MD5), the snapshot shipped
//!    in `profile_catalog/`, `simple_profile.json` for the fallback, and the
//!    constants named in each assertion ([`REQUEST_COOLDOWN`], the limits in
//!    `manifest.rs`).
//! 3. **Bugs these catch that the rest of the suite does not:** the existing
//!    tests only ask for the list on a `stable` image and never publish
//!    anything, so they pass with the refresh removed, with every answer
//!    accepted, or with the handler waiting for the fetch.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{StatusCode, Uri};
use http::Method;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::manifest::{
    BACKEND_VERSION, IMAGE_ROUTE, MAX_IMAGE_BYTES, MAX_MANIFEST_BYTES, Manifest, firmware_meets,
    version_at_least,
};
use super::refresh::Outcome;
use super::{
    BASE_URL_VARIABLE, CHANNELS, REQUEST_COOLDOWN, TemplateCatalog, channel_for, is_intact,
    md5_hex, run_refresher,
};
use crate::app::App;
use crate::config::keys;
use crate::env::{BackendMode, Env};
use crate::testing::{call, json as reply_json};

const RISTRETTO: &str = "b82b16e1-7c6d-4b2a-9a43-1a5f42a01001";
const DARK_ROAST: &str = "b82b16e1-7c6d-4b2a-9a43-1a5f42a01002";
const MEDIUM_ROAST: &str = "b82b16e1-7c6d-4b2a-9a43-1a5f42a01003";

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

/// The profiles of one list of the snapshot the package ships.
fn shipped(channel: &str, list: &str) -> Vec<Value> {
    repo_json(&format!("profile_catalog/{channel}/manifest.json"))[list]
        .as_array()
        .expect("list")
        .iter()
        .map(|entry| entry["profile"].clone())
        .collect()
}

fn shipped_template(channel: &str, id: &str) -> Value {
    shipped(channel, "default")
        .into_iter()
        .find(|profile| profile["id"] == id)
        .expect("shipped template")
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

#[derive(Default)]
struct Shelf {
    files: HashMap<String, (StatusCode, Vec<u8>)>,
    requests: Vec<String>,
    stalled: bool,
}

/// The published catalog: a loopback server answering what the test put on
/// its shelf, 404 for the rest, and recording what was asked for.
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
                    shelf.requests.push(uri.path().to_string());
                    (shelf.stalled, shelf.files.get(uri.path()).cloned())
                };
                if stalled {
                    std::future::pending::<()>().await;
                }
                answer.unwrap_or((StatusCode::NOT_FOUND, b"not found".to_vec()))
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
        self.shelf
            .lock()
            .files
            .insert(format!("/v1/{path}"), (status, body.into()));
    }

    fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.answer(path, StatusCode::OK, body);
    }

    fn put_artwork(&self, bytes: &[u8]) {
        self.put(&format!("images/{}", file_name(bytes)), bytes);
    }

    fn clear(&self) {
        let mut shelf = self.shelf.lock();
        shelf.files.clear();
        shelf.requests.clear();
    }

    fn requests(&self) -> Vec<String> {
        self.shelf.lock().requests.clone()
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
        .zip([
            "5d0b7d0e-0000-4000-8000-000000000001",
            "5d0b7d0e-0000-4000-8000-000000000002",
            "5d0b7d0e-0000-4000-8000-000000000003",
        ])
        .map(|(channel, id)| {
            let only = entry(template(id, &format!("Only on {channel}"), None));
            (*channel, manifest(channel, 3, vec![only], vec![], vec![]))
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
        let path = catalog.join(channel).join("manifest.json");
        let text = std::fs::read_to_string(&path).expect("manifest");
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
    let mut files: Vec<String> = std::fs::read_dir(catalog.join("images"))
        .expect("images")
        .map(|file| {
            file.expect("file")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    files.sort();
    let mut expected: Vec<String> = indexed.iter().map(|name| name.to_string()).collect();
    expected.sort();
    assert_eq!(files, expected, "artwork the index does not list, or lacks");
}

/// Regression: a package that lost `profile_catalog/` (as a Python .deb once
/// lost a data folder) offers Simple alone instead of its channel's
/// templates.
/// Expected: the manifests built into the binary are the shipped files, so
/// the answer equals the one with the folder in place.
/// Catches: the built-in fallback missing for a channel, or wired to the
/// wrong one.
#[tokio::test]
async fn a_package_without_the_catalog_serves_the_built_in_manifest() {
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| {
        env.paths.template_catalog = env.paths.package_root.join("no-such-folder");
        built_for(env, "beta");
    });
    assert_eq!(
        offered(&app).await,
        json!({"default": shipped("beta", "default"), "community": shipped("beta", "community")})
    );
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

/// Regression: a template published after the image was built never reaches
/// the machine, a template withdrawn stays in the `+` list, or the new one
/// shows without its image.
/// Expected: the published manifest, in its order; the contract's paths
/// (`<base>/<channel>/manifest.json`, `<base>/images/<name>`); artwork the
/// package already has is not downloaded again.
/// Catches: a refresh that fetches and does not switch, that merges instead
/// of replacing (removals lost), that asks for another channel, or that does
/// not make new artwork servable.
#[tokio::test]
async fn a_newer_manifest_replaces_the_list_and_can_remove_templates() {
    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    app.profiles.init(&app);
    assert_eq!(app.templates.channel(), "beta");
    assert_eq!(app.templates.version(), Some(1));
    assert_eq!(
        offered(&app).await["default"],
        json!(shipped("beta", "default"))
    );

    let ristretto = shipped_template("beta", RISTRETTO);
    let kept_artwork = ristretto["display"]["image"]
        .as_str()
        .and_then(|image| image.strip_prefix(IMAGE_ROUTE))
        .expect("artwork name")
        .to_string();
    let kept_bytes =
        std::fs::read(repo().join("profile_catalog/images").join(&kept_artwork)).expect("artwork");
    let fresh_artwork = artwork("fresh");
    let fresh = template(
        "0a2c1f7e-0000-4000-8000-00000000000a",
        "Fresh",
        Some(&fresh_artwork),
    );
    let shared = template("0a2c1f7e-0000-4000-8000-00000000000c", "Shared", None);
    let text = manifest(
        "beta",
        2,
        vec![entry(ristretto.clone()), entry(fresh.clone())],
        vec![entry(shared.clone())],
        vec![listed(&kept_bytes), listed(&fresh_artwork)],
    );
    published.put("beta/manifest.json", text.clone());
    published.put_artwork(&fresh_artwork);

    assert_eq!(app.templates.check_now(&app).await, Outcome::Updated(2));

    assert_eq!(
        offered(&app).await,
        json!({"default": [ristretto, fresh], "community": [shared]})
    );
    let image = call(
        &app,
        Method::GET,
        &format!("{IMAGE_ROUTE}{}", file_name(&fresh_artwork)),
        "",
    )
    .await;
    assert_eq!(image.status_code(), 200);
    assert_eq!(image.body(), fresh_artwork);
    assert_eq!(
        published.requests(),
        [
            "/v1/beta/manifest.json".to_string(),
            format!("/v1/images/{}", file_name(&fresh_artwork)),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(
            app.env
                .paths
                .template_catalog_cache
                .join("beta/manifest.json")
        )
        .expect("cached manifest"),
        text
    );
}

/// Regression: a failed, empty, stale or broken answer from the catalog
/// empties or changes the `+` list (a removal must only come from a valid,
/// newer manifest), or artwork that is not what the manifest names is kept.
/// Expected: the acceptance rule in `refresh.rs`: 200, parses, `schema` 1,
/// this channel, a higher `version`, every profile valid, every image listed
/// and matching its size and MD5, within [`MAX_MANIFEST_BYTES`] and
/// [`MAX_IMAGE_BYTES`]. The last step publishes an acceptable manifest on the
/// same setup, so each refusal is the planted defect and not the fixture.
/// Catches: any of these checks dropped; each case fails alone when its
/// check is removed.
#[tokio::test]
async fn an_unacceptable_answer_changes_nothing() {
    let published = Published::start().await;
    let package = tempfile::tempdir().expect("package");
    let first = template("7e1d5a00-0000-4000-8000-000000000001", "First", None);
    let second = template("7e1d5a00-0000-4000-8000-000000000002", "Second", None);
    write_package(
        package.path(),
        &[(
            "beta",
            manifest(
                "beta",
                5,
                vec![entry(first.clone()), entry(second.clone())],
                vec![],
                vec![],
            ),
        )],
        &[],
    );
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        env.paths.template_catalog = package.path().to_path_buf();
        built_for(env, "beta");
    });
    app.profiles.init(&app);
    let before = offered(&app).await;
    assert_eq!(before, json!({"default": [first, second], "community": []}));

    let art = artwork("art");
    let other = template("7e1d5a00-0000-4000-8000-000000000003", "Other", Some(&art));
    let acceptable = |version: u64| {
        manifest(
            "beta",
            version,
            vec![entry(other.clone())],
            vec![],
            vec![listed(&art)],
        )
    };
    let mut broken_profile = other.clone();
    broken_profile["stages"] = json!("not a list");
    let mut unlisted_image = other.clone();
    unlisted_image["display"]["image"] = json!(format!("{IMAGE_ROUTE}{}", file_name(b"nowhere")));
    let padded = format!("{}{}", acceptable(6), " ".repeat(MAX_MANIFEST_BYTES));
    let same_size_wrong_bytes = artwork("ART");
    assert_eq!(same_size_wrong_bytes.len(), art.len());

    type Case = (&'static str, StatusCode, Vec<u8>, Option<Vec<u8>>, bool);
    let good_art = Some(art.clone());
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
        (
            "an empty body",
            StatusCode::OK,
            vec![],
            good_art.clone(),
            false,
        ),
        (
            "not JSON",
            StatusCode::OK,
            b"<html>".to_vec(),
            good_art.clone(),
            false,
        ),
        (
            "a list",
            StatusCode::OK,
            b"[]".to_vec(),
            good_art.clone(),
            false,
        ),
        (
            "another schema",
            StatusCode::OK,
            acceptable(6).replace("\"schema\":1", "\"schema\":2").into(),
            good_art.clone(),
            false,
        ),
        (
            "another channel's manifest",
            StatusCode::OK,
            acceptable(6)
                .replace("\"channel\":\"beta\"", "\"channel\":\"stable\"")
                .into(),
            good_art.clone(),
            false,
        ),
        (
            "the same version",
            StatusCode::OK,
            acceptable(5).into(),
            good_art.clone(),
            true,
        ),
        (
            "an older version",
            StatusCode::OK,
            acceptable(4).into(),
            good_art.clone(),
            true,
        ),
        (
            "a profile the schema refuses",
            StatusCode::OK,
            manifest(
                "beta",
                6,
                vec![entry(broken_profile)],
                vec![],
                vec![listed(&art)],
            )
            .into(),
            good_art.clone(),
            false,
        ),
        (
            "an image the manifest does not list",
            StatusCode::OK,
            manifest(
                "beta",
                6,
                vec![entry(unlisted_image)],
                vec![],
                vec![listed(&art)],
            )
            .into(),
            good_art.clone(),
            false,
        ),
        (
            "the same profile twice",
            StatusCode::OK,
            manifest(
                "beta",
                6,
                vec![entry(other.clone()), entry(other.clone())],
                vec![],
                vec![listed(&art)],
            )
            .into(),
            good_art.clone(),
            false,
        ),
        (
            "an image name that is a path",
            StatusCode::OK,
            manifest(
                "beta",
                6,
                vec![entry(other.clone())],
                vec![],
                vec![
                    listed(&art),
                    json!({"name": "../../evil.png", "md5": md5_hex(&art), "bytes": art.len()}),
                ],
            )
            .into(),
            good_art.clone(),
            false,
        ),
        (
            "an image over the size limit",
            StatusCode::OK,
            manifest(
                "beta",
                6,
                vec![entry(other.clone())],
                vec![],
                vec![
                    listed(&art),
                    json!({
                        "name": file_name(b"huge"),
                        "md5": md5_hex(b"huge"),
                        "bytes": MAX_IMAGE_BYTES + 1,
                    }),
                ],
            )
            .into(),
            good_art.clone(),
            false,
        ),
        (
            "a manifest over the size limit",
            StatusCode::OK,
            padded.into(),
            good_art,
            false,
        ),
        (
            "artwork that is not published",
            StatusCode::OK,
            acceptable(6).into(),
            None,
            false,
        ),
        (
            "artwork with other bytes",
            StatusCode::OK,
            acceptable(6).into(),
            Some(same_size_wrong_bytes),
            false,
        ),
        (
            "artwork cut short",
            StatusCode::OK,
            acceptable(6).into(),
            Some(art[..art.len() - 1].to_vec()),
            false,
        ),
        (
            "artwork longer than listed",
            StatusCode::OK,
            acceptable(6).into(),
            Some([art.as_slice(), b"more"].concat()),
            false,
        ),
    ];
    let cached = app
        .env
        .paths
        .template_catalog_cache
        .join("beta/manifest.json");
    for (case, status, body, served_art, not_newer) in cases {
        published.clear();
        published.answer("beta/manifest.json", status, body);
        if let Some(bytes) = served_art {
            published.put(&format!("images/{}", file_name(&art)), bytes);
        }
        let outcome = app.templates.check_now(&app).await;
        if not_newer {
            assert_eq!(outcome, Outcome::NotNewer, "{case}");
        } else {
            assert!(matches!(outcome, Outcome::Failed(_)), "{case}: {outcome:?}");
        }
        assert_eq!(offered(&app).await, before, "{case}");
        assert_eq!(app.templates.version(), Some(5), "{case}");
        assert!(!cached.exists(), "{case}: a manifest was cached");
        assert_eq!(image_status(&app, &file_name(&art)).await, 404, "{case}");
    }
    let user_data = app
        .env
        .paths
        .template_catalog_cache
        .parent()
        .expect("user data");
    assert!(!user_data.join("evil.png").exists());

    published.clear();
    published.put("beta/manifest.json", acceptable(6));
    published.put_artwork(&art);
    assert_eq!(app.templates.check_now(&app).await, Outcome::Updated(6));
    assert_eq!(
        offered(&app).await,
        json!({"default": [other], "community": []})
    );
}

/// Regression: a manifest published with nothing in it (every template
/// withdrawn, or a publishing mistake) leaves the `+` screen with no way to
/// create a profile.
/// Expected: the manifest is acceptable, so it is taken (version 2), and the
/// list falls back to `simple_profile.json`.
/// Catches: answering `"default": []`, or refusing the manifest and keeping
/// templates that were withdrawn.
#[tokio::test]
async fn a_newer_manifest_with_empty_lists_offers_simple_alone() {
    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    assert_eq!(names(&offered(&app).await["default"]).len(), 12);

    published.put(
        "beta/manifest.json",
        manifest("beta", 2, vec![], vec![], vec![]),
    );
    assert_eq!(app.templates.check_now(&app).await, Outcome::Updated(2));
    assert_eq!(app.templates.version(), Some(2));
    assert_eq!(
        offered(&app).await,
        json!({"default": [simple()], "community": []})
    );
}

/// Regression: opening the new-profile menu waits for the catalog server (a
/// slow or captive network freezes the `+` screen), or every opening of the
/// menu starts another download.
/// Expected: [`REQUEST_COOLDOWN`] (30 minutes) between looks, counted from
/// the last look whether it worked or not; the answer is the list the
/// machine has, at once.
/// Catches: the handler awaiting the fetch (the request below would never
/// return), no cooldown, or a cooldown that only starts on success.
#[tokio::test]
async fn asking_for_the_list_never_waits_and_looks_online_once_per_cooldown() {
    let published = Published::start().await;
    published.stall();
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    let refresher = tokio::spawn(run_refresher(app.clone()));
    let expected = json!({
        "default": shipped("beta", "default"),
        "community": shipped("beta", "community"),
    });

    for _ in 0..3 {
        let answer = tokio::time::timeout(Duration::from_secs(5), offered(&app))
            .await
            .expect("the list is answered without the network");
        assert_eq!(answer, expected);
        // The look this request started is on its way and never answered.
        assert!(wait_until(|| !published.requests().is_empty()).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(published.requests(), ["/v1/beta/manifest.json"]);
    refresher.abort();

    // The boundary itself, on a catalog nobody is fetching for.
    let idle_root = tempfile::tempdir().expect("root");
    let idle = boot(idle_root.path(), Some("http://127.0.0.1:9/v1"), |_| {});
    assert_eq!(REQUEST_COOLDOWN, Duration::from_secs(30 * 60));
    let start = Instant::now();
    assert!(idle.templates.request_refresh_at(start));
    assert!(!idle.templates.request_refresh_at(start));
    let just_before = start + REQUEST_COOLDOWN - Duration::from_secs(1);
    assert!(!idle.templates.request_refresh_at(just_before));
    assert!(idle.templates.request_refresh_at(start + REQUEST_COOLDOWN));

    // A look that failed counts: the next request does not start another.
    let failing_root = tempfile::tempdir().expect("root");
    let failing = boot(failing_root.path(), Some("http://127.0.0.1:9/v1"), |_| {});
    assert!(matches!(
        failing.templates.check_now(&failing).await,
        Outcome::Failed(_)
    ));
    assert!(!failing.templates.request_refresh());
}

/// Regression: the test harnesses or the emulator reach out to the internet;
/// or a real machine never looks for updates, because the refresh is off
/// everywhere or the build still carries a placeholder address.
/// Expected: the rule in [`TemplateCatalog::new`]: online on a machine, at
/// [`DEFAULT_BASE_URL`](super::DEFAULT_BASE_URL) unless `PROFILE_CATALOG_URL`
/// names another base; elsewhere only when that variable is set; never with
/// a base holding `PLACEHOLDER`.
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
    let real = Some("https://catalog.example/v1/");
    assert!(catalog(false, false, real).is_online());
    assert_eq!(
        catalog(false, false, real).base_url(),
        "https://catalog.example/v1"
    );
    assert!(catalog(true, true, real).is_online());
    assert!(!catalog(true, false, None).is_online());
    assert!(!catalog(false, true, None).is_online());
    assert!(!catalog(false, false, Some("https://PLACEHOLDER.example/v1")).is_online());
    // A machine with nothing in its environment: the published catalog.
    let machine = catalog(false, false, None);
    assert_eq!(machine.base_url(), super::DEFAULT_BASE_URL);
    assert!(machine.is_online());

    // The test app (emulated, hardware faked, no base): nothing to wake and
    // a refresher that ends at once.
    assert!(!app.templates.is_online());
    assert!(!app.templates.request_refresh());
    tokio::time::timeout(Duration::from_secs(5), run_refresher(app.clone()))
        .await
        .expect("the refresher ends where there is nothing to fetch");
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
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), Some(&published.base), |env| {
        built_for(env, "beta")
    });
    app.profiles.init(&app);

    let mut mine = shipped_template("beta", RISTRETTO);
    mine["name"] = json!("My Ristretto");
    let mut from_dark_roast = shipped_template("beta", DARK_ROAST);
    from_dark_roast["id"] = json!("c0ffee00-0000-4000-8000-000000000001");
    from_dark_roast["name"] = json!("From Dark Roast");
    for profile in [&mine, &from_dark_roast] {
        let saved = call(
            &app,
            Method::POST,
            "/api/v1/profile/save",
            profile.to_string(),
        )
        .await;
        assert_eq!(saved.status_code(), 200);
    }
    let artwork_of = |id: &str| {
        shipped_template("beta", id)["display"]["image"]
            .as_str()
            .and_then(|image| image.strip_prefix(IMAGE_ROUTE))
            .expect("artwork name")
            .to_string()
    };
    let files = |app: &Arc<App>| -> BTreeMap<String, Vec<u8>> {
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
    let saved_files = files(&app);
    assert_eq!(saved_files.len(), 3, "the two saved and Manual mode");
    let listed_before = call(&app, Method::GET, "/api/v1/profile/list?full=true", "").await;
    let order_before = app.config.get(keys::USER, keys::PROFILE_ORDER);
    assert_eq!(image_status(&app, &artwork_of(MEDIUM_ROAST)).await, 200);

    // Ristretto changes, every other template is withdrawn.
    let mut ristretto = shipped_template("beta", RISTRETTO);
    ristretto["name"] = json!("Ristretto, revised");
    ristretto["temperature"] = json!(91);
    let ristretto_art = std::fs::read(
        repo()
            .join("profile_catalog/images")
            .join(artwork_of(RISTRETTO)),
    )
    .expect("artwork");
    published.put(
        "beta/manifest.json",
        manifest(
            "beta",
            2,
            vec![entry(ristretto)],
            vec![],
            vec![listed(&ristretto_art)],
        ),
    );
    assert_eq!(app.templates.check_now(&app).await, Outcome::Updated(2));
    app.profiles.delete_unused_images();

    assert_eq!(
        names(&offered(&app).await["default"]),
        ["Ristretto, revised"]
    );
    assert_eq!(files(&app), saved_files);
    let listed_after = call(&app, Method::GET, "/api/v1/profile/list?full=true", "").await;
    assert_eq!(listed_after.body(), listed_before.body());
    assert_eq!(
        app.config.get(keys::USER, keys::PROFILE_ORDER),
        order_before
    );
    let kept = call(
        &app,
        Method::GET,
        &format!("/api/v1/profile/get/{RISTRETTO}"),
        "",
    )
    .await;
    assert_eq!(reply_json(&kept)["name"], "My Ristretto");
    assert_eq!(reply_json(&kept)["temperature"], mine["temperature"]);
    // Still shown by a saved profile, and shown by nobody.
    assert_eq!(image_status(&app, &artwork_of(DARK_ROAST)).await, 200);
    assert_eq!(image_status(&app, &artwork_of(MEDIUM_ROAST)).await, 404);
}

/// Regression: the templates in the `+` list show no image, at once or after
/// the first profile is deleted: the image cleanup removes every file no
/// saved profile uses, and no saved profile uses a template's artwork.
/// Expected: each template's `display.image` answers 200 with the bytes its
/// name is the MD5 of, before and after the cleanup runs.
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
    assert_eq!(templates.len(), 12);
    for template in templates {
        let image = template["display"]["image"].as_str().expect("image");
        let reply = call(&app, Method::GET, image, "").await;
        assert_eq!(reply.status_code(), 200, "{image}");
        assert_eq!(format!("{IMAGE_ROUTE}{}.png", md5_hex(reply.body())), image);
    }
}

/// Regression: a template that needs a newer backend or firmware is offered
/// on a machine that cannot run it; or one such template, written for a
/// schema this backend does not know, costs older machines the whole list.
/// Expected: the manifest's order without the entries whose `min_backend`
/// ([`BACKEND_VERSION`], number by number) or `min_firmware` (the release the
/// ESP32 reports) is not met; null asks for nothing; unknown firmware meets
/// no requirement.
/// Catches: requirements ignored, compared as text (`0.10` below `0.9`), or
/// a gated template validated against this backend's schema.
#[tokio::test]
async fn templates_asking_for_more_than_the_machine_has_are_left_out() {
    assert!(version_at_least("0.1.0", "0.1"));
    assert!(version_at_least("0.10.0", "0.9"));
    assert!(!version_at_least("0.1.0", "0.1.1"));
    assert!(!version_at_least("0.1.0", "soon"));
    assert!(firmware_meets(None, None));
    assert!(!firmware_meets(None, Some("1.0.0")));
    assert!(firmware_meets(Some("1.10.0-beta-3-gabc"), Some("1.9")));
    assert!(!firmware_meets(Some("1.4.2"), Some("not a version")));

    let package = tempfile::tempdir().expect("package");
    let id = |n: u8| format!("3f9a0c00-0000-4000-8000-0000000000{n:02}");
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

/// Regression: after a restart a machine goes back to the list its image was
/// built with (and withdrawn templates return) until it is online again; or
/// it serves a cached list whose artwork was damaged, another channel's, or
/// one older than the package a system update just installed.
/// Expected: the rule in this module's documentation: of the package's
/// manifest and the cached one for this channel, the valid one with the
/// higher version.
/// Catches: the cache never read at boot, read without checking its artwork,
/// shared between channels, or preferred over a newer package.
#[tokio::test]
async fn the_last_list_fetched_is_served_after_a_restart_while_it_is_intact() {
    let published = Published::start().await;
    let root = tempfile::tempdir().expect("root");
    let art = artwork("cached");
    let fetched = template(
        "9b4e2d00-0000-4000-8000-000000000001",
        "Fetched",
        Some(&art),
    );
    {
        let app = boot(root.path(), Some(&published.base), |env| {
            built_for(env, "beta")
        });
        published.put(
            "beta/manifest.json",
            manifest(
                "beta",
                7,
                vec![entry(fetched.clone())],
                vec![],
                vec![listed(&art)],
            ),
        );
        published.put_artwork(&art);
        assert_eq!(app.templates.check_now(&app).await, Outcome::Updated(7));
    }

    // Restarted with no network: the list it fetched, artwork included.
    let app = boot(root.path(), None, |env| built_for(env, "beta"));
    app.profiles.init(&app);
    assert_eq!(app.templates.version(), Some(7));
    assert_eq!(
        offered(&app).await,
        json!({"default": [fetched], "community": []})
    );
    assert_eq!(image_status(&app, &file_name(&art)).await, 200);

    // An image built for another channel does not serve beta's cache.
    let nightly = boot(root.path(), None, |env| built_for(env, "nightly"));
    assert_eq!(nightly.templates.version(), Some(1));
    assert_eq!(
        offered(&nightly).await["default"],
        json!(shipped("nightly", "default"))
    );

    // A system update brought a package newer than the cache.
    let package = tempfile::tempdir().expect("package");
    let newer = template("9b4e2d00-0000-4000-8000-000000000002", "Newer", None);
    write_package(
        package.path(),
        &[(
            "beta",
            manifest("beta", 9, vec![entry(newer)], vec![], vec![]),
        )],
        &[],
    );
    let updated = boot(root.path(), None, |env| {
        env.paths.template_catalog = package.path().to_path_buf();
        built_for(env, "beta");
    });
    assert_eq!(updated.templates.version(), Some(9));
    assert_eq!(names(&offered(&updated).await["default"]), ["Newer"]);

    // Damaged artwork, then a damaged manifest: back to the package's list.
    let cache = app.env.paths.template_catalog_cache.clone();
    let cached_art = cache.join("images").join(file_name(&art));
    std::fs::write(&cached_art, artwork("CACHED")).expect("damage the artwork");
    let damaged = boot(root.path(), None, |env| built_for(env, "beta"));
    assert_eq!(damaged.templates.version(), Some(1));
    assert_eq!(
        offered(&damaged).await["default"],
        json!(shipped("beta", "default"))
    );
    std::fs::write(&cached_art, &art).expect("restore the artwork");
    std::fs::write(cache.join("beta/manifest.json"), "{\"schema\": 1, ").expect("cut the manifest");
    let cut = boot(root.path(), None, |env| built_for(env, "beta"));
    assert_eq!(cut.templates.version(), Some(1));
}

/// Regression: a factory machine in limited access offers the catalog's
/// templates instead of the one profile it is allowed to run.
/// Expected: `simple_profile.json` alone, as `SimpleProfile::defaults`
/// answers, on an image whose catalog holds twelve templates.
/// Catches: the catalog answering before the limited-access check.
#[tokio::test]
async fn limited_access_offers_simple_alone_whatever_the_catalog_holds() {
    let root = tempfile::tempdir().expect("root");
    let app = boot(root.path(), None, |env| built_for(env, "beta"));
    assert_eq!(names(&offered(&app).await["default"]).len(), 12);
    app.config
        .set(keys::USER, keys::UPDATE_CHANNEL, json!("factory"));
    assert_eq!(
        offered(&app).await,
        json!({"default": [simple()], "community": []})
    );
}
