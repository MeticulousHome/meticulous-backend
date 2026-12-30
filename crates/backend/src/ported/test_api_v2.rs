//! Route-table and Community sync contract tests for `/api/v2/*` and
//! `crate::community`.
//!
//! 1. **Customer/Dial regression prevented:** the Dial cannot pair, pause, or
//!    disconnect Community sync; a remote LAN caller bypasses local-only
//!    pairing endpoints; Pour Over or Espresso profiles lose `brew_type` or
//!    `X-Change-Id` echo protection; or Ed25519 signatures / persisted state
//!    break across restarts.
//! 2. **Expected-value source:** the `/api/v2/*` route definitions in
//!    `crates/backend/src/api/v2.rs`, `local_only` in `crates/backend/src/api/mod.rs`
//!    (`403`), and the `meticulous-dial` proxy contract (`qt/src/community.cpp`).
//! 3. **Bug caught:** any route registration drift, missing `local_only` guard,
//!    broken `brew_type` filter validation, or broken Ed25519/state round-trip
//!    that `/api/v1/*` ported tests do not exercise.

use http::Method;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::json;
use uuid::Uuid;

use crate::community::{crypto, state};
use crate::testing::{app, call, call_with_headers, json};

#[tokio::test]
async fn capabilities_advertises_unified_v2_and_community_sync() {
    let (_dir, app) = app();
    let reply = call(&app, Method::GET, "/api/v2/capabilities", "").await;
    assert_eq!(reply.status_code(), 200);
    let body = json(&reply);
    assert_eq!(body["api_version"], 2);
    assert_eq!(body["profiles_v2"], true);
    assert_eq!(body["brews_v2"], true);
    assert_eq!(body["community_sync"], true);
    let brew_types = body["brew_types"].as_array().expect("brew_types array");
    assert!(brew_types.iter().any(|v| v == "espresso"));
}

#[tokio::test]
async fn community_local_only_routes_reject_remote_x_real_ip_and_allow_loopback() {
    let (_dir, app) = app();

    // Non-loopback X-Real-IP must receive 403 from local_only.
    for (method, path, body) in [
        (Method::GET, "/api/v2/community/status", ""),
        (Method::POST, "/api/v2/community/enroll", "{}"),
        (
            Method::POST,
            "/api/v2/community/pause",
            r#"{"paused":true}"#,
        ),
        (Method::POST, "/api/v2/community/disconnect", "{}"),
    ] {
        let remote =
            call_with_headers(&app, method, path, body, &[("X-Real-IP", "192.168.1.50")]).await;
        assert_eq!(remote.status_code(), 403, "{path} must reject remote IP");
    }

    // Loopback status and enrollment succeed cleanly.
    let status = call(&app, Method::GET, "/api/v2/community/status", "").await;
    assert_eq!(status.status_code(), 200);
    assert_eq!(json(&status)["state"], "not_connected");
    assert_eq!(json(&status)["connected"], false);

    let enroll = call(
        &app,
        Method::POST,
        "/api/v2/community/enroll",
        r#"{"machineSerial":"TEST-0001"}"#,
    )
    .await;
    assert_eq!(enroll.status_code(), 200);
    let enroll_body = json(&enroll);
    assert!(
        enroll_body["qrUrl"]
            .as_str()
            .unwrap_or("")
            .contains("/connect?")
    );
    assert!(enroll_body["expiresAt"].as_i64().unwrap_or(0) > 0);

    let disconnect = call(&app, Method::POST, "/api/v2/community/disconnect", "{}").await;
    assert_eq!(disconnect.status_code(), 200);
    assert_eq!(json(&disconnect)["state"], "not_connected");
}

#[tokio::test]
async fn v2_profiles_and_brews_validate_brew_type_and_preserve_change_id() {
    let (_dir, app) = app();
    app.profiles.init(&app);
    app.pour_over.init();

    // Invalid brew_type query returns 400 on both profiles and brews.
    let bad_profiles = call(
        &app,
        Method::GET,
        "/api/v2/profiles?brew_type=aeropress",
        "",
    )
    .await;
    assert_eq!(bad_profiles.status_code(), 400);
    let bad_brews = call(&app, Method::GET, "/api/v2/brews?brew_type=aeropress", "").await;
    assert_eq!(bad_brews.status_code(), 400);

    // Valid empty brews listing returns 200 with array.
    let brews = call(
        &app,
        Method::GET,
        "/api/v2/brews?brew_type=espresso,pour_over",
        "",
    )
    .await;
    assert_eq!(brews.status_code(), 200);
    assert!(json(&brews)["brews"].is_array());

    // Save + get + delete a Pour Over profile through /api/v2/profiles with X-Change-Id.
    let pour_over_id = Uuid::new_v4().to_string();
    let payload = json!({
        "version": 1,
        "brew_type": "pour_over",
        "id": pour_over_id,
        "name": "V60 Test Recipe",
        "author": "Test",
        "author_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "display": {
            "accentColor": "#23383F",
            "shortDescription": "Test pour over recipe",
            "description": "Single pour test."
        },
        "recipe": {
            "coffee_dose_g": 15,
            "total_water_g": 225,
            "water_temperature_c": 92,
            "target_total_time_s": 135,
            "target_total_time_max_s": 180
        },
        "stages": [
            {
                "key": "pour-1",
                "name": "Bloom",
                "starts_at_s": 0,
                "pour": {
                    "water_g": 45,
                    "duration_s": 15,
                    "target_cumulative_water_g": 45,
                    "flow_rate_g_s": 3.0,
                    "pattern": "spiral_out"
                }
            },
            {
                "key": "pour-2",
                "name": "Main",
                "starts_at_s": 45,
                "pour": {
                    "water_g": 180,
                    "duration_s": 45,
                    "target_cumulative_water_g": 225,
                    "flow_rate_g_s": 4.0
                }
            }
        ]
    })
    .to_string();
    let saved = call_with_headers(
        &app,
        Method::PUT,
        &format!("/api/v2/profiles/{pour_over_id}"),
        payload,
        &[("X-Change-Id", "community-sync:test-delivery")],
    )
    .await;
    assert_eq!(saved.status_code(), 200);
    let saved_body = json(&saved);
    assert_eq!(saved_body["id"], pour_over_id);
    assert_eq!(saved_body["brew_type"], "pour_over");
    assert_eq!(saved_body["change_id"], "community-sync:test-delivery");

    let fetched = call(
        &app,
        Method::GET,
        &format!("/api/v2/profiles/{pour_over_id}"),
        "",
    )
    .await;
    assert_eq!(fetched.status_code(), 200);
    assert_eq!(json(&fetched)["brew_type"], "pour_over");

    let deleted = call_with_headers(
        &app,
        Method::DELETE,
        &format!("/api/v2/profiles/{pour_over_id}"),
        "",
        &[("X-Change-Id", "community-sync:test-delete")],
    )
    .await;
    assert_eq!(deleted.status_code(), 200);
    assert_eq!(json(&deleted)["change_id"], "community-sync:test-delete");
}

#[test]
fn community_crypto_ed25519_signatures_verify_and_idempotency_keys_are_deterministic() {
    let (seed_b64, pub_b64) = crypto::generate_keypair_strings().expect("keypair");
    let canonical = crypto::canonicalize_enrollment_exchange(
        "POST",
        crypto::PATH_EXCHANGE,
        Uuid::nil(),
        1_700_000_000,
        "nonce-123",
        Uuid::nil(),
        &crypto::sha256_hex(b"{}"),
    );
    let sig_b64 = crypto::sign_string(&seed_b64, &canonical).expect("sign");
    let pub_bytes = crypto::base64url_decode(&pub_b64).expect("pub bytes");
    let sig_bytes = crypto::base64url_decode(&sig_b64).expect("sig bytes");
    UnparsedPublicKey::new(&ED25519, &pub_bytes)
        .verify(canonical.as_bytes(), &sig_bytes)
        .expect("Ed25519 signature must verify");

    let install_id = Uuid::new_v4();
    let k1 = crypto::deterministic_profile_change_idempotency_key(install_id, "slot-1", "abc");
    let k2 = crypto::deterministic_profile_change_idempotency_key(install_id, "slot-1", "abc");
    let k3 = crypto::deterministic_profile_change_idempotency_key(install_id, "slot-1", "def");
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
}

#[test]
fn community_state_round_trips_and_factory_reset_clears_authorization() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = state::Storage::new(dir.path().join("community-upload"));
    let mut persistent = state::PersistentState::fresh().expect("fresh state");
    persistent.authorization_id = Some(Uuid::new_v4());
    persistent.paused = true;
    storage.save_state(&persistent).expect("save state");

    let loaded = storage.load_state().expect("load state");
    assert_eq!(loaded.installation_id, persistent.installation_id);
    assert_eq!(loaded.authorization_id, persistent.authorization_id);
    assert!(loaded.paused);

    storage.wipe_all().expect("wipe storage");
    let after_reset = storage.load_state().expect("reload after wipe");
    assert!(after_reset.authorization_id.is_none());
    assert!(!after_reset.paused);
}

