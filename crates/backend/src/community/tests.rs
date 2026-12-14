//! In-process loopback tests for `crate::community` (`service.rs`,
//! `live_relay.rs`, `doorbell.rs`) and unified `/api/v2/*` routes.
//!
//! 1. **Customer/Dial regression prevented:** QR enrollment fails to exchange
//!    and persist credentials; completed espresso or pour-over brews fail to
//!    upload or stall behind retries; Community profile deliveries/conflicts/
//!    machine edits/Dial focus hover stop syncing; the awake-only WebSocket
//!    doorbell leaks traffic during sleep; live telemetry drops on a transient
//!    preheat glitch or fails to deliver terminal `ended` / `idle_reconcile`
//!    packets; or `/api/v2/*` profile/brew/pour-over-session routes regress.
//! 2. **Expected-value source:** the Community upload & profile-sync wire
//!    contract in `crates/backend/src/community/crypto.rs`, the live-relay
//!    protocol in `crates/backend/src/community/live_relay.rs`, and the
//!    `/api/v2/*` route handlers in `crates/backend/src/api/v2.rs`.
//! 3. **Bug caught:** end-to-end regressions across HTTP signing, token
//!    refresh, delivery conflict/delete handling, direct WS live streaming,
//!    debounced termination, doorbell sleep teardown, and `/api/v2/*` routing
//!    that isolated pure-function unit tests do not execute.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use futures::{SinkExt, StreamExt};
use http::Method;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::community::{crypto, doorbell, live_relay};
use crate::pour_over_session::PourOverLiveState;
use crate::testing::{app, app_with_community, call, json as reply_json};
use crate::unified_profiles;

async fn wait_until(cond: impl Fn() -> bool, max_wait: Duration) -> bool {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}

#[derive(Default)]
struct MockCommunityState {
    auth_id: Uuid,
    key_id: Uuid,
    shot_responses: VecDeque<(StatusCode, Value)>,
    uploaded_shots: Vec<Value>,
    profile_deliveries: VecDeque<Value>,
    delivery_reports: Vec<(String, Value)>,
    machine_changes: Vec<Value>,
    dial_hovers: Vec<Value>,
    active_profile_from_cloud: Option<Value>,
    equipment_response: Value,
    live_packets: Vec<Value>,
    live_open_ws_url: Option<String>,
    live_fail_next_http: usize,
    revoked: bool,
}

fn json_resp(
    status: StatusCode,
    val: Value,
) -> (StatusCode, [(&'static str, &'static str); 1], String) {
    (
        status,
        [("content-type", "application/json")],
        val.to_string(),
    )
}

