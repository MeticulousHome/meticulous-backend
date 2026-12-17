//! `api/profiles.py`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::app::App;
use crate::http::{Kind, Reply, Request, Route, StaticOptions};
use crate::profiles::ProfileError;

pub fn routes(app: &App) -> Vec<Route> {
    let m = "api.profiles";
    vec![
        Route::new("/profile/list", Kind::Base, m, "ListHandler").get(list),
        Route::new("/profile/save", Kind::Base, m, "SaveProfileHandler").post(save),
        Route::new(
            "/profile/from_manual",
            Kind::Base,
            m,
            "CreateProfileFromManualHandler",
        )
        .post(from_manual),
        // LoadProfileHandler defines get and post for both of its routes;
        // each route serves one (the other was a 500, now a 405).
        Route::new("/profile/load", Kind::Base, m, "LoadProfileHandler")
            .post(load_posted)
            .class_methods(&["get", "post"]),
        Route::new("/profile/defaults", Kind::Base, m, "ListDefaultsHandler").get(defaults),
        Route::new("/profile/image([/]*)", Kind::Base, m, "ListImagesHandler").get(list_images),
        Route::new(
            "/profile/image/(.*)",
            Kind::Static(StaticOptions {
                root: app.env.paths.images.clone(),
                default_filename: None,
            }),
            m,
            "StaticFileHandler",
        ),
        Route::new(
            "/profile/load/([0-9a-fA-F-]+)",
            Kind::Base,
            m,
            "LoadProfileHandler",
        )
        .get(load_by_id)
        .class_methods(&["get", "post"]),
        Route::new(
            "/profile/get/([0-9a-fA-F-]+)",
            Kind::Base,
            m,
            "GetProfileHandler",
        )
        .get(get),
        Route::new(
            "/profile/delete/([0-9a-fA-F-]+)",
            Kind::Base,
            m,
            "DeleteProfileHandler",
        )
        .get(delete)
        .delete(delete),
        Route::new("/profile/changes", Kind::Base, m, "ChangesHandler").get(changes),
        Route::new("/profile/last", Kind::Base, m, "LastProfileHandler").get(last),
        Route::new("/profile/selected", Kind::Base, m, "SelectedProfileHandler").get(selected),
        Route::new("/profile/legacy", Kind::Base, m, "LegacyProfileHandler").post(legacy),
    ]
}

fn error(status: u16, body: Value) -> Reply {
    Reply::base().status(status).json(body)
}

fn busy() -> Reply {
    error(409, json!({"status": "error", "error": "machine is busy"}))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn list(app: Arc<App>, req: Request) -> Reply {
    let full = req.get_argument_or("full", "false").to_lowercase() == "true";
    if crate::limited_access::is_limited_access(&app.config) {
        return Reply::base().dumps(Value::Array(app.simple_profile.list(full)));
    }
    let profiles: Vec<Value> = app
        .profiles
        .list_profiles()
        .into_iter()
        // Manual profiles are reached from the manual-mode setup flow.
        .filter(|p| p.get("manual") != Some(&Value::Bool(true)))
        .map(|mut p| {
            if !full && let Some(map) = p.as_object_mut() {
                map.shift_remove("stages");
            }
            p
        })
        .collect();
    Reply::base().dumps(Value::Array(profiles))
}

async fn defaults(app: Arc<App>, _req: Request) -> Reply {
    if crate::limited_access::is_limited_access(&app.config) {
        return Reply::base().dumps(app.simple_profile.defaults());
    }
    let mut default: Vec<Value> = app.simple_profile.get().into_iter().collect();
    for profile in app.spring_lever_profiles.get() {
        let profile_id = profile.get("id").and_then(Value::as_str);
        let duplicate = profile_id.is_some_and(|id| {
            default
                .iter()
                .any(|p| p.get("id").and_then(Value::as_str) == Some(id))
        });
        if !duplicate {
            default.push(profile);
        }
    }
    Reply::base().dumps(json!({"default": default, "community": []}))
}

/// `json.loads(body, parse_constant=...)` that refuses NaN and Infinity.
pub(super) fn parse_profile_body(body: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(body).map_err(|e| e.to_string())?;
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(value),
        Err(_) => {
            for token in ["-Infinity", "Infinity", "NaN"] {
                if bare_token(text, token) {
                    return Err(format!("Invalid number {token}"));
                }
            }
            crate::http::parse_python_json(body).map_err(|e| e.message)
        }
    }
}

