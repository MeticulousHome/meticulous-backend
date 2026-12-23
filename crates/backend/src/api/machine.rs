//! `api/machine.py`: the backlight, the factory reset, the OS update status
//! and the system clock.
//!
//! `GET /machine` (`MachineInfoHandler`) belongs here too; it is added with
//! the machine runtime it reads.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::local_only;
use crate::app::App;
use crate::config::keys;
use crate::http::{Kind, Reply, Request, Route};

pub fn routes() -> Vec<Route> {
    let m = "api.machine";
    vec![
        Route::new("/machine", Kind::Base, m, "MachineInfoHandler").get(info),
        Route::new(
            "/machine/backlight",
            Kind::Base,
            m,
            "MachineBacklightController",
        )
        .post(backlight),
        Route::new(
            "/machine/factory_reset",
            Kind::Base,
            m,
            "MachineResetHandler",
        )
        .prepare(local_only)
        .get(factory_reset),
        Route::new("/machine/OS_update_status", Kind::Base, m, "UpdateOSStatus")
            .get(os_update_status),
        Route::new("/machine/time", Kind::Base, m, "MachineTimeHandler").post(set_time),
    ]
}

/// `MachineInfoHandler`: `self.write(json.dumps(get_machine_info()))`.
async fn info(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().dumps(crate::machine_info::machine_info(&app))
}

/// `cleanup_factory_reset_data`: remove every non-hidden entry of the user
/// partition (the hidden device identity cache survives), going on past
/// entries that cannot be removed.
pub fn cleanup_factory_reset_data(root: &Path) {
    cleanup_with(root, |path, is_dir| {
        if is_dir {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    });
}

fn cleanup_with(root: &Path, remove: impl Fn(&Path, bool) -> std::io::Result<()>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if let Err(error) = remove(&path, is_dir) {
            tracing::warn!(
                "Could not remove factory reset entry {}: {error}",
                path.display()
            );
        }
    }
}

/// `MachineBacklightController.post`.
async fn backlight(app: Arc<App>, req: Request) -> Reply {
    if std::str::from_utf8(&req.body).is_err() {
        // json.loads raises UnicodeDecodeError, which the handler lets escape.
        return Reply::error(Kind::Base, 500, &req);
    }
    let settings = match req.json() {
        Ok(settings) => settings,
        Err(error) => {
            return Reply::base().status(403).json(json!({
                "status": "error",
                "error": "invalid json",
                "json_error": error.message,
            }));
        }
    };
    // `"brightness" in settings` works on any container; `.get` only on a dict.
    let settings = match settings {
        Value::Object(map) => map,
        Value::Array(items) if items.contains(&json!("brightness")) => {
            return Reply::error(Kind::Base, 500, &req);
        }
        Value::String(text) if text.contains("brightness") => {
            return Reply::error(Kind::Base, 500, &req);
        }
        Value::Array(_) | Value::String(_) => serde_json::Map::new(),
        _ => return Reply::error(Kind::Base, 500, &req),
    };
    let Some(brightness) = settings.get("brightness").cloned() else {
        return Reply::base().status(400).json(json!({
            "status": "error",
            "error": "brightness value is required",
        }));
    };
    let interpolation = settings
        .get("interpolation")
        .cloned()
        .unwrap_or_else(|| json!("curve"));
    let animation_time = settings
        .get("animation_time")
        .cloned()
        .unwrap_or_else(|| json!(1));
    // A `screen_brightness` to try instead of the saved one, for this fade
    // only: the Dial's brightness screen while the knob turns. Not saved.
    let preview = match settings.get(keys::SCREEN_BRIGHTNESS) {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(preview) if !value.is_boolean() => Some(preview),
            _ => {
                return Reply::base().status(400).json(json!({
                    "status": "error",
                    "error": "screen_brightness must be a number",
                }));
            }
        },
    };
    if !brightness.is_null() {
        tracing::info!("Dimming to {}", crate::ota::python_str(&brightness));
        let leave_alone = app.emulated() || app.env.hooks.fake_hardware;
        let controller = app.backlight.clone();
        let guard = app
            .diagnostics
            .submit(crate::diagnostics::BlockingKind::Backlight);
        let _ = tokio::task::spawn_blocking(move || {
            guard.mark_started();
            let _guard = guard;
            controller.dim(
                &brightness,
                &interpolation,
                &animation_time,
                preview,
                leave_alone,
            )
        })
        .await;
    }
    Reply::base()
}