#[test]
fn community_state_preserves_legacy_qt_dial_pairing_and_queue_on_upgrade() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("community-upload");
    std::fs::create_dir_all(&root).expect("create root");
    let (seed, public_key) = crypto::generate_keypair_strings().expect("keypair");
    let install_id = Uuid::new_v4();
    let auth_id = Uuid::new_v4();
    let key_id = Uuid::new_v4();
    let queued_id = Uuid::new_v4();

    // Verbatim legacy Qt Dial `state.json` shape (`qt/src/community/model.cpp`):
    // `id`, `historyKind`, `attemptCount`, `historyPath`, `bodyFile`, and
    // `enrollment` without `expiresAt`.
    let legacy_json = json!({
        "installationId": install_id.to_string(),
        "privateSeed": seed,
        "publicKey": public_key,
        "enrollment": {
            "challenge": "legacy-challenge",
            "issuedAt": 1700000000,
            "machineSerial": "TEST-0001"
        },
        "authorizationId": auth_id.to_string(),
        "keyId": key_id.to_string(),
        "keyVersion": 2,
        "paused": false,
        "historyBaselined": true,
        "historyCursor": "2026-10-01/08-00-00.shot.json",
        "pourOverHistoryBaselined": true,
        "pourOverHistoryCursor": "2026-10-01/09-00-00.pour-over.json",
        "queue": [
            {
                "id": queued_id.to_string(),
                "sourceShotId": "2026-10-02/07-30-00.pour-over.json",
                "historyPath": "2026-10-02/07-30-00.pour-over.json",
                "historyKind": "pour_over",
                "bodyFile": format!("{queued_id}.json"),
                "attemptCount": 3,
                "nextAttemptAt": 1700000123,
                "lastError": "network"
            }
        ],
        "lastSuccessAt": 1700000000,
        "lastError": null,
        "lastRetryAt": null
    });
    std::fs::write(
        root.join(state::STATE_FILE),
        serde_json::to_vec_pretty(&legacy_json).expect("serialize legacy state"),
    )
    .expect("write legacy state");
    let queue_dir = root.join(state::QUEUE_DIR);
    std::fs::create_dir_all(&queue_dir).expect("create queue dir");
    let legacy_body = br#"{"contractVersion":1,"shot":{"id":"legacy-po"}}"#;
    std::fs::write(queue_dir.join(format!("{queued_id}.json")), legacy_body)
        .expect("write legacy queue body");

    let storage = state::Storage::new(root);
    let loaded = storage
        .load_state()
        .expect("legacy state must load cleanly");
    assert_eq!(loaded.installation_id, install_id);
    assert_eq!(loaded.authorization_id, Some(auth_id));
    assert_eq!(loaded.key_id, Some(key_id));
    assert_eq!(loaded.key_version, Some(2));
    assert_eq!(
        loaded.enrollment.as_ref().map(|e| e.expires_at),
        Some(1700000000 + 900)
    );
    assert_eq!(loaded.queue.len(), 1);
    assert_eq!(loaded.queue[0].queue_id, queued_id);
    assert_eq!(loaded.queue[0].brew_type.as_deref(), Some("pour_over"));
    assert_eq!(loaded.queue[0].attempts, 3);
    assert_eq!(
        storage
            .read_queue_body(loaded.queue[0].queue_id)
            .expect("legacy queued body must be readable"),
        legacy_body
    );
}

/// Saves a 2-pour profile (15g -> 45g / 225g) and returns its id.
async fn save_two_pour_profile(app: &std::sync::Arc<crate::app::App>) -> String {
    let profile_id = Uuid::new_v4().to_string();
    let profile_payload = json!({
        "version": 1,
        "brew_type": "pour_over",
        "id": profile_id,
        "name": "Lance 2 Pour",
        "author": "Test",
        "author_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "display": {
            "accentColor": "#23383F",
            "shortDescription": "Two pour test",
            "description": "Two pour test."
        },
        "recipe": {
            "coffee_dose_g": 15,
            "total_water_g": 225,
            "water_temperature_c": 92,
            "target_total_time_s": 150,
            "target_total_time_max_s": 180
        },
        "stages": [
            {
                "key": "pour-1",
                "name": "Bloom",
                "starts_at_s": 0,
                "pour": {
                    "water_g": 45,
                    "duration_s": 15,
                    "target_cumulative_water_g": 45,
                    "flow_rate_g_s": 3.0,
                    "pattern": "spiral_out"
                }
            },
            {
                "key": "pour-2",
                "name": "Main",
                "starts_at_s": 45,
                "pour": {
                    "water_g": 180,
                    "duration_s": 45,
                    "target_cumulative_water_g": 225,
                    "flow_rate_g_s": 4.0,
                    "pattern": "center"
                }
            }
        ]
    })
    .to_string();
    let put = call(
        app,
        Method::PUT,
        &format!("/api/v2/profiles/{profile_id}"),
        profile_payload,
    )
    .await;
    assert_eq!(put.status_code(), 200);
    profile_id
}

#[tokio::test]
async fn pour_over_session_handles_zero_click_rig_dose_scaling_pouring_and_beverage_calc() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer, SyncedVessel};

    let (_dir, app) = app();
    app.profiles.init(&app);
    app.pour_over.init();

    // Seed synced Community brewer + vessel weights.
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "brewer-v60".into(),
                variant_id: Some("var-v60-02".into()),
                label: "Plastic V60 02".into(),
                weight_g: 93.0,
                wet_filter_offset_g: 5.0,
                effective_weight_g: 98.0,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: vec![SyncedVessel {
                id: "vessel-range".into(),
                name: "Range Server".into(),
                weight_g: 215.0,
                sample_count: 5,
                auto_learned: false,
            }],
            default_brewer_id: Some("brewer-v60".into()),
            updated_at: Some("2026-12-08T12:00:00Z".into()),
        });

    let profile_id = save_two_pour_profile(&app).await;

    // 1. Start profile session -> auto-selects V60 02 (98g) and waits for rig.
    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "profile", "profileId": profile_id }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);
    let s_json = json(&started);
    assert_eq!(s_json["stage"], "waiting_for_rig");
    assert_eq!(s_json["brewerWeightG"], 98.0);
    assert_eq!(s_json["targetWaterG"], 225.0);

    // 2. Twist dial to scale dose 15g -> 18g via PUT -> stops scale to 54g / 270g.
    let updated = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "doseG": 18.0 }).to_string(),
    )
    .await;
    assert_eq!(updated.status_code(), 200);
    let u_json = json(&updated);
    assert_eq!(u_json["doseG"], 18.0);
    assert_eq!(u_json["targetWaterG"], 270.0);
    assert_eq!(u_json["pourTargets"][0]["stopWeightG"], 54.0);
    assert_eq!(u_json["pourTargets"][1]["stopWeightG"], 270.0);

    // 3. Place empty cup + dripper (313g) -> stays cleanly in `waiting_for_rig`
    //    (NEVER blindly auto-tares an empty mug!).
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 313.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1800.0), 313.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting_for_rig");
    assert_eq!(app.pour_over_session.snapshot().weight_g, 313.0);

    // 3b. Press physical Tare button (`prepZero: true`) -> enters `weigh_coffee` at 0.0g,
    //     pour 18.0g of coffee beans -> live weight 18.0g, then Press Dial (`armReady: true`)
    //     captures atomic software baseline at 331.0g and enters `ready` at 0.0g water!
    let zeroed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "prepZero": true }).to_string(),
    )
    .await;
    assert_eq!(zeroed.status_code(), 200);
    assert_eq!(json(&zeroed)["stage"], "weigh_coffee");
    assert_eq!(json(&zeroed)["weightG"], 0.0);

    app.pour_over_session
        .tick_scale_frame(&app, Some(1900.0), 331.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().weight_g, 18.0);

    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);
    let ready = app.pour_over_session.snapshot();
    assert_eq!(ready.stage, "ready");
    assert_eq!(ready.weight_g, 0.0);
    assert_eq!(ready.dose_g, 18.0);
    assert_eq!(ready.server_weight_g, Some(215.0));
    assert_eq!(ready.vessel_name.as_deref(), Some("Range Server"));

    // 4. Simulate pour 1 (raw scale 331g -> 385g = 54g water) with atomic software baseline!
    app.pour_over_session
        .tick_scale_frame(&app, Some(2000.0), 331.0, 0.0);
    for step in 1..=54 {
        let t = 2000.0 + (step as f64) * 250.0;
        let w_raw = 331.0 + (step as f64);
        let f_real = if step < 54 { 4.0 } else { 0.0 };
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), w_raw, f_real);
    }
    let end_t = 2000.0 + 54.0 * 250.0;
    // Settle for > 950ms to end pour 1.
    app.pour_over_session
        .tick_scale_frame(&app, Some(end_t + 250.0), 385.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(end_t + 1400.0), 385.0, 0.0);
    let after_p1 = app.pour_over_session.snapshot();
    assert_eq!(after_p1.stage, "waiting");
    assert_eq!(after_p1.pours.len(), 1);
    assert_eq!(after_p1.pours[0].water_g, 54.0);
    assert_eq!(
        after_p1.active_target.as_ref().map(|t| t.number),
        Some(2),
        "Pour 1 reached 54g target so active target advances to Pour 2"
    );

    // 4b. Simulate a split pour on Pour 2 (only +40g -> 94g of 270g) and verify
    //     active_target stays locked on Pour 2 (never jumps past it prematurely!).
    for step in 1..=40 {
        let t = end_t + 2000.0 + (step as f64) * 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), 385.0 + (step as f64), 4.0);
    }
    let split_end_t = end_t + 2000.0 + 40.0 * 250.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(split_end_t + 250.0), 425.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(split_end_t + 1400.0), 425.0, 0.0);
    let after_split = app.pour_over_session.snapshot();
    assert_eq!(after_split.pours.len(), 2);
    assert_eq!(
        after_split.active_target.as_ref().map(|t| t.number),
        Some(2),
        "Split pour at 94g/270g must stay on Pour 2 instead of skipping ahead"
    );

    // 5. Simulate lifting ONLY the calibrated dripper + wet grounds off the server ->
    //    immediately computes live beverage yield (66g) + retained water (28g).
    //    Leaves 66g beverage in 215g server -> raw scale reads 281g (delta = -50g vs 331g baseline;
    //    66g = -50g + 116g setup weight).
    let mut brew_rx = app.brew_events.subscribe();
    app.pour_over_session
        .tick_scale_frame(&app, Some(split_end_t + 3000.0), 281.0, 0.0);
    let paused_snap = app.pour_over_session.snapshot();
    assert_eq!(paused_snap.stage, "paused");
    assert_eq!(paused_snap.beverage_g, Some(66.0));
    assert_eq!(paused_snap.retained_g, Some(28.0));

    // 5b. Holding steady for 2.0s AUTOMATICALLY finishes, saves, and triggers Community sync —
    //     zero Dial button press needed!
    app.pour_over_session
        .tick_scale_frame(&app, Some(split_end_t + 4000.0), 281.1, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "paused");
    app.pour_over_session
        .tick_scale_frame(&app, Some(split_end_t + 5100.0), 281.0, 0.0);
    let done = app.pour_over_session.snapshot();
    assert_eq!(done.stage, "result");
    assert_eq!(done.beverage_g, Some(66.0));
    assert_eq!(done.retained_g, Some(28.0));
    assert!(done.saved_file.is_some());
    let event = brew_rx
        .try_recv()
        .expect("auto-finish on dripper removal must emit BrewCompletedEvent");
    assert_eq!(event.brew_type, crate::unified_profiles::BrewType::PourOver);

    // Confirm `pour_over` Socket.IO event was emitted.
    let recorded = app.sio.take_recorded();
    assert!(recorded.iter().any(|(ev, _)| ev == "pour_over"));

    // Abort returns cleanly to idle.
    let aborted = call(&app, Method::POST, "/api/v2/pour-over/session/abort", "").await;
    assert_eq!(aborted.status_code(), 200);
    assert_eq!(json(&aborted)["active"], false);
}