async fn start_mock_community(
    state: Arc<Mutex<MockCommunityState>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            crypto::PATH_EXCHANGE,
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>| async move {
                    let s = st.lock();
                    json_resp(
                        StatusCode::OK,
                        json!({
                            "authorizationId": s.auth_id.to_string(),
                            "keyId": s.key_id.to_string(),
                            "keyVersion": 1,
                            "accessToken": "tok-shots-initial",
                            "expiresAt": "2099-01-01T00:00:00Z",
                        }),
                    )
                },
            ),
        )
        .route(
            crypto::PATH_TOKEN,
            post(
                |State(_st): State<Arc<Mutex<MockCommunityState>>>, body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    let tok =
                        if parsed.get("scope").and_then(Value::as_str) == Some("profiles:sync") {
                            "tok-profiles-sync"
                        } else {
                            "tok-shots-refreshed"
                        };
                    json_resp(
                        StatusCode::OK,
                        json!({
                            "accessToken": tok,
                            "expiresAt": "2099-01-01T00:00:00Z",
                        }),
                    )
                },
            ),
        )
        .route(
            crypto::PATH_SHOTS,
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>, body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    let mut s = st.lock();
                    s.uploaded_shots.push(parsed);
                    if let Some((code, resp)) = s.shot_responses.pop_front() {
                        return json_resp(code, resp);
                    }
                    json_resp(
                        StatusCode::OK,
                        json!({ "ok": true, "pendingProfileDelivery": true }),
                    )
                },
            ),
        )
        .route(
            crypto::PATH_PROFILE_SYNC,
            get(
                |State(st): State<Arc<Mutex<MockCommunityState>>>| async move {
                    let mut s = st.lock();
                    let delivery = s.profile_deliveries.pop_front();
                    let active_profile = s.active_profile_from_cloud.take();
                    json_resp(
                        StatusCode::OK,
                        json!({
                            "enabled": true,
                            "delivery": delivery,
                            "activeProfile": active_profile,
                        }),
                    )
                },
            ),
        )
        .route(
            "/api/machine-uploads/v1/profile-sync/deliveries/{id}",
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>,
                 Path(id): Path<String>,
                 body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    st.lock().delivery_reports.push((id, parsed));
                    json_resp(StatusCode::OK, json!({ "ok": true }))
                },
            ),
        )
        .route(
            crypto::PATH_PROFILE_SYNC_CHANGES,
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>, body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    st.lock().machine_changes.push(parsed);
                    json_resp(
                        StatusCode::OK,
                        json!({ "communityVersionId": Uuid::new_v4().to_string() }),
                    )
                },
            ),
        )
        .route(
            crypto::PATH_PROFILE_SYNC_ACTIVE_PROFILE,
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>, body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    st.lock().dial_hovers.push(parsed);
                    json_resp(StatusCode::OK, json!({ "ok": true }))
                },
            ),
        )
        .route(
            crypto::PATH_EQUIPMENT_CONTEXT,
            get(
                |State(st): State<Arc<Mutex<MockCommunityState>>>| async move {
                    let body = st.lock().equipment_response.clone();
                    json_resp(StatusCode::OK, body)
                },
            ),
        )
        .route(
            crypto::PATH_REVOKE_CURRENT,
            delete(
                |State(st): State<Arc<Mutex<MockCommunityState>>>| async move {
                    st.lock().revoked = true;
                    json_resp(StatusCode::OK, json!({ "revoked": true }))
                },
            ),
        )
        .route(
            "/api/machine-uploads/v1/live-state",
            post(
                |State(st): State<Arc<Mutex<MockCommunityState>>>,
                 _headers: HeaderMap,
                 body: String| async move {
                    let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
                    let mut s = st.lock();
                    if parsed.get("action").and_then(Value::as_str) == Some("open_stream") {
                        s.live_packets.push(parsed);
                        if let Some(ws_url) = s.live_open_ws_url.clone() {
                            return json_resp(
                                StatusCode::OK,
                                json!({
                                    "wsUrl": ws_url,
                                    "streamTopic": format!("live-stream:{}", "a".repeat(64)),
                                    "expiresAt": "2099-01-01T00:00:00Z",
                                }),
                            );
                        }
                        return json_resp(
                            StatusCode::SERVICE_UNAVAILABLE,
                            json!({ "error": "no_ws" }),
                        );
                    }
                    let is_ended = parsed.get("ended").and_then(Value::as_bool) == Some(true);
                    let is_idle =
                        parsed.get("action").and_then(Value::as_str) == Some("idle_reconcile");
                    if !is_ended && !is_idle && s.live_fail_next_http > 0 {
                        s.live_fail_next_http -= 1;
                        return json_resp(
                            StatusCode::SERVICE_UNAVAILABLE,
                            json!({ "error": "transient_outage" }),
                        );
                    }
                    s.live_packets.push(parsed);
                    json_resp(StatusCode::OK, json!({ "relayed": true }))
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn sample_espresso_profile(id: &str, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "author": "Test",
        "author_id": Uuid::new_v4().to_string(),
        "temperature": 92.0,
        "final_weight": 40.0,
        "display": { "accentColor": "#FF5A36" },
        "stages": [
            {
                "name": "Fill",
                "key": "stage_fill",
                "type": "flow",
                "dynamics": { "points": [[0, 4.0]], "over": "time", "interpolation": "linear" },
                "exit_triggers": [{ "type": "time", "value": 5.0, "relative": true }],
                "limits": []
            }
        ]
    })
}

fn sample_pour_over_profile(id: &str, name: &str) -> Value {
    json!({
        "version": 1,
        "brew_type": "pour_over",
        "id": id,
        "name": name,
        "author": "Test",
        "author_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        "display": {
            "accentColor": "#23383F",
            "shortDescription": "Test pour over recipe",
            "description": "Two pour test."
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
}

#[tokio::test]
async fn enrollment_brew_upload_profile_sync_hover_equipment_and_disconnect_roundtrip() {
    let mock_state = Arc::new(Mutex::new(MockCommunityState {
        auth_id: Uuid::new_v4(),
        key_id: Uuid::new_v4(),
        equipment_response: json!({
            "brewers": [{ "id": "b-v60", "name": "Hario V60", "weightG": 288.0 }],
            "vessels": [{ "id": "v-range", "name": "Range Server", "weightG": 205.0 }],
        }),
        ..Default::default()
    }));
    let (api_base, server_handle) = start_mock_community(mock_state.clone()).await;
    let (_dir, app) = app_with_community(&api_base, None, Some(25));
    app.profiles.init(&app);
    app.pour_over.init();

    assert!(app.community.has_explicit_api_base());
    assert!(!app.community.has_wake_ws_url());

    // 1. Begin enrollment and complete exchange.
    let qr = app
        .community
        .begin_enrollment(&app, Some("003312".into()))
        .expect("begin_enrollment");
    assert!(qr["qrUrl"].as_str().unwrap_or("").contains("/connect?"));
    assert_eq!(
        app.community.next_sleep_duration(),
        Duration::from_millis(25)
    );
    assert!(app.community.step_enrollment(&app).await);
    assert!(app.community.status().connected);

    // 2. Insert 3 completed espresso shots to exercise 200 OK (with delivery hint),
    //    422 permanent rejection drop, and 503 retry backoff.
    let write_shot = |name: &str, file: &str, ts: f64| {
        let shot_json = json!({
            "id": Uuid::new_v4().to_string(),
            "time": ts,
            "profile_name": name,
            "live_brew_id": format!("esp-{name}"),
            "file": file,
            "data": [{ "time": 1000, "shot": { "pressure": 8.0, "flow": 2.0, "weight": 20.0 } }],
            "profile": sample_espresso_profile(&Uuid::new_v4().to_string(), name),
        });
        let shot_path = app.env.paths.shots().join(file);
        history::files::write_compressed(
            &shot_path,
            serde_json::to_string(&shot_json).unwrap().as_bytes(),
        )
        .expect("write shot file");
        app.history
            .insert_history(&shot_json)
            .expect("insert history");
    };
    write_shot(
        "ShotOK",
        "2026-12-12/01:00:00.shot.json.zst",
        1_765_500_000.0,
    );
    write_shot(
        "Shot422",
        "2026-12-12/01:01:00.shot.json.zst",
        1_765_500_060.0,
    );
    write_shot(
        "Shot503",
        "2026-12-12/01:02:00.shot.json.zst",
        1_765_500_120.0,
    );

    {
        let mut st = mock_state.lock();
        st.shot_responses.push_back((
            StatusCode::OK,
            json!({ "ok": true, "pendingProfileDelivery": true }),
        ));
        st.shot_responses.push_back((
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "invalid_shot" }),
        ));
        st.shot_responses
            .push_back((StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "busy" })));
    }
    app.community.enqueue_new_unified_brews(&app);
    assert_eq!(app.community.status().pending_count, 3);
    let hint = app.community.drain_brew_queue(&app).await;
    assert!(hint, "pendingProfileDelivery=true should set delivery hint");
    assert_eq!(app.community.status().pending_count, 1);
    assert_eq!(mock_state.lock().uploaded_shots.len(), 3);

    // 3. Profile sync: pull upsert delivery, activeProfile focus, conflict, not_installed, delete.
    let deliv_esp_id = Uuid::new_v4().to_string();
    let deliv_po_id = Uuid::new_v4().to_string();
    let missing_id = Uuid::new_v4().to_string();
    {
        let mut st = mock_state.lock();
        st.active_profile_from_cloud = Some(json!({
            "source": "community",
            "seq": 10,
            "machineProfileId": deliv_esp_id,
        }));
        st.profile_deliveries.push_back(json!({
            "id": Uuid::new_v4().to_string(),
            "op": "upsert",
            "mode": "install",
            "force": false,
            "machineProfileId": deliv_esp_id,
            "communityVersionId": Uuid::new_v4().to_string(),
            "profileJson": sample_espresso_profile(&deliv_esp_id, "Synced Espresso"),
        }));
        st.profile_deliveries.push_back(json!({
            "id": Uuid::new_v4().to_string(),
            "op": "upsert",
            "mode": "install",
            "force": false,
            "machineProfileId": deliv_po_id,
            "communityVersionId": Uuid::new_v4().to_string(),
            "profileJson": sample_pour_over_profile(&deliv_po_id, "Synced V60"),
        }));
        st.profile_deliveries.push_back(json!({
            "id": Uuid::new_v4().to_string(),
            "op": "upsert",
            "mode": "update",
            "force": false,
            "machineProfileId": missing_id,
            "profileJson": sample_espresso_profile(&missing_id, "Missing"),
        }));
    }
    app.community.step_profile_sync(&app).await;
    {
        let st = mock_state.lock();
        assert_eq!(st.delivery_reports.len(), 3);
        assert_eq!(st.delivery_reports[0].1["status"], "delivered");
        assert_eq!(st.delivery_reports[1].1["status"], "delivered");
        assert_eq!(st.delivery_reports[2].1["status"], "not_installed");
    }

    // 4. Modify synced profile on machine -> conflict on non-force update, then push machine edit, then delete.
    unified_profiles::save_profile(
        &app,
        sample_espresso_profile(&deliv_esp_id, "Edited On Machine"),
        None,
    )
    .expect("local edit");
    {
        let mut st = mock_state.lock();
        st.profile_deliveries.push_back(json!({
            "id": Uuid::new_v4().to_string(),
            "op": "upsert",
            "mode": "update",
            "force": false,
            "machineProfileId": deliv_esp_id,
            "profileJson": sample_espresso_profile(&deliv_esp_id, "Cloud Conflicting Edit"),
        }));
    }
    app.community.request_sync_now();
    app.community.step_profile_sync(&app).await;
    {
        let st = mock_state.lock();
        assert_eq!(st.delivery_reports.last().unwrap().1["status"], "conflict");
        assert!(
            st.machine_changes
                .iter()
                .any(|c| c["op"] == "upsert" && c["machineProfileId"] == deliv_esp_id)
        );
    }

    // Delete on machine -> notifies Community with op=delete.
    unified_profiles::delete_profile(&app, &deliv_po_id, None).expect("local delete");
    app.community.request_sync_now();
    app.community.step_profile_sync(&app).await;
    assert!(
        mock_state
            .lock()
            .machine_changes
            .iter()
            .any(|c| c["op"] == "delete" && c["machineProfileId"] == deliv_po_id)
    );

    // Cloud-originated delete delivery removes machine copy.
    {
        let mut st = mock_state.lock();
        st.profile_deliveries.push_back(json!({
            "id": Uuid::new_v4().to_string(),
            "op": "delete",
            "machineProfileId": deliv_esp_id,
        }));
    }
    app.community.request_sync_now();
    app.community.step_profile_sync(&app).await;
    assert_eq!(
        mock_state.lock().delivery_reports.last().unwrap().1["status"],
        "delivered"
    );

    // 5. Dial hover debounce uploads active profile to Community.
    let hover_id = Uuid::new_v4().to_string();
    unified_profiles::save_profile(&app, sample_espresso_profile(&hover_id, "Hover Shot"), None)
        .expect("save hover profile");
    app.community.notify_dial_profile_hover(&app, &hover_id);
    tokio::time::sleep(Duration::from_millis(380)).await;
    app.community.request_sync_now();
    app.community.step_profile_sync(&app).await;
    assert!(
        mock_state
            .lock()
            .dial_hovers
            .iter()
            .any(|h| h["machineProfileId"] == hover_id)
    );

    // 6. Busy deferral, pause/resume, and disconnect.
    app.community.set_busy_override(true);
    app.community.set_busy_override(false);
    let paused = app.community.set_paused(&app, true).expect("pause");
    assert!(paused.paused);
    let resumed = app.community.set_paused(&app, false).expect("resume");
    assert!(!resumed.paused);
    let disconnected = app.community.disconnect(&app).await.expect("disconnect");
    assert!(!disconnected.connected);
    assert!(mock_state.lock().revoked);

    server_handle.abort();
}