/// `MachineResetHandler.get` (a `LocalAccessHandler`).
async fn factory_reset(app: Arc<App>, req: Request) -> Reply {
    if req.get_argument("confirm").as_deref() != Some("true") {
        return Reply::base()
            .status(400)
            .json(json!({"error": "Confirmation required. Add confirm=true"}));
    }
    if app.emulated() {
        tracing::warn!("Factory reset only simluated in emulated mode");
        return Reply::base().json(json!({"status": "success", "message": "Emulated mode"}));
    }
    // First, while nothing is lost: without it the machine would stay on the
    // production line's update channel for good.
    if let Err(error) = app.ota.leave_production_line() {
        tracing::error!("Could not record that the machine left the line: {error}");
        return Reply::error(Kind::Base, 500, &req);
    }
    tracing::warn!("Performing factory reset");
    let rebooted = {
        let app = app.clone();
        tokio::task::spawn_blocking(move || {
            let _ = app.community.factory_reset_local(&app);
            cleanup_factory_reset_data(&app.env.paths.system.factory_reset_root);
            app.host.run(&["reboot"]).is_ok()
        })
        .await
        .unwrap_or(false)
    };
    if !rebooted {
        // subprocess.run("reboot") raising FileNotFoundError.
        return Reply::error(Kind::Base, 500, &req);
    }
    Reply::base()
}

/// `UpdateOSStatus.get`.
async fn os_update_status(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().json(app.os_update.to_json())
}