#[tokio::test]
async fn apply_community_active_profile_emits_hover_without_deadlock_and_respects_busy() {
    let (_dir, app) = app();
    let profile_id = Uuid::new_v4().to_string();

    // Busy machine defers without deadlocking or advancing seq.
    app.community.set_busy_override(true);
    app.community.apply_community_active_profile(
        &app,
        &json!({
            "source": "community",
            "seq": 1,
            "machineProfileId": profile_id,
        }),
    );
    assert!(
        app.sio
            .take_recorded()
            .iter()
            .all(|(ev, _)| ev != "profileHover")
    );

    // Idle machine applies the same seq cleanly and emits `profileHover`.
    app.community.set_busy_override(false);
    app.community.apply_community_active_profile(
        &app,
        &json!({
            "source": "community",
            "seq": 1,
            "machineProfileId": profile_id,
        }),
    );
    let recorded = app.sio.take_recorded();
    assert!(recorded.iter().any(|(ev, val)| {
        ev == "profileHover"
            && val.get("id").and_then(serde_json::Value::as_str) == Some(profile_id.as_str())
            && val.get("from").and_then(serde_json::Value::as_str) == Some("app")
    }));
    assert_eq!(app.profiles.hover().id, profile_id);

    // Duplicate seq is ignored without emitting a second hover.
    app.community.apply_community_active_profile(
        &app,
        &json!({
            "source": "community",
            "seq": 1,
            "machineProfileId": profile_id,
        }),
    );
    assert!(
        app.sio
            .take_recorded()
            .iter()
            .all(|(ev, _)| ev != "profileHover")
    );
}

/// Regression test: finishing a Free Pour manually (without measured beverage yield)
/// must still pass `PourOverSession::validate` (`measurements.status == "skipped"`,
/// `completion == "dial_fallback"`), save to SQLite (`savedFile` populated), show up
/// as the latest pour-over in `/api/v1/history/pour-over/last` and `/api/v2/brews`,
/// emit `BrewCompletedEvent::PourOver`, and enqueue into the Community upload queue.
#[tokio::test]
async fn free_pour_manual_finish_persists_emits_brew_event_and_enqueues_community_sync() {
    let (_dir, app) = app();
    app.community.connect_for_test();
    let mut brew_rx = app.brew_events.subscribe();

    // Start a Free Pour session with no brewer weight calibrated.
    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // Place cup + dripper (300g), press Tare (`prepZero`), scoop 19.8g coffee, press Dial (`armReady`).
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 300.0, 0.0);
    let weighed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "prepZero": true }).to_string(),
    )
    .await;
    assert_eq!(weighed.status_code(), 200);
    assert_eq!(json(&weighed)["stage"], "weigh_coffee");

    app.pour_over_session
        .tick_scale_frame(&app, Some(2000.0), 319.8, 0.0);
    assert_eq!(app.pour_over_session.snapshot().weight_g, 19.8);
    assert_eq!(app.pour_over_session.snapshot().dose_g, 19.8);

    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);
    assert_eq!(json(&armed)["stage"], "ready");

    // Pour 240g of water cleanly and finish manually (still on scale -> unmeasured beverage yield).
    let mut t = 10_000.0;
    for i in 1..=25 {
        t += 250.0;
        let w = 319.8 + (i as f64) * 9.6;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), w, 6.0);
    }
    app.pour_over_session
        .tick_scale_frame(&app, Some(t + 1500.0), 559.8, 0.0);

    let finished = call(&app, Method::POST, "/api/v2/pour-over/session/finish", "").await;
    assert_eq!(finished.status_code(), 200);
    let done = app.pour_over_session.snapshot();
    assert_eq!(done.stage, "result");
    assert!(
        done.saved_file.is_some(),
        "Manual Free Pour finish must validate and save a .pour-over.json.zst file"
    );

    // 1. Latest pour-over history reflects this Free Pour (not a stale previous profile!).
    let last = call(&app, Method::GET, "/api/v1/history/pour-over/last", "").await;
    assert_eq!(last.status_code(), 200);
    assert_eq!(json(&last)["name"], "Free Pour");
    assert_eq!(json(&last)["id"], done.run_id.as_deref().unwrap());

    // 2. Unified /api/v2/brews lists the new Pour Over brew.
    let brews = call(&app, Method::GET, "/api/v2/brews?brew_type=pour_over", "").await;
    assert_eq!(brews.status_code(), 200);
    assert_eq!(
        json(&brews)["brews"][0]["id"],
        done.run_id.as_deref().unwrap()
    );

    // 3. BrewCompletedEvent::PourOver fired to wake the Community uploader immediately.
    let event = brew_rx
        .try_recv()
        .expect("finishing a Pour Over must emit BrewCompletedEvent");
    assert_eq!(event.brew_type, crate::unified_profiles::BrewType::PourOver);
    assert_eq!(event.id, done.run_id.as_deref().unwrap());

    // 4. Community uploader scans and enqueues the saved Pour Over brew for upload.
    app.community.enqueue_new_unified_brews(&app);
    let status = app.community.status();
    assert_eq!(
        status.pending_count, 1,
        "Completed Free Pour must enter Community upload queue"
    );
}

/// Regression test: lifting the brewer after a 1-second bump/weight spike in `ready`
/// must NEVER auto-finish as a bogus 0:01 "BREW COMPLETE" shot, and pressing Back
/// returns cleanly to Setup so the user can weigh coffee without getting stuck.
#[tokio::test]
async fn pour_over_short_bump_never_auto_finishes_as_one_second_brew() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer};

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "brewer-v60".into(),
                variant_id: None,
                label: "V60 02".into(),
                weight_g: 100.0,
                wet_filter_offset_g: 0.0,
                effective_weight_g: 100.0,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: Vec::new(),
            default_brewer_id: Some("brewer-v60".into()),
            updated_at: None,
        });

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 300.0, 0.0);
    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);

    // Simulate a brief accidental/aborted bloom pour (~24g over 3.2s -> triggers PourStart
    // with > AUTO_FINISH_MIN_WATER_G in < AUTO_FINISH_MIN_ELAPSED_MS), then lift the brewer.
    for step in 1..=16 {
        app.pour_over_session.tick_scale_frame(
            &app,
            Some(1000.0 + (step as f64) * 200.0),
            300.0 + (step as f64) * 1.5,
            7.5,
        );
    }
    // Lift brewer (~115g setup removed, leaving ~209g on scale -> signed_delta = -91g, plausible bev = 24g)
    // and hold steady for 5 full seconds: must NOT auto-finish because elapsed < 15s!
    app.pour_over_session
        .tick_scale_frame(&app, Some(4400.0), 209.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(7200.0), 209.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(9700.0), 209.0, 0.0);

    let snap = app.pour_over_session.snapshot();
    assert_eq!(snap.stage, "paused");
    assert_eq!(snap.beverage_g, None);
    assert_eq!(snap.saved_file, None);

    // Backing out from an accidental <15s pause returns cleanly to Setup (`waiting_for_rig`).
    let back = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "backToPrep": true }).to_string(),
    )
    .await;
    assert_eq!(back.status_code(), 200);
    assert_eq!(json(&back)["stage"], "waiting_for_rig");
}