#[tokio::test]
async fn live_relay_streams_direct_ws_debounces_glitch_and_delivers_priority_terminal_and_idle() {
    // Local mock Phoenix-compatible Realtime WebSocket server.
    let ws_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ws_frames_srv = ws_frames.clone();
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
    let ws_addr = ws_listener.local_addr().expect("ws addr");
    let ws_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = ws_listener.accept().await {
            let frames = ws_frames_srv.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(txt) = msg
                        && let Ok(val) = serde_json::from_str::<Value>(&txt)
                    {
                        if val.get("event").and_then(Value::as_str) == Some("phx_join") {
                            let reply = json!({
                                "topic": val["topic"],
                                "event": "phx_reply",
                                "payload": { "status": "ok", "response": {} },
                                "ref": val["ref"],
                            });
                            let _ = ws.send(Message::Text(reply.to_string().into())).await;
                        } else {
                            frames.lock().push(val);
                        }
                    }
                }
            });
        }
    });

    let mock_state = Arc::new(Mutex::new(MockCommunityState {
        auth_id: Uuid::new_v4(),
        key_id: Uuid::new_v4(),
        live_open_ws_url: Some(format!("ws://{ws_addr}")),
        ..Default::default()
    }));
    let (api_base, http_handle) = start_mock_community(mock_state.clone()).await;
    let (_dir, app) = app_with_community(&api_base, None, Some(25));

    // Enroll + connect.
    app.community.begin_enrollment(&app, None).expect("enroll");
    assert!(app.community.step_enrollment(&app).await);

    let live_rx = app
        .community
        .live_tap_rx
        .lock()
        .take()
        .expect("live_tap_rx");
    let relay_handle = tokio::spawn(live_relay::run_live_relay(app.clone(), live_rx));

    // 1. Startup idle_reconcile runs while idle.
    assert!(
        wait_until(
            || {
                mock_state
                    .lock()
                    .live_packets
                    .iter()
                    .any(|p| p.get("action").and_then(Value::as_str) == Some("idle_reconcile"))
            },
            Duration::from_secs(3),
        )
        .await,
        "startup idle_reconcile should be sent when idle"
    );

    // 2. Espresso preheat -> open_stream WS -> single idle glitch (must stay active!) -> extract -> remove cup.
    app.community.tap_espresso_status(&json!({
        "state": "brewing",
        "name": "heating",
        "extracting": false,
        "loaded_profile": "Light Roast",
        "id": "prof-1",
        "time": 0,
        "sensors": { "p": 0.0, "f": 0.0, "w": 0.0, "t": 88.5, "g": 0.0 },
        "setpoints": { "temperature": 92.0 }
    }));
    assert!(app.community.active_espresso_brew_id().is_some());
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Transient single idle glitch must NOT end the brew.
    app.community.tap_espresso_status(&json!({
        "state": "idle",
        "name": "idle",
        "extracting": false,
        "time": 0
    }));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(app.community.active_espresso_brew_id().is_some());

    // Begin extraction -> streams over direct 10 Hz WS!
    for i in 1..=3_u64 {
        app.community.tap_espresso_status(&json!({
            "state": "brewing",
            "name": "Infusion",
            "extracting": true,
            "loaded_profile": "Light Roast",
            "id": "prof-1",
            "time": i * 200,
            "sensors": { "p": 8.2, "f": 2.1, "w": i as f64 * 4.0, "t": 92.0, "g": 2.0 },
            "setpoints": { "pressure": 8.5, "flow": 2.5 }
        }));
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(
        wait_until(|| !ws_frames.lock().is_empty(), Duration::from_secs(3)).await,
        "direct WS fast-path should receive broadcast frames"
    );

    // Explicit remove cup after extraction ends immediately via priority HTTP.
    app.community.tap_espresso_status(&json!({
        "state": "brewing",
        "name": "remove cup",
        "extracting": false,
        "time": 1200
    }));
    assert!(
        wait_until(
            || {
                app.community.active_espresso_brew_id().is_none()
                    && mock_state.lock().live_packets.iter().any(|p| {
                        p.get("brewType").and_then(Value::as_str) == Some("espresso")
                            && p.get("ended").and_then(Value::as_bool) == Some(true)
                            && p.get("lifecycleState").and_then(Value::as_str) == Some("completed")
                    })
            },
            Duration::from_secs(3),
        )
        .await,
        "priority terminal completed espresso packet must arrive"
    );

    // 3. Pour-Over live relay: starts immediately in setup (`waiting_for_rig`) with live scale
    //    readings + push notification (`open_stream`), then transitions ready -> pouring -> result.
    let run_id = format!("po-{}", Uuid::new_v4());
    let mut po = PourOverLiveState::idle();
    po.active = true;
    po.run_id = Some(run_id.clone());
    po.profile_name = "April V60".into();
    po.temperature_c = 93.0;
    po.stage = "waiting_for_rig".into();
    po.weight_g = 15.2;
    app.community.tap_pour_over_snapshot(&po);
    assert!(
        wait_until(
            || {
                let st = mock_state.lock();
                st.live_packets.iter().any(|p| {
                    p.get("brewType").and_then(Value::as_str) == Some("pour_over")
                        && p.pointer("/pourOver/state/stage").and_then(Value::as_str)
                            == Some("waiting_for_rig")
                        && p.pointer("/pourOver/state/weightG").and_then(Value::as_f64)
                            == Some(15.2)
                })
            },
            Duration::from_secs(3),
        )
        .await,
        "pour-over setup frame with live scale weight must stream immediately on profile start"
    );

    po.stage = "ready".into();
    po.weight_g = 0.0;
    app.community.tap_pour_over_snapshot(&po);
    tokio::time::sleep(Duration::from_millis(180)).await;

    po.stage = "pouring".into();
    po.elapsed_ms = 5000.0;
    po.weight_g = 45.0;
    po.flow_gps = 4.2;
    app.community.tap_pour_over_snapshot(&po);
    tokio::time::sleep(Duration::from_millis(200)).await;

    po.active = false;
    po.stage = "result".into();
    po.water_poured_g = 240.0;
    app.community.tap_pour_over_snapshot(&po);
    assert!(
        wait_until(
            || {
                mock_state.lock().live_packets.iter().any(|p| {
                    p.get("brewType").and_then(Value::as_str) == Some("pour_over")
                        && p.get("ended").and_then(Value::as_bool) == Some(true)
                        && p.get("lifecycleState").and_then(Value::as_str) == Some("completed")
                })
            },
            Duration::from_secs(3),
        )
        .await,
        "priority terminal completed pour-over packet must arrive"
    );

    relay_handle.abort();
    http_handle.abort();
    ws_handle.abort();
}

