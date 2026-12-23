//! Unified `/api/v2/*` endpoints treating espresso and Pour Over profiles and
//! brew history symmetrically via `brew_type`.
//!
//! Legacy `/api/v1/*` routes remain untouched for backwards compatibility with
//! older companion apps and integrations.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::app::App;
use crate::http::{Kind, Reply, Request, Route};
use crate::profiles::ProfileError;
use crate::unified_profiles::{self, BrewType, UnifiedProfileError};

use super::history::py_int;
use super::local_only;

pub fn routes(emulated: bool) -> Vec<Route> {
    let m = "api.v2";
    let mut routes = vec![
        Route::new("/capabilities", Kind::Base, m, "CapabilitiesV2Handler").get(capabilities),
        Route::new(
            "/community/status",
            Kind::Base,
            m,
            "CommunityStatusV2Handler",
        )
        .prepare(local_only)
        .get(community_status),
        Route::new(
            "/community/enroll",
            Kind::Base,
            m,
            "CommunityEnrollV2Handler",
        )
        .prepare(local_only)
        .post(community_enroll),
        Route::new("/community/pause", Kind::Base, m, "CommunityPauseV2Handler")
            .prepare(local_only)
            .post(community_pause),
        Route::new(
            "/community/disconnect",
            Kind::Base,
            m,
            "CommunityDisconnectV2Handler",
        )
        .prepare(local_only)
        .post(community_disconnect),
        Route::new(
            "/community/sync-now",
            Kind::Base,
            m,
            "CommunitySyncNowV2Handler",
        )
        .post(community_sync_now),
        Route::new("/profiles", Kind::Base, m, "ProfilesV2Handler")
            .get(list_profiles)
            .post(save_profile_post),
        Route::new(
            "/profiles/([0-9a-fA-F-]+)",
            Kind::Base,
            m,
            "ProfileItemV2Handler",
        )
        .get(get_profile)
        .put(save_profile_put)
        .delete(delete_profile),
        Route::new(
            "/profiles/([0-9a-fA-F-]+)/image",
            Kind::Base,
            m,
            "ProfileImageV2Handler",
        )
        .get(get_profile_image),
        Route::new("/brews", Kind::Base, m, "BrewsV2Handler").get(list_brews),
        Route::new("/brews/([^/]+)/raw", Kind::Base, m, "BrewRawV2Handler").get(get_brew_raw),
        Route::new(
            "/pour-over/equipment",
            Kind::Base,
            m,
            "PourOverEquipmentV2Handler",
        )
        .get(pour_over_equipment),
        Route::new(
            "/pour-over/session",
            Kind::Base,
            m,
            "PourOverSessionV2Handler",
        )
        .get(pour_over_session_get)
        .put(pour_over_session_update),
        Route::new(
            "/pour-over/session/start",
            Kind::Base,
            m,
            "PourOverSessionStartV2Handler",
        )
        .post(pour_over_session_start),
        Route::new(
            "/pour-over/session/finish",
            Kind::Base,
            m,
            "PourOverSessionFinishV2Handler",
        )
        .post(pour_over_session_finish),
        Route::new(
            "/pour-over/session/abort",
            Kind::Base,
            m,
            "PourOverSessionAbortV2Handler",
        )
        .post(pour_over_session_abort),
    ];
    if emulated {
        routes.push(
            Route::new(
                "/community/test-busy",
                Kind::Base,
                m,
                "CommunityTestBusyV2Handler",
            )
            .prepare(local_only)
            .post(community_test_busy),
        );
        routes.push(
            Route::new(
                "/community/test-sleep",
                Kind::Base,
                m,
                "CommunityTestSleepV2Handler",
            )
            .prepare(local_only)
            .post(community_test_sleep),
        );
    }
    routes
}

fn error(status: u16, message: impl Into<String>) -> Reply {
    Reply::base()
        .status(status)
        .json(json!({"status": "error", "error": message.into()}))
}