/// Whether `token` appears outside a string.
fn bare_token(text: &str, token: &str) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
        } else if text[i..].starts_with(token) {
            return true;
        }
    }
    false
}

async fn save(app: Arc<App>, req: Request) -> Reply {
    let change_id = req.header("X-Change-Id").map(str::to_string);
    if crate::pour_over::looks_like_pour_over(&req.body) {
        return crate::pour_over::error_reply(&profile::PourOverProfileError::TooLarge);
    }
    let data = match parse_profile_body(&req.body) {
        Ok(data) => data,
        Err(cause) => {
            tracing::warn!("Failed to save profile: {cause}");
            return error(
                400,
                json!({"status": "error", "error": "failed to save profile", "cause": cause}),
            );
        }
    };
    let is_pour_over = data.get("brew_type").and_then(Value::as_str) == Some("pour_over");
    let result = blocking(move || {
        if is_pour_over {
            app.pour_over
                .save_profile(&app, data, change_id)
                .map_err(SaveError::PourOver)
        } else {
            app.profiles
                .save_profile(&app, data.clone(), false, change_id, false)
                .map_err(|e| SaveError::Espresso(e, data))
        }
    })
    .await;
    match result {
        Some(Ok(response)) => Reply::base().json(response),
        Some(Err(SaveError::PourOver(e))) => {
            tracing::warn!("Rejected Pour Over profile: {e}");
            crate::pour_over::error_reply(&e)
        }
        Some(Err(SaveError::Espresso(ProfileError::Validation(message), data))) => {
            let id = data.get("id").cloned().unwrap_or(Value::Null);
            tracing::warn!(
                "Rejected espresso profile {}: {message}",
                crate::metconfig::py_repr(&id)
            );
            error(
                400,
                json!({"status": "error", "error": format!("JSON validation error: {message}")}),
            )
        }
        Some(Err(SaveError::Espresso(e, _))) => {
            tracing::warn!("Failed to save profile: {e}");
            error(
                400,
                json!({"status": "error", "error": "failed to save profile", "cause": e.to_string()}),
            )
        }
        None => Reply::error(Kind::Base, 500, &req),
    }
}

enum SaveError {
    PourOver(profile::PourOverProfileError),
    Espresso(ProfileError, Value),
}

async fn from_manual(app: Arc<App>, req: Request) -> Reply {
    let data = if req.body.is_empty() {
        json!({})
    } else {
        match req.json() {
            Ok(v) => v,
            Err(e) => {
                return error(
                    400,
                    json!({"status": "error", "error": "failed to create profile from manual brew", "cause": e.message}),
                );
            }
        }
    };
    let Value::Object(map) = &data else {
        return error(
            400,
            json!({"status": "error", "error": "body must be a JSON object"}),
        );
    };
    let name = map.get("name").cloned();
    if name.as_ref().is_some_and(|n| !n.is_string()) {
        return error(
            400,
            json!({"status": "error", "error": "name must be a string"}),
        );
    }
    let shot_id = map.get("shot_id").cloned();
    if shot_id.as_ref().is_some_and(|s| !s.is_string()) {
        return error(
            400,
            json!({"status": "error", "error": "shot_id must be a string"}),
        );
    }
    let change_id = req.header("X-Change-Id").map(str::to_string);
    let outcome = blocking(
        move || -> Result<Value, crate::manual_mode::FromManualError> {
            let shot = crate::manual_mode::find_manual_shot(
                &app,
                shot_id.as_ref().and_then(Value::as_str),
            )?;
            let profile = crate::manual_mode::build_profile_from_manual_shot(
                &shot,
                name.as_ref().and_then(Value::as_str),
            )?;
            app.profiles
                .save_profile(&app, profile, false, change_id, false)
                .map_err(crate::manual_mode::FromManualError::Profile)
        },
    )
    .await;
    use crate::manual_mode::FromManualError as E;
    match outcome {
        Some(Ok(response)) => Reply::base().json(response),
        Some(Err(E::NotFound(_))) => error(
            404,
            json!({"status": "error", "error": "no manual brew found"}),
        ),
        Some(Err(E::NoTargets)) => error(
            409,
            json!({"status": "error", "error": "shot has no target samples"}),
        ),
        Some(Err(E::Profile(ProfileError::Validation(message)))) => error(
            400,
            json!({"status": "error", "error": format!("JSON validation error: {message}")}),
        ),
        Some(Err(other)) => {
            tracing::warn!("Failed to create profile from manual brew: {other}");
            error(
                400,
                json!({"status": "error", "error": "failed to create profile from manual brew", "cause": other.to_string()}),
            )
        }
        None => Reply::error(Kind::Base, 500, &req),
    }
}