#[tokio::test]
async fn pour_over_ignores_mid_brew_shake_swirl_and_pre_lift_grab() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer};

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "brewer-v60".into(),
                variant_id: None,
                label: "V60 02".into(),
                weight_g: 76.8,
                wet_filter_offset_g: 0.0,
                effective_weight_g: 76.8,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: Vec::new(),
            default_brewer_id: Some("brewer-v60".into()),
            updated_at: None,
        });

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.2 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // Place rig (server 96.9 + brewer 76.8 + dose 15.2 = 188.9g) and arm ready.
    let base = 188.9;
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), base, 0.0);
    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);

    // 1. Sudden mechanical bump (+60g in 200ms) while in `ready` must never start a brew.
    app.pour_over_session
        .tick_scale_frame(&app, Some(1200.0), base + 60.0, 20.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1400.0), base, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1900.0), base, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "ready");
    assert_eq!(app.pour_over_session.snapshot().water_poured_g, 0.0);

    // 2. Real Pour 1: 0 -> 100g over 20s (5 g/s).
    let mut t = 2000.0;
    for step in 1..=80 {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + (step as f64) * 1.25, 5.0);
    }
    // Settle to end Pour 1.
    for _ in 0..6 {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 100.0, 0.0);
    }
    let after_p1 = app.pour_over_session.snapshot();
    assert_eq!(after_p1.pours.len(), 1);
    assert_eq!(after_p1.water_poured_g, 100.0);

    // 3. Mid-brew dripper shake dip (-4.0g then back to 100.0g) + vigorous +160g swirl press
    //    with noisy ESP flow (45 g/s): must ignore shake, keep water at 100.0g, 0 flow, 1 pour.
    for (dw, esp_flow) in [
        (-4.0, 0.0),
        (-2.5, 18.0),
        (-1.0, 22.0),
        (0.0, 15.0),
        (160.0, 45.0),
        (55.0, 30.0),
        (0.0, 12.0),
        (0.0, 0.0),
        (0.0, 0.0),
        (0.0, 0.0),
    ] {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 100.0 + dw, esp_flow);
        let mid = app.pour_over_session.snapshot();
        assert_eq!(mid.water_poured_g, 100.0);
        assert!(
            mid.flow_gps <= 0.1,
            "shake must hold flow at 0, got {}",
            mid.flow_gps
        );
    }
    assert_eq!(app.pour_over_session.snapshot().pours.len(), 1);

    // 4. Real Pour 2 right after shake: 100 -> 150g over 10s.
    for step in 1..=40 {
        t += 250.0;
        app.pour_over_session.tick_scale_frame(
            &app,
            Some(t),
            base + 100.0 + (step as f64) * 1.25,
            5.0,
        );
    }
    for _ in 0..6 {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 150.0, 0.0);
    }
    let after_p2 = app.pour_over_session.snapshot();
    assert_eq!(after_p2.pours.len(), 2);
    assert_eq!(after_p2.water_poured_g, 150.0);

    // 5. Pre-lift hand grab (+15g, +80g, +135g) right before lifting dripper off server
    //    (leaving 120g beverage in 96.9g server = 216.9g raw):
    //    must NOT inflate water_poured_g (stays 150.0g) or retained_g (stays 30.0g)!
    for grab_g in [15.0, 80.0, 135.0] {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 150.0 + grab_g, 15.0);
    }
    // Lift dripper -> server + 120g beverage = 216.9g raw. Hold 2.5s to auto-finish.
    let lift_raw = 96.9 + 120.0;
    t += 250.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), lift_raw, 0.0);
    let paused = app.pour_over_session.snapshot();
    assert_eq!(paused.stage, "paused");
    assert_eq!(paused.water_poured_g, 150.0);
    assert_eq!(paused.beverage_g, Some(120.0));
    assert_eq!(paused.retained_g, Some(30.0));

    t += 1200.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), lift_raw, 0.0);
    t += 1200.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), lift_raw, 0.0);

    let done = app.pour_over_session.snapshot();
    assert_eq!(done.stage, "result");
    assert_eq!(done.pours.len(), 2);
    assert_eq!(done.water_poured_g, 150.0);
    assert_eq!(done.beverage_g, Some(120.0));
    assert_eq!(done.retained_g, Some(30.0));
}

#[tokio::test]
async fn pour_over_captures_bean_first_dose_and_auto_arms_on_rig_placement() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer, SyncedVessel};

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "brewer-v60".into(),
                variant_id: Some("variant-v60-01".into()),
                label: "Hario V60 01".into(),
                weight_g: 76.8,
                wet_filter_offset_g: 0.0,
                effective_weight_g: 76.8,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: vec![SyncedVessel {
                id: "vessel-1".into(),
                name: "Server".into(),
                weight_g: 96.9,
                sample_count: 3,
                auto_learned: true,
            }],
            default_brewer_id: Some("brewer-v60".into()),
            updated_at: None,
        });

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0, "brewerId": "variant-v60-01" }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // 1. Place a 45g dosing cup on the scale -> settles, then add 15.2g whole beans.
    //    Must NOT falsely auto-arm `ready` on a light dosing cup (60.2g < 96.8g).
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1700.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(2000.0), 60.2, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3000.0), 60.2, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(5000.0), 60.2, 0.0);
    let on_cup = app.pour_over_session.snapshot();
    assert_eq!(on_cup.stage, "waiting_for_rig");
    assert_eq!(on_cup.dose_g, 15.2);
    assert_eq!(on_cup.prep_auto_arm_progress, 0.0);

    // 2. Lift dosing cup to grind -> locks 15.2g instead of wiping it!
    app.pour_over_session
        .tick_scale_frame(&app, Some(5300.0), 0.0, 0.0);
    let lifted = app.pour_over_session.snapshot();
    assert_eq!(lifted.stage, "waiting_for_rig");
    assert!(lifted.prep_dose_captured);
    assert_eq!(lifted.prep_captured_dose_g, Some(15.2));
    assert_eq!(lifted.dose_g, 15.2);

    // 3. Place Server + Brewer + 15.2g grounds (188.9g) -> auto-arms Ready directly!
    app.pour_over_session
        .tick_scale_frame(&app, Some(15_000.0), 188.9, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(16_300.0), 188.9, 0.0);
    let ready = app.pour_over_session.snapshot();
    assert_eq!(ready.stage, "ready");
    assert_eq!(ready.weight_g, 0.0);
    assert_eq!(ready.dose_g, 15.2);
    assert_eq!(ready.server_weight_g, Some(96.9));

    // 4. Dumping 15.2g grounds after empty Server+Brewer auto-armed Ready must auto-tare
    //    back to Ready instead of counting grounds as Pour 1!
    let grounds_frames = [
        (20_000.0, 191.0, 4.0),
        (20_250.0, 194.0, 8.0),
        (20_500.0, 198.0, 10.0),
        (20_750.0, 201.5, 8.5),
        (21_000.0, 203.5, 4.0),
        (21_250.0, 204.1, 1.0),
        (21_500.0, 204.1, 0.0),
        (21_800.0, 204.1, 0.0),
        (22_100.0, 204.1, 0.0),
        (22_500.0, 204.1, 0.0),
    ];
    for (t, w, f) in grounds_frames {
        app.pour_over_session.tick_scale_frame(&app, Some(t), w, f);
    }
    let after_grounds = app.pour_over_session.snapshot();
    assert_eq!(after_grounds.stage, "ready");
    assert_eq!(after_grounds.weight_g, 0.0);
    assert_eq!(after_grounds.elapsed_ms, 0.0);
    assert!(after_grounds.pours.is_empty());
    assert_eq!(after_grounds.prep_grounds_auto_tared_g, Some(15.2));

    // 5. Fast single-shot 15g grounds dump (>35 g/s impulse) AND split/two-part dump
    //    (8.8g + 6.3g, matching real-world quick pour) must BOTH auto-tare cleanly
    //    back to Ready (0.0g, 0 pours) instead of recording a phantom 6.3g Pour 1!
    let _ = call(&app, Method::POST, "/api/v2/pour-over/session/abort", "").await;
    let started_fast = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0, "brewerId": "variant-v60-01" }).to_string(),
    )
    .await;
    assert_eq!(started_fast.status_code(), 200);
    // Weigh 15.0g beans in 45g dosing cup and lift -> locks prep_dose_captured = true
    app.pour_over_session
        .tick_scale_frame(&app, Some(30_000.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(30_700.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(31_000.0), 60.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(32_200.0), 60.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(32_500.0), 0.0, 0.0);
    assert!(app.pour_over_session.snapshot().prep_dose_captured);

    // Place empty Server + V60 01 (173.7g) -> arms Ready
    app.pour_over_session
        .tick_scale_frame(&app, Some(35_000.0), 173.7, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(36_300.0), 173.7, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "ready");

    // Fast two-part grounds dump: +8.8g impulse (182.5g) then +6.3g tail (188.8g) -> 15.1g total!
    for (t, w, f) in [
        (37_000.0, 182.5, 42.0),
        (37_250.0, 182.5, 0.0),
        (37_600.0, 182.5, 0.0),
        (38_000.0, 185.5, 12.0),
        (38_300.0, 188.8, 10.0),
        (38_600.0, 188.8, 0.0),
        (39_100.0, 188.8, 0.0),
        (40_200.0, 188.8, 0.0),
    ] {
        app.pour_over_session.tick_scale_frame(&app, Some(t), w, f);
    }
    let after_fast_grounds = app.pour_over_session.snapshot();
    assert_eq!(after_fast_grounds.stage, "ready");
    assert_eq!(after_fast_grounds.weight_g, 0.0);
    assert_eq!(after_fast_grounds.elapsed_ms, 0.0);
    assert!(after_fast_grounds.pours.is_empty());
    assert_eq!(after_fast_grounds.prep_grounds_auto_tared_g, Some(15.1));

    // Real 45g Bloom water starts Pour 1 cleanly at 0g!
    for i in 1..=20 {
        let t = 42_000.0 + i as f64 * 250.0;
        let w = 188.8 + i as f64 * 2.25;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), w, 9.0);
    }
    let bloom = app.pour_over_session.snapshot();
    assert_eq!(bloom.stage, "pouring");
    assert_eq!(bloom.active_pour_number, Some(1));
    assert!((bloom.weight_g - 45.0).abs() <= 1.0);
}