fn parse_brew_type_filter(req: &Request) -> Result<Option<Vec<BrewType>>, Reply> {
    let Some(raw) = req.get_query_argument("brew_type") else {
        return Ok(None);
    };
    let mut types = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match BrewType::parse(part) {
            Some(bt) => {
                if !types.contains(&bt) {
                    types.push(bt);
                }
            }
            None => return Err(error(400, format!("Unsupported brew_type '{part}'"))),
        }
    }
    Ok(Some(types))
}

fn map_profile_error(err: UnifiedProfileError) -> Reply {
    match err {
        UnifiedProfileError::NotFound => error(404, "Profile not found"),
        UnifiedProfileError::PourOver(e) => crate::pour_over::error_reply(&e),
        UnifiedProfileError::Espresso(ProfileError::Validation(message)) => {
            error(400, format!("JSON validation error: {message}"))
        }
        UnifiedProfileError::Espresso(ProfileError::PistonPositionMinimum(message)) => {
            error(400, message)
        }
        UnifiedProfileError::Espresso(e) => Reply::base().status(400).json(json!({
            "status": "error",
            "error": "failed to save profile",
            "cause": e.to_string(),
        })),
    }
}

async fn capabilities(app: Arc<App>, _req: Request) -> Reply {
    let mut brew_types = vec!["espresso"];
    if app.pour_over.is_available() {
        brew_types.push("pour_over");
    }
    Reply::base().json(json!({
        "api_version": 2,
        "brew_types": brew_types,
        "profiles_v2": true,
        "brews_v2": true,
        "community_sync": true,
        "pour_over_session_v2": true,
    }))
}

async fn community_status(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().json(json!(app.community.status()))
}