#[tokio::test]
async fn doorbell_connects_when_awake_handles_ping_and_wake_and_closes_on_sleep() {
    let saw_auth = Arc::new(Mutex::new(false));
    let saw_pong = Arc::new(Mutex::new(false));
    let saw_close = Arc::new(Mutex::new(false));

    let auth_c = saw_auth.clone();
    let pong_c = saw_pong.clone();
    let close_c = saw_close.clone();

    let ws_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind doorbell");
    let ws_addr = ws_listener.local_addr().expect("doorbell addr");
    struct AuthHeaderCheck {
        saw_auth: Arc<Mutex<bool>>,
    }
    impl tokio_tungstenite::tungstenite::handshake::server::Callback for AuthHeaderCheck {
        fn on_request(
            self,
            req: &tokio_tungstenite::tungstenite::handshake::server::Request,
            resp: tokio_tungstenite::tungstenite::handshake::server::Response,
        ) -> Result<
            tokio_tungstenite::tungstenite::handshake::server::Response,
            tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
        > {
            if req.headers().contains_key("authorization")
                && req.headers().contains_key("x-meticulous-authorization-id")
            {
                *self.saw_auth.lock() = true;
            }
            Ok(resp)
        }
    }

    let ws_handle = tokio::spawn(async move {
        while let Ok((stream, _)) = ws_listener.accept().await {
            let callback = AuthHeaderCheck {
                saw_auth: auth_c.clone(),
            };
            if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await {
                let _ = ws.send(Message::Ping(vec![1, 2, 3].into())).await;
                let _ = ws.send(Message::Text("wake".into())).await;
                while let Some(Ok(msg)) = ws.next().await {
                    match msg {
                        Message::Pong(_) => *pong_c.lock() = true,
                        Message::Close(_) => {
                            *close_c.lock() = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if *close_c.lock() {
                    break;
                }
            }
        }
    });

    let mock_state = Arc::new(Mutex::new(MockCommunityState {
        auth_id: Uuid::new_v4(),
        key_id: Uuid::new_v4(),
        ..Default::default()
    }));
    let (api_base, http_handle) = start_mock_community(mock_state).await;
    let wake_url = format!("ws://{ws_addr}");
    let (_dir, app) = app_with_community(&api_base, Some(&wake_url), Some(25));

    assert!(app.community.has_wake_ws_url());
    app.community.begin_enrollment(&app, None).expect("enroll");
    assert!(app.community.step_enrollment(&app).await);

    let db_handle = tokio::spawn(doorbell::run_doorbell(app.clone()));
    assert!(
        wait_until(
            || *saw_auth.lock() && *saw_pong.lock(),
            Duration::from_secs(3)
        )
        .await,
        "doorbell must send Authorization headers and answer WS pings"
    );

    // Sleeping must close the doorbell cleanly with a Close frame.
    app.community.set_sleep_override(true);
    assert!(
        wait_until(|| *saw_close.lock(), Duration::from_secs(3)).await,
        "doorbell must send Close frame on sleep"
    );

    db_handle.abort();
    http_handle.abort();
    ws_handle.abort();
}

#[tokio::test]
async fn api_v2_routes_cover_profiles_brews_equipment_and_pour_over_session_lifecycle() {
    let (_dir, app) = app();
    app.profiles.init(&app);
    app.pour_over.init();

    // Invalid brew_type filter returns 400.
    let bad = call(
        &app,
        Method::GET,
        "/api/v2/profiles?brew_type=aeropress",
        "",
    )
    .await;
    assert_eq!(bad.status_code(), 400);

    // Create + PUT update + GET + image + DELETE pour-over profile via /api/v2/profiles.
    let po_id = Uuid::new_v4().to_string();
    let created = call(
        &app,
        Method::POST,
        "/api/v2/profiles",
        sample_pour_over_profile(&po_id, "V60 Daily").to_string(),
    )
    .await;
    assert_eq!(created.status_code(), 200);

    let fetched = call(&app, Method::GET, &format!("/api/v2/profiles/{po_id}"), "").await;
    assert_eq!(fetched.status_code(), 200);
    assert_eq!(reply_json(&fetched)["name"], "V60 Daily");

    let updated = call(
        &app,
        Method::PUT,
        &format!("/api/v2/profiles/{po_id}"),
        sample_pour_over_profile(&po_id, "V60 Updated").to_string(),
    )
    .await;
    assert_eq!(updated.status_code(), 200);
    assert_eq!(reply_json(&updated)["name"], "V60 Updated");

    let img_missing = call(
        &app,
        Method::GET,
        &format!("/api/v2/profiles/{po_id}/image"),
        "",
    )
    .await;
    assert_eq!(img_missing.status_code(), 404);

    let list_po = call(
        &app,
        Method::GET,
        "/api/v2/profiles?brew_type=pour_over",
        "",
    )
    .await;
    assert_eq!(list_po.status_code(), 200);
    assert!(
        reply_json(&list_po)["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == po_id)
    );

    let deleted = call(
        &app,
        Method::DELETE,
        &format!("/api/v2/profiles/{po_id}"),
        "",
    )
    .await;
    assert_eq!(deleted.status_code(), 200);
    let gone = call(&app, Method::GET, &format!("/api/v2/profiles/{po_id}"), "").await;
    assert_eq!(gone.status_code(), 404);

    // Equipment + Pour-Over session start -> get -> update -> finish -> abort.
    let eq = call(&app, Method::GET, "/api/v2/pour-over/equipment", "").await;
    assert_eq!(eq.status_code(), 200);

    let started = call(
        &app,
        Method::POST,
        "/api/v2/pour-over/session/start",
        r#"{"mode":"free_pour","dose_g":15,"temperature_c":92}"#,
    )
    .await;
    assert_eq!(started.status_code(), 200);
    assert_eq!(reply_json(&started)["active"], true);

    let snap = call(&app, Method::GET, "/api/v2/pour-over/session", "").await;
    assert_eq!(snap.status_code(), 200);

    let upd = call(
        &app,
        Method::PUT,
        "/api/v2/pour-over/session",
        r#"{"doseG":18,"temperatureC":94}"#,
    )
    .await;
    assert_eq!(upd.status_code(), 200);

    let fin = call(&app, Method::POST, "/api/v2/pour-over/session/finish", "{}").await;
    assert_eq!(fin.status_code(), 200);

    let aborted = call(&app, Method::POST, "/api/v2/pour-over/session/abort", "{}").await;
    assert_eq!(aborted.status_code(), 200);

    // Community test/control endpoints + brews list/raw.
    let (_dir2, app_comm) = app_with_community("http://127.0.0.1:9", None, None);
    assert_eq!(
        call(&app_comm, Method::POST, "/api/v2/community/sync-now", "")
            .await
            .status_code(),
        200
    );
    assert_eq!(
        call(
            &app_comm,
            Method::POST,
            "/api/v2/community/test-busy",
            r#"{"busy":true}"#
        )
        .await
        .status_code(),
        200
    );
    assert_eq!(
        call(
            &app_comm,
            Method::POST,
            "/api/v2/community/test-sleep",
            r#"{"sleeping":false}"#
        )
        .await
        .status_code(),
        200
    );
    assert_eq!(
        call(&app, Method::GET, "/api/v2/brews?limit=5", "")
            .await
            .status_code(),
        200
    );
    assert_eq!(
        call(&app, Method::GET, "/api/v2/brews/nonexistent-id/raw", "")
            .await
            .status_code(),
        404
    );
}

/// 1. **Customer/Dial regression prevented:** the Dial sends `{}` to
///    `POST /api/v2/community/enroll` when `Device.info.serial` is empty, so
///    enrollment QR codes must still inherit `MACHINE_SERIAL_NUMBER` from
///    config rather than dropping the serial.
/// 2. **Expected-value source:** `community_enroll` in `api/v2.rs` and
///    `Community::beginEnrollment` in `meticulous-dial/qt/src/community.cpp`.
/// 3. **Bug caught:** gating the config serial fallback on `req.body.is_empty()`
///    skipped the fallback for `{}` or `{"machineSerial": ""}` bodies.
#[tokio::test]
async fn community_enroll_falls_back_to_config_serial_for_empty_json_body() {
    let (_dir, app) = app_with_community("http://127.0.0.1:9", None, None);
    app.config.set(
        crate::config::keys::SYSTEM,
        crate::config::keys::MACHINE_SERIAL_NUMBER,
        json!("MET-FALLBACK-42"),
    );

    let decode_serial = |body: &Value| -> Option<String> {
        let qr_url = body["qrUrl"].as_str().unwrap();
        let encoded = qr_url.split("enrollment=").nth(1).unwrap();
        let bytes = super::crypto::base64url_decode(encoded).unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        payload["machineSerial"].as_str().map(str::to_string)
    };

    // Dial sends `{}` when no serial was supplied.
    let empty_obj = call(&app, Method::POST, "/api/v2/community/enroll", "{}").await;
    assert_eq!(empty_obj.status_code(), 200);
    assert_eq!(
        decode_serial(&reply_json(&empty_obj)).as_deref(),
        Some("MET-FALLBACK-42")
    );

    // Blank serial also falls back to config.
    let blank = call(
        &app,
        Method::POST,
        "/api/v2/community/enroll",
        r#"{"machineSerial":"   "}"#,
    )
    .await;
    assert_eq!(blank.status_code(), 200);
    assert_eq!(
        decode_serial(&reply_json(&blank)).as_deref(),
        Some("MET-FALLBACK-42")
    );

    // Explicit serial overrides config.
    let explicit = call(
        &app,
        Method::POST,
        "/api/v2/community/enroll",
        r#"{"machineSerial":"MET-EXPLICIT-99"}"#,
    )
    .await;
    assert_eq!(explicit.status_code(), 200);
    assert_eq!(
        decode_serial(&reply_json(&explicit)).as_deref(),
        Some("MET-EXPLICIT-99")
    );
}