/// `LoadProfileHandler.get(profile_id)`.
async fn load_by_id(app: Arc<App>, req: Request) -> Reply {
    if !app.machine.is_idle() {
        return busy();
    }
    let id = req.arg(0).unwrap_or("").to_string();
    let limited = if crate::limited_access::is_limited_access(&app.config) {
        app.simple_profile.get_by_id(&id)
    } else {
        None
    };
    if let Some(limited) = limited {
        let outcome = blocking({
            let app = app.clone();
            move || app.profiles.send_profile_to_esp32(&app, limited)
        })
        .await;
        return match outcome {
            Some(Ok(Some(profile))) => {
                Reply::base().json(json!({"name": profile.get("name"), "id": profile.get("id")}))
            }
            Some(Ok(None)) => error(
                403,
                json!({"status": "error", "error": "high strain on motor"}),
            ),
            Some(Err(ProfileError::Validation(message))) => error(
                400,
                json!({"status": "error", "error": format!("JSON validation error: {message}")}),
            ),
            Some(Err(ProfileError::UnsupportedFirmware(message))) => {
                error(400, json!({"status": "error", "error": message}))
            }
            // PARITY: other errors are uncaught on this path in Python.
            _ => Reply::error(Kind::Base, 500, &req),
        };
    }
    let outcome = blocking({
        let app = app.clone();
        let id = id.clone();
        move || -> Result<Option<Value>, ProfileError> {
            if app.profiles.get_profile(&id).is_none() {
                return Ok(None);
            }
            app.profiles.load_profile_and_send(&app, &id)
        }
    })
    .await;
    match outcome {
        Some(Ok(Some(profile))) => {
            Reply::base().json(json!({"name": profile.get("name"), "id": profile.get("id")}))
        }
        Some(Ok(None)) => error(
            404,
            json!({"status": "error", "error": "profile not found", "id": id}),
        ),
        Some(Err(ProfileError::Validation(message))) => error(
            400,
            json!({"status": "error", "error": format!("JSON validation error: {message}")}),
        ),
        Some(Err(ProfileError::UnsupportedFirmware(message))) => {
            error(400, json!({"status": "error", "error": message}))
        }
        Some(Err(e)) => {
            tracing::warn!("Failed to execute profile in place: {e}");
            error(
                400,
                json!({"status": "error", "error": format!("failed to load profile {e}")}),
            )
        }
        None => Reply::error(Kind::Base, 500, &req),
    }
}

/// `LoadProfileHandler.post()`: load the profile in the body.
async fn load_posted(app: Arc<App>, req: Request) -> Reply {
    if !app.machine.is_idle() {
        return busy();
    }
    let data = match req.json() {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!("JSON decode error: {}", e.message);
            return error(
                400,
                json!({"status": "error", "error": format!("Invalid JSON: {}", e.message)}),
            );
        }
    };
    tracing::warn!("Parsed data: {}", crate::metconfig::py_repr(&data));
    let outcome = blocking({
        let app = app.clone();
        move || app.profiles.send_profile_to_esp32(&app, data)
    })
    .await;
    match outcome {
        Some(Ok(Some(profile))) => {
            Reply::base().json(json!({"name": profile.get("name"), "id": profile.get("id")}))
        }
        Some(Ok(None)) => error(
            403,
            json!({"status": "error", "error": "high strain on motor"}),
        ),
        Some(Err(ProfileError::Validation(message))) => error(
            400,
            json!({"status": "error", "error": format!("JSON validation error: {message}")}),
        ),
        Some(Err(ProfileError::Variable { class, message })) => error(
            400,
            json!({"status": "error", "error": format!("variable error: {class}:{message}")}),
        ),
        Some(Err(ProfileError::UnsupportedFirmware(message))) => {
            error(400, json!({"status": "error", "error": message}))
        }
        Some(Err(e)) => {
            tracing::warn!("Failed to execute profile in place: {e}");
            error(
                400,
                json!({"status": "error", "error": format!("failed to load profile {e}")}),
            )
        }
        None => Reply::error(Kind::Base, 500, &req),
    }
}