/// `MachineTimeHandler.post`: set the clock from an ISO 8601 date, aware
/// dates converted to the machine's local time.
async fn set_time(app: Arc<App>, req: Request) -> Reply {
    let data = std::str::from_utf8(&req.body)
        .ok()
        .and_then(|text| pyfmt::loads_lenient(text).ok());
    let Some(data) = data else {
        return Reply::base()
            .status(400)
            .json(json!({"error": "Invalid JSON"}));
    };
    let Value::Object(data) = data else {
        // data.get on a list or a string raises AttributeError.
        return Reply::error(Kind::Base, 500, &req);
    };
    let iso_date = data.get("date").cloned().unwrap_or(Value::Null);
    if !crate::config::python_truthy(&iso_date) {
        return Reply::base()
            .status(400)
            .json(json!({"error": "Missing 'date' in request"}));
    }
    let Value::String(iso_date) = iso_date else {
        return Reply::error(Kind::Base, 500, &req);
    };
    let Some(parsed) = crate::clock::python_fromisoformat(&iso_date.replace('Z', "+00:00")) else {
        return Reply::base()
            .status(400)
            .json(json!({"error": "Invalid ISO date format"}));
    };
    let local = parsed.in_timezone(&chrono::Local);
    let result = {
        let app = app.clone();
        tokio::task::spawn_blocking(move || crate::clock::set_system_datetime(&app.host, &local))
            .await
    };
    match result {
        Ok(Ok(())) => Reply::base().json(json!({"status": "success"})),
        Ok(Err(crate::clock::SetTimeError::Failed(_))) => Reply::base()
            .status(500)
            .json(json!({"error": "Failed to set system time"})),
        _ => Reply::error(Kind::Base, 500, &req),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeRunner;
    use crate::testing::{app, call, call_with_headers, json as body};

    fn fake_host(app: &App) -> Arc<FakeRunner> {
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        runner
    }

    /// tests/test_factory_reset.py::test_factory_reset_cleanup_preserves_hidden_identity_cache
    #[test]
    fn cleanup_preserves_hidden_identity_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = dir.path().join(".device-identity").join("device-uuid");
        std::fs::create_dir(identity.parent().expect("parent")).expect("mkdir");
        std::fs::write(&identity, "123e4567-e89b-42d3-a456-426614174000\n").expect("write");
        std::fs::write(dir.path().join("settings.json"), "user data").expect("write");
        std::fs::create_dir(dir.path().join("profiles")).expect("mkdir");
        std::fs::write(dir.path().join("profiles/profile.json"), "{}").expect("write");

        cleanup_factory_reset_data(dir.path());

        assert_eq!(
            std::fs::read_to_string(&identity).expect("read"),
            "123e4567-e89b-42d3-a456-426614174000\n"
        );
        assert!(!dir.path().join("settings.json").exists());
        assert!(!dir.path().join("profiles").exists());
    }

    /// tests/test_factory_reset.py::test_factory_reset_cleanup_continues_after_deletion_error
    #[test]
    fn cleanup_continues_after_deletion_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let undeletable = dir.path().join("undeletable.json");
        let removable = dir.path().join("removable.json");
        std::fs::write(&undeletable, "in use").expect("write");
        std::fs::write(&removable, "user data").expect("write");
        cleanup_with(dir.path(), |path, _| {
            if path == undeletable {
                Err(std::io::Error::other("file is busy"))
            } else {
                std::fs::remove_file(path)
            }
        });
        assert!(undeletable.exists());
        assert!(!removable.exists());
    }

    fn user_root(app: &App) -> std::path::PathBuf {
        let root = app.env.paths.system.factory_reset_root.clone();
        std::fs::create_dir_all(root.join("profiles")).expect("mkdir");
        std::fs::write(root.join("profiles/profile.json"), "{}").expect("write");
        std::fs::write(root.join("config.yml"), "user: {}").expect("write");
        std::fs::create_dir_all(root.join(".device-identity")).expect("mkdir");
        root
    }

    fn assert_nothing_wiped(root: &Path, runner: &FakeRunner) {
        assert!(runner.calls.lock().is_empty());
        assert!(root.join("profiles/profile.json").exists());
        assert!(root.join("config.yml").exists());
    }

    /// tests/test_api_machine.py::TestFactoryResetRoute (not emulated).
    #[tokio::test]
    async fn factory_reset_route() {
        let (_dir, app) = crate::testing::app_with(crate::env::BackendMode::Fika, |_| {});
        let runner = fake_host(&app);
        let root = user_root(&app);
        let uri = "/api/v1/machine/factory_reset";

        let reply = call(&app, http::Method::GET, uri, "").await;
        assert_eq!(reply.status_code(), 400);
        assert_eq!(
            body(&reply),
            json!({"error": "Confirmation required. Add confirm=true"})
        );
        assert_nothing_wiped(&root, &runner);

        let reply = call(&app, http::Method::GET, &format!("{uri}?confirm=yes"), "").await;
        assert_eq!(reply.status_code(), 400);
        assert_nothing_wiped(&root, &runner);

        for host in ["meticulous.local", "localhost"] {
            let reply = call_with_headers(
                &app,
                http::Method::GET,
                &format!("{uri}?confirm=true"),
                "",
                &[("Host", host), ("X-Real-IP", "192.168.1.50")],
            )
            .await;
            assert_eq!(reply.status_code(), 403);
            assert_eq!(
                body(&reply),
                json!({"status": "error", "error": "This endpoint can only be accessed locally"})
            );
            assert_nothing_wiped(&root, &runner);
        }

        let reply = call(&app, http::Method::GET, &format!("{uri}?confirm=true"), "").await;
        assert_eq!(reply.status_code(), 200);
        assert!(reply.body().is_empty());
        assert_eq!(runner.argvs(), vec![vec!["reboot".to_string()]]);
        let left: Vec<String> = std::fs::read_dir(&root)
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        // Only hidden entries survive (.device-identity, .dbmigrations).
        assert!(left.contains(&".device-identity".to_string()));
        assert!(left.iter().all(|name| name.starts_with('.')), "{left:?}");
    }

    /// A boot of the machine whose disk is `root`, on an image of `channel`
    /// built at `time`: the user partition holds the settings, the updater
    /// reads its channel from `/etc/hawkbit`.
    fn boot_image(root: &Path, channel: &str, time: &str) -> Arc<App> {
        let mut env = crate::env::Env::for_tests(root, crate::env::BackendMode::Fika);
        env.paths.config_dir = env.paths.system.factory_reset_root.join("config");
        let system = &env.paths.system;
        for dir in [
            &env.paths.config_dir,
            &system.hawkbit_dir,
            &root.join("opt"),
        ] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(&system.image_build_channel, format!("{channel}\n")).expect("channel");
        let date = format!("Fri, 29 May 2026 {time} +0000\n");
        std::fs::write(&system.image_build_date, date).expect("date");
        let app = App::new_with_lookup(
            env,
            Arc::new(crate::logging::LogHooks::default()),
            crate::sentry_reporting::Reporting::init(false),
            |_| None,
        );
        fake_host(&app);
        app.ota.init();
        app
    }

    /// The channel in the settings, once the updater's file says the same.
    fn follows(app: &App) -> String {
        let hawkbit = &app.env.paths.system.hawkbit_dir;
        let file = std::fs::read_to_string(hawkbit.join("channel")).expect("channel file");
        let setting = app.config.get(keys::USER, keys::UPDATE_CHANNEL);
        assert_eq!(setting, json!(file.trim()));
        file.trim().to_string()
    }

    async fn reset(app: &Arc<App>) {
        let uri = "/api/v1/machine/factory_reset?confirm=true";
        let reply = call(app, http::Method::GET, uri, "").await;
        assert_eq!(reply.status_code(), 200);
        assert!(!app.env.paths.config_file().exists());
    }

    /// Regression: machines update themselves on the production line, or leave
    /// it on the line's channel and never get a stable release: there is no
    /// unlock code to take them off it any more.
    /// Expected: `factory` on every boot of a factory image until the factory
    /// reset that ends the line, `stable` from then on: even when something
    /// saves the settings before the reboot, after a later reset, and when the
    /// machine goes back to that image from an update (the rear button). A
    /// channel the user picks is kept, and a reset on any other
    /// image leaves it on that image's channel.
    /// Catches: the reset not recorded, recorded where the reset wipes it, or
    /// a factory image sent to `stable` on its first boot.
    #[tokio::test]
    async fn the_factory_reset_takes_a_machine_off_the_production_line() {
        let disk = tempfile::tempdir().expect("disk");
        let factory = || boot_image(disk.path(), "factory", "12:00:00");
        assert_eq!(follows(&factory()), "factory");
        let on_the_line = factory();
        assert_eq!(follows(&on_the_line), "factory");

        reset(&on_the_line).await;
        // A setting saved before the reboot brings the old ones back.
        on_the_line.config.save();
        let sold = factory();
        assert_eq!(follows(&sold), "stable");
        reset(&sold).await;
        assert_eq!(follows(&factory()), "stable");

        let updated = boot_image(disk.path(), "stable", "13:00:00");
        assert_eq!(follows(&updated), "stable");
        let back = factory();
        assert_eq!(follows(&back), "stable");
        back.config
            .set_and_save(keys::USER, keys::UPDATE_CHANNEL, json!("beta"));
        assert_eq!(
            factory().config.get(keys::USER, keys::UPDATE_CHANNEL),
            json!("beta")
        );

        let disk = tempfile::tempdir().expect("disk");
        reset(&boot_image(disk.path(), "beta", "12:00:00")).await;
        assert_eq!(
            follows(&boot_image(disk.path(), "beta", "12:00:00")),
            "beta"
        );
    }

    /// Regression: a reset that could not take the machine off the line looks
    /// done, and the machine ships on the line's channel.
    /// Expected: an error, which the Dial shows, with nothing wiped and no
    /// reboot, so the reset can be tried again.
    /// Catches: the failure only logged.
    #[tokio::test]
    async fn a_reset_that_cannot_leave_the_line_wipes_nothing() {
        let disk = tempfile::tempdir().expect("disk");
        let app = boot_image(disk.path(), "factory", "12:00:00");
        let runner = fake_host(&app);
        let root = user_root(&app);
        // A folder in its place: the file cannot be written.
        std::fs::create_dir(root.join(".left-production-line")).expect("mkdir");
        let uri = "/api/v1/machine/factory_reset?confirm=true";
        let reply = call(&app, http::Method::GET, uri, "").await;
        assert_eq!(reply.status_code(), 500);
        assert_nothing_wiped(&root, &runner);
    }

    /// tests/test_api_machine.py::test_confirmed_reset_is_only_simulated_on_an_emulated_machine
    #[tokio::test]
    async fn factory_reset_is_simulated_when_emulated() {
        let (_dir, app) = app();
        let runner = fake_host(&app);
        let root = user_root(&app);
        let reply = call(
            &app,
            http::Method::GET,
            "/api/v1/machine/factory_reset?confirm=true",
            "",
        )
        .await;
        assert_eq!(reply.status_code(), 200);
        assert_eq!(
            body(&reply),
            json!({"status": "success", "message": "Emulated mode"})
        );
        assert_nothing_wiped(&root, &runner);
    }

    fn backlight_files(app: &App) -> std::path::PathBuf {
        let dir = app.env.paths.system.backlight.clone();
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("brightness"), "20\n").expect("write");
        std::fs::write(dir.join("max_brightness"), "200\n").expect("write");
        dir
    }

    async fn post_backlight(app: &Arc<App>, body: &str) -> Reply {
        call(
            app,
            http::Method::POST,
            "/api/v1/machine/backlight",
            body.to_string(),
        )
        .await
    }

    /// The handler tests drive the sysfs files, so the hardware is "real".
    fn real_backlight_app() -> (tempfile::TempDir, Arc<App>) {
        crate::testing::app_custom(crate::env::BackendMode::Fika, |env| {
            env.hooks.fake_hardware = false;
        })
    }

    /// tests/test_api_machine.py::TestBacklightRoute::test_get_is_not_supported
    #[tokio::test]
    async fn backlight_get_is_not_supported() {
        let (_dir, app) = app();
        let reply = call(&app, http::Method::GET, "/api/v1/machine/backlight", "").await;
        assert_eq!(reply.status_code(), 405);
    }

    /// tests/test_api_machine.py::TestBacklightRoute::test_brightness_is_written_to_sysfs_as_a_fraction_of_max
    #[tokio::test]
    async fn brightness_is_written_as_a_fraction_of_max() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let reply = post_backlight(
            &app,
            r#"{"brightness": 0.5, "interpolation": "linear", "animation_time": 0.04}"#,
        )
        .await;
        assert_eq!(reply.status_code(), 200);
        assert!(reply.body().is_empty());
        app.backlight.wait();
        assert_eq!(
            std::fs::read_to_string(dir.join("brightness")).expect("read"),
            "100"
        );
    }

    /// tests/test_api_machine.py::TestBacklightRoute::test_brightness_above_one_is_clamped_to_max
    #[tokio::test]
    async fn brightness_above_one_is_clamped_to_max() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let reply = post_backlight(&app, r#"{"brightness": 1.7, "animation_time": 0.04}"#).await;
        assert_eq!(reply.status_code(), 200);
        app.backlight.wait();
        assert_eq!(
            std::fs::read_to_string(dir.join("brightness")).expect("read"),
            "200"
        );
    }

    /// tests/test_api_machine.py::TestBacklightRoute::test_dimming_defaults_to_a_one_second_curve:
    /// a curve over 75 steps ends at the target.
    #[tokio::test]
    async fn dimming_defaults_to_a_one_second_curve() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let started = std::time::Instant::now();
        let reply = post_backlight(&app, r#"{"brightness": 0.8}"#).await;
        assert_eq!(reply.status_code(), 200);
        app.backlight.wait();
        assert!(started.elapsed() >= std::time::Duration::from_millis(900));
        assert_eq!(
            std::fs::read_to_string(dir.join("brightness")).expect("read"),
            "160"
        );
    }

    /// tests/test_api_machine.py::TestBacklightRoute::test_emulated_machine_never_touches_sysfs
    #[tokio::test]
    async fn emulated_machine_never_touches_sysfs() {
        let (_dir, app) = app();
        let dir = backlight_files(&app);
        let reply = post_backlight(&app, r#"{"brightness": 0.5, "animation_time": 0.04}"#).await;
        assert_eq!(reply.status_code(), 200);
        assert!(!app.backlight.is_adjusting());
        assert_eq!(
            std::fs::read_to_string(dir.join("brightness")).expect("read"),
            "20\n"
        );
    }

    /// tests/test_api_machine.py::TestBacklightRoute: null brightness, a
    /// missing one, invalid JSON.
    #[tokio::test]
    async fn backlight_rejections() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let reply = post_backlight(&app, r#"{"brightness": null}"#).await;
        assert_eq!(reply.status_code(), 200);
        assert!(!app.backlight.is_adjusting());

        let reply = post_backlight(&app, r#"{"interpolation": "linear"}"#).await;
        assert_eq!(reply.status_code(), 400);
        assert_eq!(
            body(&reply),
            json!({"status": "error", "error": "brightness value is required"})
        );

        let reply = post_backlight(&app, "{brightness").await;
        assert_eq!(reply.status_code(), 403);
        assert_eq!(
            body(&reply),
            json!({
                "status": "error",
                "error": "invalid json",
                "json_error": "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)",
            })
        );
        assert_eq!(
            post_backlight(&app, r#""brightness""#).await.status_code(),
            500
        );
        assert_eq!(post_backlight(&app, "5").await.status_code(), 500);
        assert_eq!(post_backlight(&app, "[1]").await.status_code(), 400);
        assert_eq!(
            std::fs::read_to_string(dir.join("brightness")).expect("read"),
            "20\n"
        );
    }

    fn post_settings(app: &Arc<App>, body: &str) -> impl std::future::Future<Output = Reply> {
        call(
            app,
            http::Method::POST,
            "/api/v1/settings",
            body.to_string(),
        )
    }

    fn sysfs_brightness(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("brightness")).expect("read")
    }

    /// Without it a user who turned the screen down would get full brightness
    /// back on every wake, since the Dial always asks for level 1. Expected
    /// values: max_brightness 200 (the fixture) times the level times the
    /// light for the saved `screen_brightness` (0.5^1.6 = 0.3299, see
    /// `backlight::perceived_to_light`); saving it moves the last level (1,
    /// the default) to the new value at once, without a fade.
    #[tokio::test]
    async fn saved_screen_brightness_scales_every_level() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let saved = std::time::Instant::now();
        let reply = post_settings(&app, r#"{"screen_brightness": 0.5}"#).await;
        assert_eq!(reply.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "66");
        // No fade: the one second curve every other dim uses would take 1 s.
        assert!(saved.elapsed() < std::time::Duration::from_millis(500));

        let reply = post_backlight(&app, r#"{"brightness": 0.5, "animation_time": 0.04}"#).await;
        assert_eq!(reply.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "33");
    }

    /// The Dial's brightness screen previews the knob's value through
    /// `screen_brightness` on the backlight route; a cancel sends level 1
    /// without it. Without this test a preview that leaked into the saved
    /// value would leave the cancelled brightness in place. Expected values:
    /// 200 times the light for 0.25 (0.25^1.6 = 0.1088), then the saved 1.0
    /// (the default), then a preview below `config::SCREEN_BRIGHTNESS_MIN`,
    /// clamped to 0.01 (200 * 0.01^1.6 = 0.13), held at the panel's lowest
    /// lit step, 1.
    #[tokio::test]
    async fn screen_brightness_preview_is_not_saved() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        let preview = r#"{"brightness": 1, "screen_brightness": 0.25, "animation_time": 0.04}"#;
        assert_eq!(post_backlight(&app, preview).await.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "22");
        assert_eq!(app.backlight.screen_brightness(), 1.0);
        assert_eq!(
            app.config.get_f64(keys::USER, keys::SCREEN_BRIGHTNESS),
            Some(1.0)
        );

        let cancel = r#"{"brightness": 1, "animation_time": 0.04}"#;
        assert_eq!(post_backlight(&app, cancel).await.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "200");

        let too_dark = r#"{"brightness": 1, "screen_brightness": 0, "animation_time": 0.04}"#;
        assert_eq!(post_backlight(&app, too_dark).await.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "1");

        // A lit level that rounds to nothing keeps the panel at its lowest
        // step (200 * 0.1 * 0.01^1.6 = 0.013); level 0 still turns it off.
        let dim_idle = r#"{"brightness": 0.1, "screen_brightness": 0.01, "animation_time": 0.04}"#;
        assert_eq!(post_backlight(&app, dim_idle).await.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "1");
        let off = r#"{"brightness": 0, "animation_time": 0.04}"#;
        assert_eq!(post_backlight(&app, off).await.status_code(), 200);
        app.backlight.wait();
        assert_eq!(sysfs_brightness(&dir), "0");
    }

    /// A preview that is not a number is refused before the panel moves.
    #[tokio::test]
    async fn screen_brightness_preview_must_be_a_number() {
        let (_dir, app) = real_backlight_app();
        let dir = backlight_files(&app);
        for preview in [r#""0.5""#, "true"] {
            let reply = post_backlight(
                &app,
                &format!(r#"{{"brightness": 1, "screen_brightness": {preview}}}"#),
            )
            .await;
            assert_eq!(reply.status_code(), 400);
            assert_eq!(
                body(&reply),
                json!({"status": "error", "error": "screen_brightness must be a number"})
            );
        }
        assert!(!app.backlight.is_adjusting());
        assert_eq!(sysfs_brightness(&dir), "20\n");
    }

    async fn post_time(app: &Arc<App>, body: &str) -> Reply {
        call(
            app,
            http::Method::POST,
            "/api/v1/machine/time",
            body.to_string(),
        )
        .await
    }

    /// tests/test_api_machine.py::TestMachineTimeRoute::test_naive_iso_date_is_passed_to_date_command_unchanged
    #[tokio::test]
    async fn naive_iso_date_is_passed_to_date_unchanged() {
        let (_dir, app) = app();
        let runner = fake_host(&app);
        let reply = post_time(&app, r#"{"date": "2026-10-09T12:34:56"}"#).await;
        assert_eq!(reply.status_code(), 200);
        assert_eq!(body(&reply), json!({"status": "success"}));
        assert_eq!(
            runner.argvs(),
            vec![vec!["date", "--set", "2026-10-09 12:34:56"]]
        );
    }

    /// tests/test_api_machine.py::TestMachineTimeRoute: rejected requests
    /// never touch the clock.
    #[tokio::test]
    async fn invalid_time_requests_are_rejected() {
        let (_dir, app) = app();
        let runner = fake_host(&app);
        for (request, error) in [
            ("{not json", "Invalid JSON"),
            (
                r#"{"time": "2026-10-09T12:34:56Z"}"#,
                "Missing 'date' in request",
            ),
            (r#"{"date": ""}"#, "Missing 'date' in request"),
            (r#"{"date": "09/10/2026 12:34"}"#, "Invalid ISO date format"),
        ] {
            let reply = post_time(&app, request).await;
            assert_eq!(reply.status_code(), 400, "{request}");
            assert_eq!(body(&reply), json!({"error": error}));
        }
        assert_eq!(post_time(&app, r#"{"date": 5}"#).await.status_code(), 500);
        assert_eq!(post_time(&app, "[]").await.status_code(), 500);
        assert!(runner.calls.lock().is_empty());
    }

    /// tests/test_api_machine.py::TestMachineTimeRoute::test_failing_date_command_reports_500
    #[tokio::test]
    async fn failing_date_command_reports_500() {
        let (_dir, app) = app();
        let runner = fake_host(&app);
        runner.exit_with("date", 1);
        let reply = post_time(&app, r#"{"date": "2026-10-09T12:34:56"}"#).await;
        assert_eq!(reply.status_code(), 500);
        assert_eq!(body(&reply), json!({"error": "Failed to set system time"}));
        runner.missing("date");
        let reply = post_time(&app, r#"{"date": "2026-10-09T12:34:56"}"#).await;
        assert_eq!(reply.status_code(), 500);
        assert_eq!(reply.header("Content-Type"), Some("application/json"));
    }
}