/// Scenario tests for unified Setup + Add Coffee auto-arm:
/// 1. Non-rinser: place Brewer + Server -> settles -> add 15.2g coffee -> 2s steady -> auto-arms `ready`.
/// 2. Rinser: place rig -> pour 100g rinse water -> lift & dump -> set wet rig down -> add 15g -> auto-arms `ready`.
/// 3. Known lightweight plastic brewer (48g) placed on top of server -> auto-re-zeros back to ADD COFFEE.
/// 4. Uncalibrated lightweight brewer (48g) -> flags `prepSuspiciousHardware = true` (never auto-arms); Tare resets cleanly.
/// 5. Two-scoop dosing (8g + 7g) -> 8g does not arm early; full 15g arms cleanly; Back from Ready does not re-bounce.
#[tokio::test]
async fn pour_over_unified_setup_handles_rinse_plastic_brewer_two_scoop_and_auto_arm() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer};

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "plastic-v60".into(),
                variant_id: None,
                label: "Plastic V60 02".into(),
                weight_g: 48.0,
                wet_filter_offset_g: 0.0,
                effective_weight_g: 48.0,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: Vec::new(),
            default_brewer_id: Some("plastic-v60".into()),
            updated_at: None,
        });

    // --- Scenarios 1, 2, 3 & 5 (known 48g plastic brewer) ---
    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // Place Server (215g) -> settles after 600ms -> prep_rig_settled = true, prep_coffee_g = 0.0
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 215.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1700.0), 215.0, 0.0);
    let settled = app.pour_over_session.snapshot();
    assert!(settled.prep_rig_settled);
    assert_eq!(settled.prep_coffee_g, Some(0.0));

    // Scenario 3: Place known 48g plastic V60 on top of server (263g) -> auto-re-zeros after 600ms!
    app.pour_over_session
        .tick_scale_frame(&app, Some(2000.0), 263.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(2700.0), 263.0, 0.0);
    let after_brewer = app.pour_over_session.snapshot();
    assert_eq!(after_brewer.stage, "waiting_for_rig");
    assert!(after_brewer.prep_rig_settled);
    assert_eq!(after_brewer.prep_coffee_g, Some(0.0));
    assert!(!after_brewer.prep_suspicious_hardware);

    // Scenario 2: Rinse paper with 100g water (363g) -> never arms! Then lift (0g) -> resets!
    app.pour_over_session
        .tick_scale_frame(&app, Some(3000.0), 363.0, 4.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3800.0), 363.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting_for_rig");
    app.pour_over_session
        .tick_scale_frame(&app, Some(4200.0), 0.0, 0.0);
    let lifted = app.pour_over_session.snapshot();
    assert!(!lifted.prep_rig_settled);
    assert_eq!(lifted.prep_coffee_g, None);
    assert_eq!(lifted.dose_g, 15.0);

    // Set rinsed wet Brewer + Server back down (270g) -> settles back to ADD COFFEE.
    app.pour_over_session
        .tick_scale_frame(&app, Some(5000.0), 270.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(5700.0), 270.0, 0.0);
    assert!(app.pour_over_session.snapshot().prep_rig_settled);
    assert_eq!(app.pour_over_session.snapshot().prep_coffee_g, Some(0.0));

    // Scenario 5: Two-scoop dosing -> first scoop 8g (< 75% of 15g) must NOT auto-arm even after 3s!
    app.pour_over_session
        .tick_scale_frame(&app, Some(6000.0), 278.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(9500.0), 278.0, 0.0);
    let scoop1 = app.pour_over_session.snapshot();
    assert_eq!(scoop1.stage, "waiting_for_rig");
    assert_eq!(scoop1.prep_coffee_g, Some(8.0));
    assert_eq!(scoop1.prep_auto_arm_progress, 0.0);

    // Second scoop brings coffee to 15.2g -> after 2.0s steady, auto-arms `ready` (`POUR WATER`)!
    app.pour_over_session
        .tick_scale_frame(&app, Some(10_000.0), 285.2, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(11_000.0), 285.2, 0.0);
    let midway = app.pour_over_session.snapshot();
    assert_eq!(midway.stage, "waiting_for_rig");
    assert!(midway.prep_auto_arm_progress >= 0.4);

    app.pour_over_session
        .tick_scale_frame(&app, Some(12_100.0), 285.2, 0.0);
    let armed = app.pour_over_session.snapshot();
    assert_eq!(armed.stage, "ready");
    assert_eq!(armed.dose_g, 15.2);
    assert_eq!(armed.weight_g, 0.0);

    // Backing out from Ready returns to Setup and must NOT immediately bounce back to Ready!
    let back = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "backToPrep": true }).to_string(),
    )
    .await;
    assert_eq!(back.status_code(), 200);
    app.pour_over_session
        .tick_scale_frame(&app, Some(15_000.0), 285.2, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting_for_rig");

    // --- Scenario 4: Uncalibrated lightweight plastic brewer (48g) flags amber prompt ---
    let _ = call(&app, Method::POST, "/api/v2/pour-over/session/abort", "").await;
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext::default());
    let started_uncal = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0, "brewerWeightG": 0.0 }).to_string(),
    )
    .await;
    assert_eq!(started_uncal.status_code(), 200);
    app.pour_over_session
        .tick_scale_frame(&app, Some(20_000.0), 215.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(20_700.0), 215.0, 0.0);
    // Add uncalibrated 48g plastic brewer -> must flag suspicious hardware and NEVER auto-arm!
    app.pour_over_session
        .tick_scale_frame(&app, Some(21_000.0), 263.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(24_500.0), 263.0, 0.0);
    let suspicious = app.pour_over_session.snapshot();
    assert_eq!(suspicious.stage, "waiting_for_rig");
    assert!(suspicious.prep_suspicious_hardware);
    assert_eq!(suspicious.prep_coffee_g, Some(48.0));
    assert_eq!(suspicious.dose_g, 15.0);

    // One tap on Tare (`prepZero: true`) zeroes it cleanly back to ADD COFFEE!
    let tared = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "prepZero": true }).to_string(),
    )
    .await;
    assert_eq!(tared.status_code(), 200);
    let after_tare = app.pour_over_session.snapshot();
    assert!(!after_tare.prep_suspicious_hardware);
    assert_eq!(after_tare.prep_coffee_g, Some(0.0));
}

/// Regression tests for shake-to-level in Ready, sustained lift reset, whole-mug 15s auto-save,
/// and 5-minute untouched Setup auto-abort (OLED burn-in protection).
#[tokio::test]
async fn pour_over_handles_shake_to_level_ready_lift_mug_autosave_and_idle_timeout() {
    let (_dir, app) = app();

    // 1. Start Free Pour, settle rig, arm Ready (`START BREW`).
    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 300.0, 0.0);
    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);

    // 2. Quick 1-second shake-to-level lift in Ready -> stays cleanly in Ready with 0g & no phantom pour!
    app.pour_over_session
        .tick_scale_frame(&app, Some(2000.0), 150.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3000.0), 300.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3500.0), 300.0, 0.0);
    let after_shake = app.pour_over_session.snapshot();
    assert_eq!(after_shake.stage, "ready");
    assert_eq!(after_shake.weight_g, 0.0);

    // 3. Sustained lift (>= 2.5s) in Ready -> drops cleanly back to Setup (`waiting_for_rig`).
    app.pour_over_session
        .tick_scale_frame(&app, Some(4000.0), 0.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(6600.0), 0.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting_for_rig");

    // 4. Whole-mug lift auto-save after a real brew (>= 45s, >= 40g poured, scale empty 15s).
    app.pour_over_session
        .tick_scale_frame(&app, Some(7000.0), 300.0, 0.0);
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(10_000.0), 300.0, 0.0);
    for step in 1..=60 {
        let t = 10_000.0 + (step as f64) * 800.0; // 48s total
        let w = 300.0 + (step as f64) * 3.0; // 180g water
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), w, 3.75);
    }
    // Lift entire mug off scale (0g) -> enters paused with countdown, auto-saves after 15s: a free
    // pour has no recipe to tell that the water is all in.
    app.pour_over_session
        .tick_scale_frame(&app, Some(60_000.0), 0.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(61_500.0), 0.0, 0.0);
    let paused = app.pour_over_session.snapshot();
    assert_eq!(paused.stage, "paused");
    assert!(paused.pause_auto_save_sec.is_some());

    app.pour_over_session
        .tick_scale_frame(&app, Some(74_900.0), 0.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "paused");

    app.pour_over_session
        .tick_scale_frame(&app, Some(75_000.0), 0.0, 0.0);
    let auto_saved = app.pour_over_session.snapshot();
    assert_eq!(auto_saved.stage, "result");
    assert!(auto_saved.saved_file.is_some());

    // 5. Untouched Setup for 5 minutes auto-aborts back to `idle` so OLED sleeps normally.
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(100_000.0), 0.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting_for_rig");
    app.pour_over_session
        .tick_scale_frame(&app, Some(401_000.0), 0.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "idle");
    assert!(!app.pour_over_session.snapshot().active);
}

/// 1. Regression prevented: taking everything off the scale between two pours, for example to
///    swirl it in the hand, ends the brew and saves it with half its water.
/// 2. Expected values: `AUTO_FINISH_EMPTY_SCALE_MS` (15 s) while the recipe has pours left and
///    `AUTO_FINISH_EMPTY_SCALE_RECIPE_POURED_MS` (3 s) after the last, in `pour_over_session.rs`.
/// 3. Bug caught: one wait for both cases. With 3 s the swirl ends the brew; with 15 s the
///    finished brew is still `paused` at the end.
#[tokio::test]
async fn an_empty_scale_ends_a_brew_quickly_only_once_the_recipe_is_poured() {
    let (_dir, app) = app();
    app.pour_over.init();
    let profile_id = save_two_pour_profile(&app).await;
    let scale = |t_ms: f64, weight_g: f64, flow: f64| {
        app.pour_over_session
            .tick_scale_frame(&app, Some(t_ms), weight_g, flow);
        app.pour_over_session.snapshot()
    };
    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "profile", "profileId": profile_id }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);
    scale(1_000.0, 300.0, 0.0);
    let armed = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);
    scale(2_000.0, 300.0, 0.0);

    // First pour: 45 g in 15 s, then the bloom.
    for step in 1..=60 {
        let step = f64::from(step);
        scale(2_000.0 + step * 250.0, 300.0 + step * 0.75, 3.0);
    }
    for t in [18_000.0, 19_000.0, 20_000.0, 60_000.0] {
        scale(t, 345.0, 0.0);
    }
    let bloom = app.pour_over_session.snapshot();
    assert_eq!(
        (bloom.stage.as_str(), bloom.water_poured_g),
        ("waiting", 45.0)
    );

    // Everything off the scale for 14 s, and back: the brew goes on.
    let lifted = scale(61_000.0, 0.0, 0.0);
    assert_eq!(lifted.stage, "paused");
    assert_eq!(lifted.pause_auto_save_sec, Some(15));
    assert_eq!(scale(65_000.0, 0.0, 0.0).stage, "paused");
    assert_eq!(scale(75_000.0, 0.0, 0.0).stage, "paused");
    for t in [75_500.0, 76_000.0, 76_500.0, 77_000.0] {
        scale(t, 345.0, 0.0);
    }
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting");

    // Second and last pour: 180 g in 45 s.
    for step in 1..=180 {
        let step = f64::from(step);
        scale(77_000.0 + step * 250.0, 345.0 + step, 4.0);
    }
    for t in [123_000.0, 124_000.0, 125_000.0] {
        scale(t, 525.0, 0.0);
    }
    assert_eq!(app.pour_over_session.snapshot().stage, "drawdown");

    // The cup is taken away: saved after 3 s.
    let lifted = scale(150_000.0, 0.0, 0.0);
    assert_eq!(lifted.stage, "paused");
    assert_eq!(lifted.pause_auto_save_sec, Some(3));
    assert_eq!(scale(152_900.0, 0.0, 0.0).stage, "paused");
    let done = scale(153_000.0, 0.0, 0.0);
    assert_eq!(done.stage, "result");
    assert_eq!(done.water_poured_g, 225.0);
    assert!(done.saved_file.is_some());
}

