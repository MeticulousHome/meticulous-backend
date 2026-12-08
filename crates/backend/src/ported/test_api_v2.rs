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
                "bodyFile": "queue/legacy.json",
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

    let storage = state::Storage::new(root);
    let loaded = storage
        .load_state()
        .expect("legacy state must load cleanly");
    assert_eq!(loaded.installation_id, install_id);
    assert_eq!(loaded.authorization_id, Some(auth_id));
    assert_eq!(loaded.key_id, Some(key_id));
    assert_eq!(loaded.key_version, Some(2));
    assert_eq!(loaded.enrollment.as_ref().map(|e| e.expires_at), Some(0));
    assert_eq!(loaded.queue.len(), 1);
    assert_eq!(loaded.queue[0].queue_id, queued_id);
    assert_eq!(loaded.queue[0].brew_type.as_deref(), Some("pour_over"));
    assert_eq!(loaded.queue[0].attempts, 3);
}