async fn community_enroll(app: Arc<App>, req: Request) -> Reply {
    let serial = req
        .json()
        .ok()
        .and_then(|v| {
            v.get("machineSerial")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            app.config
                .get(
                    crate::config::keys::SYSTEM,
                    crate::config::keys::MACHINE_SERIAL_NUMBER,
                )
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let app_for_blocking = Arc::clone(&app);
    match tokio::task::spawn_blocking(move || {
        app_for_blocking
            .community
            .begin_enrollment(&app_for_blocking, serial)
    })
    .await
    {
        Ok(Ok(payload)) => Reply::base().json(payload),
        Ok(Err(err)) => error(500, err),
        Err(err) => error(500, format!("enroll task failed: {err}")),
    }
}

async fn community_pause(app: Arc<App>, req: Request) -> Reply {
    let paused = req
        .json()
        .ok()
        .and_then(|v| v.get("paused").and_then(Value::as_bool))
        .unwrap_or(false);
    let app_for_blocking = Arc::clone(&app);
    match tokio::task::spawn_blocking(move || {
        app_for_blocking
            .community
            .set_paused(&app_for_blocking, paused)
    })
    .await
    {
        Ok(Ok(status)) => Reply::base().json(json!(status)),
        Ok(Err(err)) => error(500, err),
        Err(err) => error(500, format!("pause task failed: {err}")),
    }
}

async fn community_disconnect(app: Arc<App>, _req: Request) -> Reply {
    match app.community.disconnect(&app).await {
        Ok(status) => Reply::base().json(json!(status)),
        Err(err) => error(500, err),
    }
}

async fn community_sync_now(app: Arc<App>, _req: Request) -> Reply {
    app.community.wake_now();
    Reply::base().json(json!({"status": "ok", "community": app.community.status()}))
}

async fn community_test_busy(app: Arc<App>, req: Request) -> Reply {
    if !app.emulated() {
        return error(404, "Not found");
    }
    let busy = req
        .json()
        .ok()
        .and_then(|v| v.get("busy").and_then(Value::as_bool))
        .unwrap_or(false);
    app.community.set_busy_override(busy);
    Reply::base().json(json!({"busy": busy}))
}

async fn community_test_sleep(app: Arc<App>, req: Request) -> Reply {
    if !app.emulated() {
        return error(404, "Not found");
    }
    let sleeping = req
        .json()
        .ok()
        .and_then(|v| v.get("sleeping").and_then(Value::as_bool))
        .unwrap_or(false);
    app.community.set_sleep_override(sleeping);
    Reply::base().json(json!({"sleeping": sleeping}))
}

async fn list_profiles(app: Arc<App>, req: Request) -> Reply {
    let filter = match parse_brew_type_filter(&req) {
        Ok(filter) => filter,
        Err(reply) => return reply,
    };
    let full = req.get_argument_or("full", "false").to_lowercase() == "true";
    let include_image = req.get_argument_or("include_image", "false").to_lowercase() == "true";
    match tokio::task::spawn_blocking(move || {
        unified_profiles::list_profiles(&app, filter.as_deref(), include_image)
            .into_iter()
            .map(|rec| rec.to_envelope(full))
            .collect::<Vec<_>>()
    })
    .await
    {
        Ok(profiles) => Reply::base().json(json!({"profiles": profiles})),
        Err(_) => Reply::error(Kind::Base, 500, &req),
    }
}

async fn get_profile(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    let include_image = req.get_argument_or("include_image", "true").to_lowercase() == "true";
    match tokio::task::spawn_blocking(move || {
        unified_profiles::get_profile(&app, &id, include_image)
    })
    .await
    {
        Ok(Ok(Some(record))) => Reply::base().json(record.to_envelope(true)),
        Ok(Ok(None)) => error(404, "Profile not found"),
        Ok(Err(err)) => map_profile_error(err),
        Err(_) => Reply::error(Kind::Base, 500, &req),
    }
}

async fn save_profile_common(app: Arc<App>, req: Request, forced_id: Option<String>) -> Reply {
    let change_id = req.header("X-Change-Id").map(str::to_string);
    if crate::pour_over::looks_like_pour_over(&req.body) {
        return crate::pour_over::error_reply(&profile::PourOverProfileError::TooLarge);
    }
    let mut data: Value = match super::profiles::parse_profile_body(&req.body) {
        Ok(value) => value,
        Err(err) => return error(400, format!("Invalid JSON: {err}")),
    };
    if let Some(id) = forced_id {
        let Some(map) = data.as_object_mut() else {
            return error(400, "Profile body must be a JSON object");
        };
        map.insert("id".into(), Value::String(id));
    }
    match tokio::task::spawn_blocking(move || unified_profiles::save_profile(&app, data, change_id))
        .await
    {
        Ok(Ok((record, cid))) => Reply::base().json(json!({
            "id": record.id,
            "brew_type": record.brew_type.as_str(),
            "name": record.name,
            "content_hash": record.content_hash,
            "change_id": cid,
            "profile": record.profile,
        })),
        Ok(Err(err)) => map_profile_error(err),
        Err(_) => Reply::error(Kind::Base, 500, &req),
    }
}

async fn save_profile_post(app: Arc<App>, req: Request) -> Reply {
    save_profile_common(app, req, None).await
}

async fn save_profile_put(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    save_profile_common(app, req, Some(id)).await
}

async fn delete_profile(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    let change_id = req.header("X-Change-Id").map(str::to_string);
    match tokio::task::spawn_blocking(move || {
        unified_profiles::delete_profile(&app, &id, change_id)
    })
    .await
    {
        Ok(Ok((record, cid))) => Reply::base().json(json!({
            "id": record.id,
            "brew_type": record.brew_type.as_str(),
            "change_id": cid,
            "profile": record.profile,
        })),
        Ok(Err(err)) => map_profile_error(err),
        Err(_) => Reply::error(Kind::Base, 500, &req),
    }
}

async fn get_profile_image(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    match tokio::task::spawn_blocking(move || unified_profiles::get_profile_image(&app, &id)).await
    {
        Ok(Ok(Some((bytes, content_type)))) => {
            let mut reply = Reply::base();
            reply.set_header("Content-Type", content_type);
            reply.set_header("Cache-Control", "private, max-age=300");
            reply.write_bytes(&bytes);
            reply
        }
        Ok(Ok(None)) => error(404, "Profile image not found"),
        Ok(Err(err)) => map_profile_error(err),
        Err(_) => Reply::error(Kind::Base, 500, &req),
    }
}

async fn list_brews(app: Arc<App>, req: Request) -> Reply {
    let filter = match parse_brew_type_filter(&req) {
        Ok(types) => types.map(|list| {
            list.into_iter()
                .map(|t| t.as_str().to_string())
                .collect::<Vec<_>>()
        }),
        Err(reply) => return reply,
    };
    let Some(limit) = py_int(&req.get_argument_or("limit", "50")) else {
        return error(400, "limit must be an integer");
    };
    let limit = limit.clamp(1, 200);
    let descending = req.get_query_argument("sort").as_deref() != Some("asc");
    let after = req.get_query_argument("after");
    match tokio::task::spawn_blocking(move || {
        app.history.db().and_then(|db| {
            db.list_unified_brews(filter.as_deref(), after.as_deref(), descending, limit + 1)
                .map_err(|e| e.to_string())
        })
    })
    .await
    {
        Ok(Ok(mut entries)) => {
            let has_more = entries.len() > limit as usize;
            entries.truncate(limit as usize);
            let next_cursor = if has_more {
                entries.last().map(|entry| entry.cursor.clone())
            } else {
                None
            };
            let brews: Vec<Value> = entries.iter().map(|entry| entry.to_json()).collect();
            Reply::base().json(json!({
                "brews": brews,
                "next_cursor": next_cursor,
            }))
        }
        _ => Reply::error(Kind::Base, 500, &req),
    }
}

async fn get_brew_raw(app: Arc<App>, req: Request) -> Reply {
    let id = req.arg(0).unwrap_or("").to_string();
    match tokio::task::spawn_blocking(move || {
        app.history
            .db()
            .and_then(|db| db.read_unified_brew_raw(&id).map_err(|e| e.to_string()))
    })
    .await
    {
        Ok(Ok(Some(raw))) => {
            let mut reply = Reply::base();
            reply.set_header("Content-Type", "application/json; charset=UTF-8");
            reply.set_header("X-Meticulous-Brew-Type", raw.entry.brew_type);
            reply.set_header("X-Meticulous-Brew-Cursor", raw.entry.cursor);
            reply.write_bytes(&raw.raw_json);
            reply
        }
        Ok(Ok(None)) => error(404, "Brew not found"),
        _ => Reply::error(Kind::Base, 500, &req),
    }
}

async fn pour_over_equipment(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().json(json!(app.pour_over_session.equipment()))
}

async fn pour_over_session_get(app: Arc<App>, _req: Request) -> Reply {
    Reply::base().json(json!(app.pour_over_session.snapshot()))
}

async fn pour_over_session_start(app: Arc<App>, req: Request) -> Reply {
    let body: crate::pour_over_session::StartSessionRequest = if req.body.is_empty() {
        serde_json::from_str("{}").expect("default start request")
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(parsed) => parsed,
            Err(err) => return error(400, format!("Invalid start payload: {err}")),
        }
    };
    match app.pour_over_session.start_session(&app, body) {
        Ok(state) => Reply::base().json(json!(state)),
        Err(msg) => error(400, msg),
    }
}

async fn pour_over_session_update(app: Arc<App>, req: Request) -> Reply {
    let body: crate::pour_over_session::UpdateSessionRequest =
        match serde_json::from_slice(&req.body) {
            Ok(parsed) => parsed,
            Err(err) => return error(400, format!("Invalid update payload: {err}")),
        };
    match app.pour_over_session.update_session(&app, body) {
        Ok(state) => Reply::base().json(json!(state)),
        Err(msg) => error(409, msg),
    }
}

async fn pour_over_session_finish(app: Arc<App>, _req: Request) -> Reply {
    match app.pour_over_session.finish_session_async(&app).await {
        Ok(state) => Reply::base().json(json!(state)),
        Err(msg) => error(409, msg),
    }
}

async fn pour_over_session_abort(app: Arc<App>, _req: Request) -> Reply {
    let state = app.pour_over_session.abort_session(&app);
    Reply::base().json(json!(state))
}