/// Starts a Free Pour on a 300 g rig and pours 180 g of water by t = 58 s, then lets the
/// pour settle: the brew is in `waiting` at t = 60 s.
async fn brew_waiting_after_a_pour(app: &std::sync::Arc<crate::app::App>) {
    let started = call(
        app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);
    app.pour_over_session
        .tick_scale_frame(app, Some(7_000.0), 300.0, 0.0);
    let armed = call(
        app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(armed.status_code(), 200);
    app.pour_over_session
        .tick_scale_frame(app, Some(10_000.0), 300.0, 0.0);
    for step in 1..=60 {
        let t = 10_000.0 + f64::from(step) * 800.0;
        let w = 300.0 + f64::from(step) * 3.0;
        app.pour_over_session
            .tick_scale_frame(app, Some(t), w, 3.75);
    }
    app.pour_over_session
        .tick_scale_frame(app, Some(59_000.0), 480.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(app, Some(60_000.0), 480.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting");
    // The frame that sees the new stage starts the idle clock.
    app.pour_over_session
        .tick_scale_frame(app, Some(60_100.0), 480.0, 0.0);
}

/// 1. Regression prevented: a brew left on the scale in `waiting` never ends, so the Dial's
///    screen stays on for good and no client can start another one (`"A Pour Over brew is
///    already in progress"`).
/// 2. Expected values: `ABANDONED_BREW_TIMEOUT_MS` (10 min) and `IDLE_ACTIVITY_DELTA_G` (1.5 g)
///    in `pour_over_session.rs`.
/// 3. Bug caught: without the rule the stage is still `waiting` after 10 minutes. No other test
///    leaves a started brew untouched.
#[tokio::test]
async fn an_abandoned_brew_is_finished_and_saved_after_ten_minutes() {
    let (_dir, app) = app();
    brew_waiting_after_a_pour(&app).await;
    let started_at = 60_100.0;

    // Load-cell drift under 1.5 g is not someone at the machine.
    app.pour_over_session
        .tick_scale_frame(&app, Some(started_at + 300_000.0), 481.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(started_at + 599_000.0), 480.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting");

    app.pour_over_session
        .tick_scale_frame(&app, Some(started_at + 600_000.0), 480.0, 0.0);
    let done = app.pour_over_session.snapshot();
    assert_eq!(done.stage, "result");
    assert!(
        done.saved_file.is_some(),
        "the brew must be saved, not lost"
    );
    let last = call(&app, Method::GET, "/api/v1/history/pour-over/last", "").await;
    assert_eq!(json(&last)["id"], done.run_id.as_deref().unwrap());

    let next = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(next.status_code(), 200);
}

/// 1. Regression prevented: a slow brewer loses the brew while still using the machine,
///    because the ten minutes count from the last pour instead of the last sign of life.
/// 2. Expected values: `ABANDONED_BREW_TIMEOUT_MS` and `IDLE_ACTIVITY_DELTA_G` in
///    `pour_over_session.rs`; the UART button line (`Event,<name>`) the firmware sends.
/// 3. Bug caught: dropping any of the three signals (weight, the machine's knob and buttons, a
///    client's update) ends the brew in this test.
#[tokio::test]
async fn weight_the_knob_and_a_client_each_keep_a_brew_open() {
    let (_dir, app) = app();
    brew_waiting_after_a_pour(&app).await;
    let mut now = 60_100.0;
    // One sign of life every nine minutes, each checked nine minutes later, before the next.
    let mut nine_minutes_later = |weight_g: f64| {
        now += 540_000.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(now), weight_g, 0.0);
        app.pour_over_session.snapshot().stage
    };

    // The scale moves 2 g.
    assert_eq!(nine_minutes_later(482.0), "waiting");
    assert_eq!(nine_minutes_later(482.0), "waiting", "after the weight");

    // The knob turns.
    crate::machine::handle_line_for_test(&app, "Event,CW");
    assert_eq!(nine_minutes_later(482.0), "waiting");
    assert_eq!(nine_minutes_later(482.0), "waiting", "after the knob");

    // The app changes the session.
    let updated = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "temperatureC": 90.0 }).to_string(),
    )
    .await;
    assert_eq!(updated.status_code(), 200);
    assert_eq!(nine_minutes_later(482.0), "waiting");
    assert_eq!(nine_minutes_later(482.0), "waiting", "after the app");

    // Then nobody does anything.
    assert_eq!(nine_minutes_later(482.0), "result");
}

/// Regression caught by the `pour-over-brew` Dial journey on real `fika-sil` firmware:
/// 1. Regression without it: after finishing a pour at high status frame rates (50–100 Hz),
///    tiny ±0.03 g load-cell quantization jitter amplified by `1 / 0.01s` keeps `PourDetector`
///    trapped in `pouring` (`POUR 1`) indefinitely instead of transitioning to `waiting` /
///    `PRESS DIAL TO FINISH`.
/// 2. Expected values: `STOP_HOLD_MS` (950 ms) in `pour_over_session.rs` and the 250 g pour
///    in `test_dial_modes.py`.
/// 3. Bug caught: fails immediately if `PourDetector` evaluates 10–20 ms raw frames without
///    windowing or resets `stop_candidate` on sub-0.05 g scale jitter.
#[tokio::test]
async fn high_rate_scale_jitter_does_not_trap_pour_detector_in_pouring() {
    let (_dir, app) = app();
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(1000.0), 415.0, 0.0);
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;

    // Pour 250g at 10 g/s with 100 Hz (10 ms) frames, matching SIL_SPEED=5 firmware cadence.
    let mut t = 2000.0;
    for step in 1..=2500 {
        t += 10.0;
        let w = 415.0 + (step as f64) * 0.1;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), w, 10.0);
    }
    assert_eq!(app.pour_over_session.snapshot().stage, "pouring");

    // Hold steady at +250g with ±0.03 g 100 Hz ADC jitter and 0.2 g/s residual filtered flow.
    // Even a single +0.02 g jump over 10 ms would be 2.0 g/s without windowing!
    let jitter = [0.0, 0.02, -0.02, 0.03, -0.01, 0.01, -0.03, 0.02];
    for step in 1..=200 {
        t += 10.0;
        let noise = jitter[step % jitter.len()];
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), 665.0 + noise, 0.2);
    }

    let snap = app.pour_over_session.snapshot();
    assert_eq!(
        snap.stage, "waiting",
        "PourDetector must settle into waiting within 2s despite 100 Hz ±0.03g scale jitter"
    );
    assert_eq!(snap.pours.len(), 1);
    assert!((snap.water_poured_g - 250.0).abs() < 0.5);
}

/// 1. Regression prevented: after Pour 1 (bloom), flipping an immersion switch lever or
///    briefly lifting/swirling the dripper and immediately pouring Pour 2 (including >100 g
///    without holding still for 500 ms first) previously trapped the session in `paused`
///    indefinitely and dropped Pour 2 completely.
/// 2. Expected values: `pour_over_session.rs` `LIFT_RETURN_MATCH_TOLERANCE_G` and
///    `SmoothRiseTracker` resuming directly into `pouring` / `waiting` with all poured water
///    preserved (`230.0 g`, 2 pours).
/// 3. Bug caught: fails before this fix because `last_valid_load_raw_g` latched onto the
///    pre-dip lever press (`76.3 g`), `finalize_active_pour` committed a phantom spike pour,
///    and `paused` refused to resume both during active pouring and past `+100 g`.
#[tokio::test]
async fn pour_over_resumes_after_switch_lever_dip_and_immediate_large_second_pour() {
    use crate::pour_over_session::{PourOverEquipmentContext, SyncedBrewer};

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![SyncedBrewer {
                id: "brewer-switch".into(),
                variant_id: None,
                label: "Hario Switch".into(),
                weight_g: 335.8,
                wet_filter_offset_g: 0.0,
                effective_weight_g: 335.8,
                is_default: true,
                weight_source: "measured".into(),
                is_estimate: false,
                weight_clusters: Vec::new(),
            }],
            vessels: Vec::new(),
            default_brewer_id: Some("brewer-switch".into()),
            updated_at: None,
        });

    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    let base = 35.9 + 335.8 + 15.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(500.0), base, 0.0);
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;

    // Pour 1 (bloom): 0 -> 61.5g over 7.5s, then settle into `waiting`.
    let mut t = 1000.0;
    for step in 1..=30 {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + (step as f64) * 2.05, 8.2);
    }
    for _ in 0..8 {
        t += 250.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 61.5, 0.0);
    }
    assert_eq!(app.pour_over_session.snapshot().stage, "waiting");
    assert_eq!(app.pour_over_session.snapshot().pours.len(), 1);

    // Switch lever flip: press down (+14.8g over 800ms) then pull up (-27g below bloom -> paused),
    // return to 61.5g for just 400ms (shorter than 500ms settle!) and immediately pour 168.5g.
    for w in [67.5, 68.2, 69.1, 76.3, 60.9, 52.1, 43.5, 34.4, 59.8, 61.5] {
        t += 200.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + w, 0.0);
    }
    // Immediate Pour 2 at 50 Hz cadence (20ms frames): 61.5g -> 230.0g (+168.5g, > old 100g cap).
    let steps = 1123;
    for step in 1..=steps {
        t += 20.0;
        let w = 61.5 + 168.5 * (step as f64 / steps as f64);
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + w, 7.5);
    }
    assert_eq!(
        app.pour_over_session.snapshot().stage,
        "pouring",
        "immediate Pour 2 after a lever flip/lift must resume directly into pouring"
    );

    // Settle to end Pour 2.
    for _ in 0..10 {
        t += 200.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 230.0, 0.0);
    }
    let snap = app.pour_over_session.snapshot();
    assert_eq!(snap.stage, "waiting");
    assert_eq!(
        snap.pours.len(),
        2,
        "must record Pour 1 and Pour 2 without a phantom lever-press pour: {:?}",
        snap.pours
    );
    assert!(
        (snap.water_poured_g - 230.0).abs() <= 1.0,
        "expected ~230.0g total water, got {}",
        snap.water_poured_g
    );
}