async fn legacy(app: Arc<App>, req: Request) -> Reply {
    if !app.config.get_bool(
        crate::config::keys::USER,
        crate::config::keys::ALLOW_LEGACY_JSON,
    ) {
        return Reply::base().status(404);
    }
    if !app.machine.is_idle() {
        return busy();
    }
    let data = match req.json() {
        Ok(data) => data,
        Err(e) => {
            return error(
                400,
                json!({"status": "error", "error": format!("failed to load profile {}", e.message)}),
            );
        }
    };
    // Never allow the legacy raw-upload route to bypass displacement safety
    // validation, firmware version gating, or active motor/pressure interlocks.
    if profile::uses_piston_position_dynamics(&data) {
        if app
            .alarms
            .end_time(crate::alarms::AlarmType::MotorStressed)
            .is_some()
            || app.machine.is_over_pressure_active()
        {
            return error(
                400,
                json!({"status": "error", "error": "refused legacy displacement upload while safety interlock is active"}),
            );
        }
        if let Err(err) = profile::validate_displacement_stages(&data) {
            return error(
                400,
                json!({"status": "error", "error": format!("JSON validation error: {err}")}),
            );
        }
        if !esp::supports_piston_position_dynamics(app.machine.firmware_running().as_ref()) {
            let message = format!(
                "Displacement-based profiles require EspressoFirmware >= {} (running {}). Update firmware before loading this profile.",
                esp::MIN_PISTON_POSITION_FIRMWARE,
                app.machine.firmware_running_label()
            );
            return error(400, json!({"status": "error", "error": message}));
        }
    }
    let sent = data.clone();
    let transmitted = blocking({
        let app = app.clone();
        move || {
            app.profiles
                .remember_last_profile(&crate::profiles::legacy_dummy_profile());
            app.machine.send_json_with_hash(&app, &sent)
        }
    })
    .await;
    if transmitted != Some(true) {
        return error(
            400,
            json!({"status": "error", "error": "failed to load profile to ESP32"}),
        );
    }
    let missing = ["name", "id"].into_iter().find(|k| data.get(*k).is_none());
    match missing {
        Some(key) => error(
            400,
            json!({"status": "error", "error": format!("failed to load profile '{key}'")}),
        ),
        None => Reply::base().json(json!({"name": data["name"], "id": data["id"]})),
    }
}

async fn get(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    tracing::info!("Request for profile {id}");
    let limited = if crate::limited_access::is_limited_access(&app.config) {
        app.simple_profile.get_by_id(&id)
    } else {
        None
    };
    match limited.or_else(|| app.profiles.get_profile(&id)) {
        Some(profile) if crate::config::python_truthy(&profile) => Reply::base().json(profile),
        _ => error(
            404,
            json!({"status": "error", "error": "profile not found", "id": id}),
        ),
    }
}

async fn delete(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    let change_id = req.header("X-Change-Id").map(str::to_string);
    tracing::info!("Deletion for profile {id}");
    let outcome = blocking({
        let app = app.clone();
        let id = id.clone();
        move || app.profiles.delete_profile(&id, change_id)
    })
    .await;
    match outcome {
        Some(Ok(Some(data))) => {
            tracing::info!("Deleted profile: {id}");
            Reply::base().json(data)
        }
        Some(Ok(None)) => error(
            404,
            json!({"status": "error", "error": "profile not found", "id": id}),
        ),
        _ => Reply::error(Kind::Base, 500, &req),
    }
}

async fn changes(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().dumps(Value::Array(app.profiles.changes()))
}