/// 1. Regression prevented: (a) a fast initial bloom splash in `ready` that settles past 30 g
///    was misclassified as placing a brewer and auto-tared away, erasing Pour 1; (b) a brief
///    mid-pour kettle bump froze live weight & flow inside `disturbance_active` for the rest
///    of the pour because `resumed_pouring` divided total cumulative jump by 0.1 s.
/// 2. Expected values: `PREP_READY_HARDWARE_MAX_SETTLE_S` (2.5 s) and `SmoothRiseTracker`
///    local rise rate (`START_FLOW_GPS..=SHAKE_RESUME_RISE_MAX_GPS`) in `pour_over_session.rs`.
/// 3. Bug caught: fails before this fix because the 55.8 g bloom is zeroed to 0.0 g and the
///    mid-pour bump freezes live weight until the pour completely stops.
#[tokio::test]
async fn pour_over_recovers_from_mid_pour_bump_and_never_tares_fast_bloom() {
    let (_dir, app) = app();
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0, "brewerWeightG": 76.8 }).to_string(),
    )
    .await;
    let base = 96.9 + 76.8 + 15.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(500.0), base, 0.0);
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;

    // 1. Fast initial bloom splash (0 -> 30.6g jump into disturbance) followed by smooth
    //    pouring to 55.8g over 4.0s: must recover into Pour 1 rather than auto-taring it.
    let mut t = 1000.0;
    for step in 0..=20 {
        t += 200.0;
        let w = 30.6 + (55.8 - 30.6) * (step as f64 / 20.0);
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + w, 6.0);
    }
    for _ in 0..8 {
        t += 200.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + 55.8, 0.0);
    }
    let after_bloom = app.pour_over_session.snapshot();
    assert_eq!(after_bloom.stage, "waiting");
    assert_eq!(after_bloom.pours.len(), 1);
    assert!(
        (after_bloom.water_poured_g - 55.8).abs() <= 0.5,
        "fast bloom must not be auto-tared as hardware, got {}g",
        after_bloom.water_poured_g
    );

    // 2. Pour 2 (55.8g -> 155.8g) with a +23g mid-pour kettle bump at 80g followed by
    //    continued 4 g/s pouring: live weight must recover within ~1s while still pouring.
    for step in 1..=24 {
        t += 200.0;
        let w = 55.8 + (step as f64) * 1.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + w, 5.0);
    }
    // Mid-pour bump (+23g impulse -> enters disturbance), then smooth 4 g/s pouring from 103g.
    t += 200.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), base + 103.0, 25.0);
    for step in 1..=25 {
        t += 200.0;
        let w = 103.0 + (step as f64) * 0.8;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), base + w, 4.0);
    }
    let mid_pour = app.pour_over_session.snapshot();
    assert_eq!(mid_pour.stage, "pouring");
    assert!(
        mid_pour.weight_g >= 120.0,
        "live weight must unfreeze while Pour 2 continues after a bump, got {}g",
        mid_pour.weight_g
    );
    assert!(
        mid_pour.flow_gps >= 2.0,
        "live flow must recover while pouring continues, got {} g/s",
        mid_pour.flow_gps
    );
}

#[tokio::test]
async fn pour_over_autodetects_brewer_material_clusters_and_rezeros_ready() {
    use crate::pour_over_session::{
        PourOverEquipmentContext, SyncedBrewer, SyncedBrewerWeightCluster, SyncedVessel,
    };

    let (_dir, app) = app();
    app.pour_over_session
        .update_equipment(PourOverEquipmentContext {
            brewers: vec![
                SyncedBrewer {
                    id: "b-v60".into(),
                    variant_id: Some("var-v60-02".into()),
                    label: "Hario V60 02".into(),
                    weight_g: 113.0,
                    wet_filter_offset_g: 0.0,
                    effective_weight_g: 113.0,
                    is_default: true,
                    weight_source: "measured".into(),
                    is_estimate: false,
                    weight_clusters: vec![
                        SyncedBrewerWeightCluster {
                            weight_g: 113.0,
                            min_g: 91.0,
                            max_g: 135.0,
                            sample_count: 15,
                            user_count: 6,
                        },
                        SyncedBrewerWeightCluster {
                            weight_g: 382.0,
                            min_g: 378.0,
                            max_g: 395.0,
                            sample_count: 18,
                            user_count: 5,
                        },
                    ],
                },
                SyncedBrewer {
                    id: "b-origami".into(),
                    variant_id: Some("var-origami".into()),
                    label: "Origami Ceramic".into(),
                    weight_g: 307.0,
                    wet_filter_offset_g: 0.0,
                    effective_weight_g: 307.0,
                    is_default: false,
                    weight_source: "measured".into(),
                    is_estimate: false,
                    weight_clusters: Vec::new(),
                },
            ],
            vessels: vec![
                SyncedVessel {
                    id: "v-server".into(),
                    name: "Server".into(),
                    weight_g: 157.0,
                    sample_count: 5,
                    auto_learned: true,
                },
                SyncedVessel {
                    id: "v-mug".into(),
                    name: "Big Mug".into(),
                    weight_g: 327.0,
                    sample_count: 5,
                    auto_learned: true,
                },
            ],
            default_brewer_id: Some("b-v60".into()),
            updated_at: None,
        });

    // 1. Sequential saved brewer switch: Mug (327g) -> Origami (+307g -> 634g)
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_000.0), 327.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_700.0), 327.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(2_500.0), 634.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3_200.0), 634.0, 0.0);
    let detected = app.pour_over_session.snapshot();
    assert_eq!(detected.brewer_id.as_deref(), Some("b-origami"));
    assert_eq!(detected.brewer_weight_g, 307.0);
    assert_eq!(
        detected.prep_detected_brewer_source.as_deref(),
        Some("saved")
    );

    // 2. Community cluster switch: Cup (200g) -> Ceramic V60 (+384g -> 584g)
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0, "brewerId": "b-v60" }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(10_000.0), 200.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(10_700.0), 200.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(11_500.0), 584.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(12_200.0), 584.0, 0.0);
    let comm = app.pour_over_session.snapshot();
    assert_eq!(comm.brewer_label.as_deref(), Some("Hario V60 02"));
    assert_eq!(comm.brewer_weight_g, 384.0);
    assert_eq!(
        comm.prep_detected_brewer_source.as_deref(),
        Some("community")
    );

    // 3. Unique (Vessel + Brewer) pair match (634g = 327 + 307)
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 15.0 }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(20_000.0), 634.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(20_700.0), 634.0, 0.0);
    let pair = app.pour_over_session.snapshot();
    assert_eq!(pair.brewer_id.as_deref(), Some("b-origami"));
    assert_eq!(
        pair.prep_detected_brewer_source.as_deref(),
        Some("pair_match")
    );

    // 4. Lighter vessel swap (-12g) in Ready re-zeros cleanly downward
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    app.pour_over_session
        .tick_scale_frame(&app, Some(22_000.0), 622.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(22_700.0), 622.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().weight_g, 0.0);
    for i in 1..=10 {
        app.pour_over_session.tick_scale_frame(
            &app,
            Some(23_000.0 + (i as f64) * 250.0),
            622.0 + (i as f64) * 2.0,
            8.0,
        );
    }
    app.pour_over_session
        .tick_scale_frame(&app, Some(25_750.0), 644.0, 8.0);
    let pouring = app.pour_over_session.snapshot();
    assert_eq!(pouring.stage, "pouring");
    assert_eq!(pouring.weight_g, 22.0);
}

#[tokio::test]
async fn pour_over_batch_brew_40g_bloom_is_never_zeroed_as_grounds_or_hardware() {
    let (_dir, app) = app();
    let _ = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "free_pour", "doseG": 40.0 }).to_string(),
    )
    .await;

    // Bean-first 40g dose lock in a 45g dosing cup, then Carafe + Brewer + 40g grounds (330g)
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_000.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_700.0), 45.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(2_000.0), 85.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3_200.0), 85.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(3_500.0), 0.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(6_000.0), 330.0, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(7_300.0), 330.0, 0.0);
    assert_eq!(app.pour_over_session.snapshot().stage, "ready");

    // Batch-brew Bloom starts with an 11g frame (impulse > 40 g/s), then pours continuously to 103g
    let mut t = 9_500.0;
    let mut w = 11.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), 330.0 + w, 11.0);
    for _ in 1..=70 {
        t += 260.0;
        w = (w + 1.35).min(103.0);
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), 330.0 + w, 5.2);
    }
    for _ in 1..=10 {
        t += 300.0;
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), 330.0 + 103.0, 0.0);
    }

    let snap = app.pour_over_session.snapshot();
    assert_eq!(snap.prep_grounds_auto_tared_g, None);
    assert_eq!(snap.stage, "waiting");
    assert!(
        (snap.weight_g - 103.0).abs() <= 1.0,
        "expected ~103g bloom, got {}",
        snap.weight_g
    );
    assert_eq!(snap.pours.len(), 1);
    assert!((snap.pours[0].water_g - 103.0).abs() <= 1.0);
}

/// 1. Regression prevented: stopping a guided pour 4-6g early (matching the Dial's early
///    "STOP POURING" cue at 7-8 g/s) left `completed_target_count` stuck on the completed pour,
///    so after Pour 4 (e.g. 244.8g / 250g) the session stayed in `waiting` with `activeTarget = 4`
///    (locking the Dial on flashing "POUR 4 NOW") instead of entering `drawdown`.
/// 2. Expected values: proportional stop tolerance `(water_g * 0.15).clamp(3.0, 12.0)` in
///    `crates/backend/src/pour_over_session.rs` (`advance_completed_targets`), while an actual
///    mid-pour split well below tolerance stays on the current target.
/// 3. Bug caught: fixed 3.0g `GUIDED_STOP_TOLERANCE_G` fails on Pour 3 (185.9g vs 190g) and
///    Pour 4 (244.8g vs 250g), leaving stage in `waiting` instead of `drawdown`.
#[tokio::test]
async fn guided_pour_over_advances_targets_and_enters_drawdown_when_stopping_within_pour_tolerance()
{
    let (_dir, app) = app();
    app.profiles.init(&app);
    app.pour_over.init();
    let profile_id = Uuid::new_v4().to_string();
    let saved = call(
        &app,
        Method::PUT,
        &format!("/api/v2/profiles/{profile_id}"),
        json!({
            "version": 1,
            "brew_type": "pour_over",
            "id": profile_id,
            "name": "DAK Filter 4-Pour",
            "author": "Test",
            "author_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "display": {
                "accentColor": "#23383F",
                "shortDescription": "Four pour test",
                "description": "Four pour test."
            },
            "recipe": {
                "coffee_dose_g": 15,
                "total_water_g": 250,
                "water_temperature_c": 93,
                "target_total_time_s": 120,
                "target_total_time_max_s": 150
            },
            "stages": [
                {
                    "key": "pour-1",
                    "name": "Pour 1",
                    "starts_at_s": 0,
                    "pour": { "water_g": 50, "duration_s": 6, "target_cumulative_water_g": 50, "flow_rate_g_s": 8.3, "pattern": "spiral_out" }
                },
                {
                    "key": "pour-2",
                    "name": "Pour 2",
                    "starts_at_s": 30,
                    "pour": { "water_g": 70, "duration_s": 9, "target_cumulative_water_g": 120, "flow_rate_g_s": 7.8, "pattern": "spiral_out" }
                },
                {
                    "key": "pour-3",
                    "name": "Pour 3",
                    "starts_at_s": 60,
                    "pour": { "water_g": 70, "duration_s": 9, "target_cumulative_water_g": 190, "flow_rate_g_s": 7.8, "pattern": "spiral_out" }
                },
                {
                    "key": "pour-4",
                    "name": "Pour 4",
                    "starts_at_s": 90,
                    "pour": { "water_g": 60, "duration_s": 12, "target_cumulative_water_g": 250, "flow_rate_g_s": 5.0, "pattern": "spiral_out" }
                }
            ]
        })
        .to_string(),
    )
    .await;
    assert_eq!(saved.status_code(), 200);

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "profile", "profileId": profile_id, "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // Arm ready on a 300g rig.
    let base_raw = 300.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(500.0), base_raw, 0.0);
    let _ = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        json!({ "armReady": true }).to_string(),
    )
    .await;
    assert_eq!(app.pour_over_session.snapshot().stage, "ready");

    let run_pour = |start_t: f64, from_w: f64, to_w: f64| {
        let steps = 28;
        let dt = 250.0;
        let delta = to_w - from_w;
        let flow = delta / ((steps as f64) * dt / 1000.0);
        for i in 1..=steps {
            let t = start_t + (i as f64) * dt;
            let w = from_w + delta * (i as f64) / (steps as f64);
            app.pour_over_session
                .tick_scale_frame(&app, Some(t), base_raw + w, flow);
        }
        let end_t = start_t + (steps as f64) * dt;
        for j in 1..=6 {
            app.pour_over_session.tick_scale_frame(
                &app,
                Some(end_t + (j as f64) * 250.0),
                base_raw + to_w,
                0.0,
            );
        }
    };

    // P1: 0 -> 49.4g (target 50g)
    run_pour(1_000.0, 0.0, 49.4);
    assert_eq!(
        app.pour_over_session
            .snapshot()
            .active_target
            .as_ref()
            .map(|t| t.number),
        Some(2)
    );

    // P2: 49.4 -> 121.5g (target 120g)
    run_pour(31_000.0, 49.4, 121.5);
    assert_eq!(
        app.pour_over_session
            .snapshot()
            .active_target
            .as_ref()
            .map(|t| t.number),
        Some(3)
    );

    // Genuine split pour on P3 (+25g -> 146.5g of 190g): must NOT advance past P3.
    run_pour(55_000.0, 121.5, 146.5);
    assert_eq!(
        app.pour_over_session
            .snapshot()
            .active_target
            .as_ref()
            .map(|t| t.number),
        Some(3),
        "partial split pour well below tolerance must keep activeTarget on Pour 3"
    );

    // Finish P3 at 185.9g (4.1g short of 190g, within 15% of 70g = 10.5g): must advance to P4.
    run_pour(65_000.0, 146.5, 185.9);
    let after_p3 = app.pour_over_session.snapshot();
    assert_eq!(after_p3.stage, "waiting");
    assert_eq!(
        after_p3.active_target.as_ref().map(|t| t.number),
        Some(4),
        "Pour 3 at 185.9g / 190g must advance to Pour 4"
    );

    // P4: 185.9 -> 244.8g (5.2g short of 250g, within 15% of 60g = 9.0g): must enter drawdown!
    run_pour(95_000.0, 185.9, 244.8);
    let after_p4 = app.pour_over_session.snapshot();
    assert_eq!(
        after_p4.stage, "drawdown",
        "Final Pour 4 at 244.8g / 250g must enter drawdown instead of sticking in waiting"
    );
    assert!(
        after_p4.active_target.is_none(),
        "No active pour target should remain once final pour completes"
    );
}

/// 1. Regression prevented: placing a preloaded brewer+server+coffee rig on the scale and
///    starting to pour water directly without first pressing Confirm left the session stuck
///    in `waiting_for_rig` (flagging "Brewer? Press Tare" or re-zeroing Pour 1 as hardware)
///    and dropped the entire first pour.
/// 2. Expected values: continuous pour-rate rise (`1.0..=22.0 g/s`, `>= 1.5s`) crossing above
///    `max_auto` (`15g * 1.4 = 21g`) in `crates/backend/src/pour_over_session.rs` transitions
///    directly to `pouring` as Pour 1 anchored at the pre-pour rig weight (`0g` lost), keeping
///    `doseG = 15.0`, while a discrete 45g brewer drop still flags `prep_suspicious_hardware`.
/// 3. Bug caught: without `prep_water_pour_rise` / `start_pour_from_prep`, pouring 45g straight
///    from `waiting_for_rig` never enters `pouring` and fails with `stage == "waiting_for_rig"`.
#[tokio::test]
async fn pouring_water_directly_into_preloaded_brewer_auto_starts_pour_1_without_losing_grams() {
    let (_dir, app) = app();
    app.profiles.init(&app);
    app.pour_over.init();
    let profile_id = save_two_pour_profile(&app).await;

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        json!({ "mode": "profile", "profileId": profile_id, "doseG": 15.0 }).to_string(),
    )
    .await;
    assert_eq!(started.status_code(), 200);

    // 1. User places Server + Brewer + preloaded 15g coffee (261.8g total) on the scale;
    //    it latches as the settled rig baseline in `waiting_for_rig` (0.0g delta).
    let rig_raw = 261.8;
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_000.0), rig_raw, 0.0);
    app.pour_over_session
        .tick_scale_frame(&app, Some(1_700.0), rig_raw, 0.0);
    let settled = app.pour_over_session.snapshot();
    assert_eq!(settled.stage, "waiting_for_rig");
    assert!(settled.prep_rig_settled);

    // 2. Without pressing Confirm, user pours 45g of water continuously at ~6 g/s over 7.5s.
    let mut t = 3_000.0;
    app.pour_over_session
        .tick_scale_frame(&app, Some(t), rig_raw, 0.0);
    for step in 1..=30 {
        t += 250.0;
        let poured = (step as f64) * 1.5; // 6.0 g/s -> 45.0g total
        app.pour_over_session
            .tick_scale_frame(&app, Some(t), rig_raw + poured, 6.0);
    }
    let pouring = app.pour_over_session.snapshot();
    assert_eq!(
        pouring.stage, "pouring",
        "continuous pour past max coffee dose must auto-start Pour 1"
    );
    assert_eq!(pouring.dose_g, 15.0, "must preserve recipe dose (15g)");
    assert!(
        (pouring.weight_g - 45.0).abs() <= 0.5,
        "must preserve all 45g from pre-pour rig baseline, got {}",
        pouring.weight_g
    );
    assert!(
        pouring.elapsed_ms >= 6_500.0,
        "brew clock must backdate to pour start, got {}ms",
        pouring.elapsed_ms
    );

    // 3. Stop pouring -> commits Pour 1 (~45g) and advances to Pour 2!
    for j in 1..=6 {
        app.pour_over_session.tick_scale_frame(
            &app,
            Some(t + (j as f64) * 250.0),
            rig_raw + 45.0,
            0.0,
        );
    }
    let after_p1 = app.pour_over_session.snapshot();
    assert_eq!(after_p1.stage, "waiting");
    assert_eq!(after_p1.pours.len(), 1);
    assert!((after_p1.pours[0].water_g - 45.0).abs() <= 0.5);
    assert_eq!(
        after_p1.active_target.as_ref().map(|t| t.number),
        Some(2),
        "Pour 1 (~45g) must advance activeTarget to Pour 2"
    );
}