async fn last(app: Arc<App>, _req: Request) -> Reply {
    let Some(last) = app.profiles.last_profile() else {
        return Reply::base().status(204);
    };
    let mut reply = Reply::base();
    if let Some(load_time) = last.get("load_time").and_then(Value::as_f64) {
        reply.set_header(
            "Last-Modified",
            crate::http::http_date(crate::shots::local_time(load_time).with_timezone(&chrono::Utc)),
        );
    }
    reply.write_dumps(&last);
    reply
}

async fn selected(app: Arc<App>, _req: Request) -> Reply {
    let hover = app.profiles.hover();
    // `if not hover.get("id")`: any falsy id.
    if !crate::config::python_truthy(&hover.id) {
        return Reply::base().status(204);
    }
    Reply::base().dumps(hover.to_value())
}

async fn list_images(app: Arc<App>, _req: Request) -> Reply {
    let images: Vec<Value> = app
        .profiles
        .default_images()
        .into_iter()
        .map(Value::String)
        .collect();
    Reply::base().dumps(Value::Array(images))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_nan_like_parse_constant() {
        assert_eq!(
            parse_profile_body(br#"{"a": NaN}"#),
            Err("Invalid number NaN".into())
        );
        assert_eq!(
            parse_profile_body(br#"{"a": -Infinity}"#),
            Err("Invalid number -Infinity".into())
        );
        assert!(parse_profile_body(br#"{"a": "NaN"}"#).is_ok());
        assert_eq!(
            parse_profile_body(b""),
            Err("Expecting value: line 1 column 1 (char 0)".into())
        );
    }

    fn spring_lever_profile(points: Value) -> Value {
        json!({
            "name": "Commercial Twin-Spring",
            "id": "c8f20e10-91a4-4f88-a7b2-5019e7c30101",
            "author": "Meticulous",
            "author_id": "50e75a28-2b94-400a-bc6b-f4b9e6f3709a",
            "temperature": 92,
            "final_weight": 38,
            "display": {},
            "variables": [
                {"name": "Spring Stroke", "key": "stroke_end", "type": "piston_position", "value": 35}
            ],
            "stages": [
                {
                    "name": "Spring Stroke",
                    "key": "spring_1",
                    "type": "pressure",
                    "dynamics": {
                        "points": points,
                        "over": "piston_position",
                        "interpolation": "linear"
                    },
                    "exit_triggers": [
                        {"type": "time", "value": 65, "relative": true, "comparison": ">="}
                    ],
                    "limits": [
                        {"type": "pressure", "value": 11.0},
                        {"type": "flow", "value": 6.5}
                    ]
                }
            ]
        })
    }

    /// Regression prevented: streaming an `over: "piston_position"` profile to an
    /// older ESP32 firmware that does not implement displacement curves would let it
    /// misinterpret displacement points as time. Users must still be able to save
    /// the profile, while loading is refused with a user notification and zero UART
    /// writes until firmware >= `esp::MIN_PISTON_POSITION_FIRMWARE` is running.
    #[tokio::test]
    async fn displacement_profile_saves_before_fw_update_and_gates_load() {
        let (_dir, app) = crate::testing::app();
        std::fs::create_dir_all(&app.env.paths.profiles).expect("mkdir profiles");
        std::fs::create_dir_all(&app.env.paths.images).expect("mkdir images");
        let profile = spring_lever_profile(json!([[0, 9.0], ["$stroke_end", 3.6]]));
        let id = profile["id"].as_str().expect("id");

        // Older firmware running on ESP32 (`0.2.24` < `MIN_PISTON_POSITION_FIRMWARE`).
        app.machine.state.lock().firmware_running =
            esp::parse_version_string(Some("0.2.24-251-gd519a85"));

        // Saving succeeds even before firmware upgrade so profiles can sync/edit offline.
        let save_reply = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/save",
            profile.to_string(),
        )
        .await;
        assert_eq!(save_reply.status_code(), 200);

        // Loading by body and by id must both be refused with 400 and zero UART writes.
        let load_body = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/load",
            profile.to_string(),
        )
        .await;
        assert_eq!(load_body.status_code(), 400);
        let err_text = crate::testing::json(&load_body)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(err_text.contains(esp::MIN_PISTON_POSITION_FIRMWARE));
        assert!(app.machine.uart_writes.lock().is_empty());
        assert!(app.profiles.last_profile().is_none());

        let load_id = crate::testing::call(
            &app,
            http::Method::GET,
            &format!("/api/v1/profile/load/{id}"),
            "",
        )
        .await;
        assert_eq!(load_id.status_code(), 400);
        let load_id_err = crate::testing::json(&load_id)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(load_id_err.contains(esp::MIN_PISTON_POSITION_FIRMWARE));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Hyphenated pre-release (`0.2.24-rc1`) is rejected and error preserves full label.
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.2.24-rc1"));
        let load_rc = crate::testing::call(
            &app,
            http::Method::GET,
            &format!("/api/v1/profile/load/{id}"),
            "",
        )
        .await;
        assert_eq!(load_rc.status_code(), 400);
        let rc_err = crate::testing::json(&load_rc)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(rc_err.contains("0.2.24-rc1"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Legacy raw-upload route must ALSO reject pre-resolved numeric displacement
        // curves on `0.2.24-rc1` (specifically hitting the legacy firmware gate, not
        // raw-point parsing) as well as unsafe inverted numeric curves.
        app.config.set(
            crate::config::keys::USER,
            crate::config::keys::ALLOW_LEGACY_JSON,
            json!(true),
        );
        let numeric_legacy = spring_lever_profile(json!([[0, 9.0], [35, 3.6]]));
        let legacy_rc = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/legacy",
            numeric_legacy.to_string(),
        )
        .await;
        assert_eq!(legacy_rc.status_code(), 400);
        let legacy_rc_err = crate::testing::json(&legacy_rc)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(legacy_rc_err.contains(esp::MIN_PISTON_POSITION_FIRMWARE));
        assert!(legacy_rc_err.contains("0.2.24-rc1"));
        assert!(app.machine.uart_writes.lock().is_empty());

        let inverted_legacy = spring_lever_profile(json!([[40, 9.0], [5, 3.6]]));
        let legacy_inv = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/legacy",
            inverted_legacy.to_string(),
        )
        .await;
        assert_eq!(legacy_inv.status_code(), 400);
        let legacy_inv_err = crate::testing::json(&legacy_inv)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(legacy_inv_err.contains("strictly increasing"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Once firmware meets MIN_PISTON_POSITION_FIRMWARE, loading streams one
        // exact hashed upload frame to UART.
        app.machine.state.lock().firmware_running =
            esp::parse_version_string(Some("0.2.24-546-g8c7eded7"));
        let load_ok = crate::testing::call(
            &app,
            http::Method::GET,
            &format!("/api/v1/profile/load/{id}"),
            "",
        )
        .await;
        assert_eq!(load_ok.status_code(), 200);
        let writes = app.machine.uart_writes.lock().clone();
        assert_eq!(writes.len(), 1);
        let written = String::from_utf8_lossy(&writes[0]).to_string();
        assert!(written.starts_with("hash,"));
        assert!(written.contains("\x03json\n"));
        assert!(written.contains("\"over\": \"piston_position\""));
        assert!(written.contains("[35, 3.6]"));
    }

    /// Regression prevented: saving or loading an unsafe inverted displacement curve
    /// (`[[70, 9.0], [10, 3.0]]`) through the HTTP API must be rejected with 400
    /// `JSON validation error: ...` and never written to the ESP32.
    #[tokio::test]
    async fn save_and_load_reject_inverted_displacement_curve() {
        let (_dir, app) = crate::testing::app();
        std::fs::create_dir_all(&app.env.paths.profiles).expect("mkdir profiles");
        std::fs::create_dir_all(&app.env.paths.images).expect("mkdir images");
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.3.0"));
        let inverted = spring_lever_profile(json!([[70, 9.0], [10, 3.0]]));

        let save_reply = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/save",
            inverted.to_string(),
        )
        .await;
        assert_eq!(save_reply.status_code(), 400);
        let save_err = crate::testing::json(&save_reply)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(save_err.starts_with("JSON validation error:"));
        assert!(save_err.contains("strictly increasing"));

        let load_reply = crate::testing::call(
            &app,
            http::Method::POST,
            "/api/v1/profile/load",
            inverted.to_string(),
        )
        .await;
        assert_eq!(load_reply.status_code(), 400);
        let load_err = crate::testing::json(&load_reply)["error"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(load_err.contains("strictly increasing"));
        assert!(app.machine.uart_writes.lock().is_empty());
    }
}
