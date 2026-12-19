//! Isolated, lossy, read-only Cloud Live Brew relay for HTTPS off-Wi-Fi viewing.
//!
//! Hardware & Dial safety invariants:
//! - **Non-blocking tap only:** `events.rs` and `pour_over_session.rs` feed a
//!   bounded channel (`TAP_CAPACITY = 32`) via `try_send`. If the channel is
//!   full, frames drop silently — ESP32 serial I/O and local Dial Socket.IO
//!   NEVER wait on network I/O or lock contention.
//! - **Bounded memory:** Ring buffer caps at `MAX_RING_SAMPLES` regardless of
//!   brew duration or WAN stalls.
//! - **Direct 10 Hz Supabase Realtime WebSocket fast-path:** At brew start,
//!   requests a 256-bit ephemeral broadcast topic once from Community and
//!   streams 100 ms ticks directly over persistent WSS (`vsn=1.0.0`,
//!   `ack: false`) with zero per-frame serverless hop, while sending a
//!   non-blocking 3 s keyframe over private `live-brew:<userId>` for mid-shot
//!   joins. Automatically falls back to non-blocking 4 Hz HTTP if WSS fails.
//! - **Per-brew circuit breaker:** After `CIRCUIT_BREAKER_FAILURES` (3)
//!   consecutive HTTP errors, backs off with bounded cooldowns (2 s, 4 s, 8 s)
//!   so flaky Wi-Fi does not burn CPU or radio bandwidth mid-shot.
//! - **Strictly unidirectional:** Never accepts or dispatches machine commands.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::app::App;
use crate::pour_over_session::PourOverLiveState;

pub const TAP_CAPACITY: usize = 32;
const WS_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const HTTP_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const PRE_EXTRACT_WS_INTERVAL: Duration = Duration::from_millis(500);
const PRE_EXTRACT_HTTP_INTERVAL: Duration = Duration::from_secs(2);
const PRE_EXTRACT_TEMP_HTTP_MIN_INTERVAL: Duration = Duration::from_secs(1);
const PRE_EXTRACT_TEMP_HTTP_DELTA_C: f64 = 1.0;
const BREAKER_BACKOFF_SECS: &[u64] = &[2, 4, 8];
const PRIORITY_RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const NON_ACTIVE_DEBOUNCE: Duration = Duration::from_secs(3);
const NON_ACTIVE_MIN_OBSERVATIONS: u32 = 2;
const IDLE_RECONCILE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(3);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const MAX_RING_SAMPLES: usize = 512;
const MAX_KEYFRAME_POINTS: usize = 120;
const MAX_BATCH_SAMPLES: usize = 20;
const CIRCUIT_BREAKER_FAILURES: u32 = 3;

static PRODUCER_GENERATION: OnceLock<u64> = OnceLock::new();

fn producer_generation() -> u64 {
    *PRODUCER_GENERATION.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().max(1))
            .unwrap_or(1)
    })
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn format_observed_at_iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn next_breaker_cooldown(trip_count: u32, jitter_seed: u64) -> Duration {
    let idx = (trip_count.saturating_sub(1) as usize).min(BREAKER_BACKOFF_SECS.len() - 1);
    Duration::from_secs(BREAKER_BACKOFF_SECS[idx]) + Duration::from_millis(jitter_seed % 1000)
}

#[derive(Debug, Default, Clone)]
struct NonActiveDebounce {
    first_seen_at: Option<Instant>,
    observed_frames: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EspressoTerminationDecision {
    KeepActive,
    Terminate {
        lifecycle_state: &'static str,
        reason: &'static str,
    },
}

/// Decides whether an observed non-active espresso status frame should end
/// the live relay immediately or wait for sustained non-active confirmation.
///
/// Never terminates on silence alone — callers only invoke this when a real
/// ESP32 status frame arrived.
fn classify_espresso_non_active(
    status: &Value,
    has_extracted: bool,
    debounce: &mut NonActiveDebounce,
    now: Instant,
) -> EspressoTerminationDecision {
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let stage = status
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if state == "error" || stage == "error" {
        return EspressoTerminationDecision::Terminate {
            lifecycle_state: "aborted",
            reason: "machine_error",
        };
    }

    if matches!(state.as_str(), "done" | "finished")
        || matches!(stage.as_str(), "done" | "finished")
    {
        return EspressoTerminationDecision::Terminate {
            lifecycle_state: "completed",
            reason: "finished",
        };
    }

    if has_extracted
        && (matches!(
            stage.as_str(),
            "remove cup" | "click to purge" | "purge" | "purging"
        ) || matches!(state.as_str(), "purge" | "purging"))
    {
        return EspressoTerminationDecision::Terminate {
            lifecycle_state: "completed",
            reason: "extraction_completed",
        };
    }

    debounce.observed_frames = debounce.observed_frames.saturating_add(1);
    let first = *debounce.first_seen_at.get_or_insert(now);
    if debounce.observed_frames >= NON_ACTIVE_MIN_OBSERVATIONS
        && now.duration_since(first) >= NON_ACTIVE_DEBOUNCE
    {
        if has_extracted {
            EspressoTerminationDecision::Terminate {
                lifecycle_state: "completed",
                reason: "idle_after_extraction",
            }
        } else {
            EspressoTerminationDecision::Terminate {
                lifecycle_state: "aborted",
                reason: "aborted_to_idle",
            }
        }
    } else {
        EspressoTerminationDecision::KeepActive
    }
}

#[derive(Debug, Clone)]
pub enum LiveTapEvent {
    Espresso(Value),
    PourOver(Box<PourOverLiveState>),
}

const ACTIVE_POUR_OVER_STAGES: &[&str] = &[
    "waiting_for_rig",
    "weigh_coffee",
    "ready",
    "pouring",
    "waiting",
    "drawdown",
    "paused",
];

const NON_BREW_ESPRESSO_STATES: &[&str] = &[
    "",
    "idle",
    "home",
    "purge",
    "purging",
    "click to purge",
    "remove cup",
    "done",
    "finished",
    "error",
    "booting",
    "updating",
];

/// Activates an espresso live relay as soon as a brew begins — including
/// initial piston retraction (`retracting`, `starting...`, `closing valve`,
/// `heating`, `preheating`, `Pour water and click to continue`, and
/// `click to start` while heated and waiting up to 10+ minutes to pull) so
/// the persistent bottom "Live Brew" pill never disappears before the shot.
pub fn is_active_espresso_status(status: &Value) -> bool {
    if status
        .get("extracting")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let stage = status
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if NON_BREW_ESPRESSO_STATES.contains(&state.as_str()) {
        return false;
    }
    if state == "brewing" {
        return !NON_BREW_ESPRESSO_STATES.contains(&stage.as_str()) || stage.is_empty();
    }
    state.contains("retract") || stage.contains("retract")
}

pub fn is_active_pour_over_stage(snap: &PourOverLiveState) -> bool {
    if !snap.active {
        return false;
    }
    let stage = snap.stage.trim().to_ascii_lowercase();
    ACTIVE_POUR_OVER_STAGES.contains(&stage.as_str())
}

fn json_f64(obj: &Value, key: &str) -> f64 {
    obj.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn opt_json_f64(obj: &Value, key: &str) -> Option<f64> {
    obj.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
}

fn push_ring_decimated(ring: &mut Vec<Value>, sample: Value) {
    if ring.len() >= MAX_RING_SAMPLES {
        // Decimate in place (keep every 2nd point) so late joiners see the entire
        // brew from t=0 in bounded memory instead of evicting the start.
        let mut idx = 0usize;
        ring.retain(|_| {
            let keep = idx.is_multiple_of(2);
            idx += 1;
            keep
        });
    }
    ring.push(sample);
}

fn downsample_values(points: &[Value], max_points: usize) -> Vec<Value> {
    if points.len() <= max_points {
        return points.to_vec();
    }
    let stride = points.len().div_ceil(max_points);
    let mut out = Vec::with_capacity(max_points + 1);
    let mut i = 0;
    while i < points.len() {
        out.push(points[i].clone());
        i += stride;
    }
    if let Some(last) = points.last()
        && out.last() != Some(last)
    {
        out.push(last.clone());
    }
    out
}

/// Handle to an active direct Supabase Realtime WebSocket stream for one brew.
#[derive(Debug)]
struct DirectWsHandle {
    stream_topic: String,
    tx: mpsc::Sender<String>,
    alive: Arc<AtomicBool>,
}

impl DirectWsHandle {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && !self.tx.is_closed()
    }

    fn try_broadcast(&self, payload: &Value, seq: u64) -> bool {
        if !self.is_alive() {
            return false;
        }
        let frame = json!({
            "topic": format!("realtime:{}", self.stream_topic),
            "event": "broadcast",
            "payload": {
                "type": "broadcast",
                "event": "live_brew",
                "payload": payload,
            },
            "ref": seq.to_string(),
        });
        let Ok(text) = serde_json::to_string(&frame) else {
            return false;
        };
        self.tx.try_send(text).is_ok()
    }
}

/// Optional metadata sent on initial `open_stream` so Community can send a
/// single push notification when a shot starts heating.
#[derive(Debug, Clone)]
struct OpenStreamNotifyMeta {
    profile_name: String,
    target_temp_c: Option<f64>,
    current_temp_c: Option<f64>,
    stage_name: Option<String>,
}

/// Spawns a completely non-blocking background handshake to mint an ephemeral
/// 256-bit `streamTopic` and connect directly to Supabase Realtime over WSS.
fn spawn_direct_ws_opener(
    app: Arc<App>,
    session_id: String,
    brew_type: &'static str,
    notify_meta: Option<OpenStreamNotifyMeta>,
) -> watch::Receiver<Option<DirectWsHandle>> {
    let (ready_tx, ready_rx) = watch::channel(None);
    tokio::spawn(async move {
        let Some((api_base, token, _machine_name, _serial)) =
            app.community.live_relay_credentials(&app).await
        else {
            return;
        };
        let url = format!("{api_base}/api/machine-uploads/v1/live-state");
        let mut open_body = json!({
            "action": "open_stream",
            "sessionId": session_id,
            "brewType": brew_type,
        });
        if let (Some(meta), Some(obj)) = (notify_meta, open_body.as_object_mut()) {
            obj.insert("notify".into(), json!(true));
            obj.insert("profileName".into(), json!(meta.profile_name));
            if let Some(t) = meta.target_temp_c {
                obj.insert("targetTempC".into(), json!(t));
            }
            if let Some(c) = meta.current_temp_c {
                obj.insert("currentTempC".into(), json!(c));
            }
            if let Some(stage) = meta.stage_name {
                obj.insert("stageName".into(), json!(stage));
            }
        }
        let Ok(body_bytes) = serde_json::to_vec(&open_body) else {
            return;
        };
        let resp = match tokio::time::timeout(
            SEND_TIMEOUT,
            app.community
                .http_client()
                .post(url)
                .bearer_auth(&token)
                .header("Content-Type", "application/json")
                .body(body_bytes)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) if r.status().is_success() => r,
            _ => return,
        };
        let Ok(resp_bytes) = resp.bytes().await else {
            return;
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&resp_bytes) else {
            return;
        };
        let (Some(ws_url), Some(stream_topic)) = (
            parsed.get("wsUrl").and_then(Value::as_str),
            parsed.get("streamTopic").and_then(Value::as_str),
        ) else {
            return;
        };
        let ws_url = ws_url.to_string();
        let stream_topic = stream_topic.to_string();

        let Ok(Ok((mut ws_stream, _))) = tokio::time::timeout(
            WS_CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(&ws_url),
        )
        .await
        else {
            tracing::debug!("Direct live WebSocket connect failed; keeping HTTP fallback");
            return;
        };

        // Join the ephemeral Phoenix Broadcast channel (`vsn=1.0.0` JSON frame).
        let join_frame = json!({
            "topic": format!("realtime:{stream_topic}"),
            "event": "phx_join",
            "payload": {
                "config": {
                    "broadcast": { "ack": false, "self": false },
                    "presence": { "key": "" },
                    "private": false,
                }
            },
            "ref": "join-1",
        });
        let Ok(join_text) = serde_json::to_string(&join_frame) else {
            return;
        };
        if tokio::time::timeout(
            WS_CONNECT_TIMEOUT,
            ws_stream.send(Message::Text(join_text.into())),
        )
        .await
        .is_err()
        {
            return;
        }

        // Wait up to 2 s for `phx_reply` status == "ok".
        let mut joined = false;
        let deadline = Instant::now() + WS_CONNECT_TIMEOUT;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, ws_stream.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(&txt)
                        && msg.get("event").and_then(Value::as_str) == Some("phx_reply")
                        && msg
                            .get("payload")
                            .and_then(|p| p.get("status"))
                            .and_then(Value::as_str)
                            == Some("ok")
                    {
                        joined = true;
                        break;
                    }
                }
                Ok(Some(Ok(Message::Ping(data)))) => {
                    let _ = ws_stream.send(Message::Pong(data)).await;
                }
                _ => break,
            }
        }
        if !joined {
            tracing::debug!("Direct live WebSocket join failed; keeping HTTP fallback");
            return;
        }

        let (msg_tx, mut msg_rx) = mpsc::channel::<String>(16);
        let alive = Arc::new(AtomicBool::new(true));
        let alive_writer = alive.clone();

        tokio::spawn(async move {
            let (mut write, mut read) = ws_stream.split();
            let mut hb = tokio::time::interval(WS_HEARTBEAT_INTERVAL);
            hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut hb_seq: u64 = 0;

            loop {
                tokio::select! {
                    maybe_text = msg_rx.recv() => {
                        let Some(text) = maybe_text else {
                            let _ = write.send(Message::Close(None)).await;
                            break;
                        };
                        if tokio::time::timeout(SEND_TIMEOUT, write.send(Message::Text(text.into()))).await.is_err() {
                            break;
                        }
                    }
                    _ = hb.tick() => {
                        hb_seq += 1;
                        let ping = json!({
                            "topic": "phoenix",
                            "event": "heartbeat",
                            "payload": {},
                            "ref": format!("hb-{hb_seq}"),
                        });
                        if let Ok(text) = serde_json::to_string(&ping)
                            && tokio::time::timeout(SEND_TIMEOUT, write.send(Message::Text(text.into()))).await.is_err()
                        {
                            break;
                        }
                    }
                    incoming = read.next() => {
                        match incoming {
                            Some(Ok(Message::Ping(data))) => {
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Text(text))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&text)
                                    && matches!(
                                        v.get("event").and_then(Value::as_str),
                                        Some("phx_error" | "phx_close")
                                    )
                                {
                                    tracing::debug!("Supabase Realtime channel closed by server");
                                    break;
                                }
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                            _ => {}
                        }
                    }
                }
            }
            alive_writer.store(false, Ordering::Relaxed);
        });

        let _ = ready_tx.send(Some(DirectWsHandle {
            stream_topic,
            tx: msg_tx,
            alive,
        }));
    });
    ready_rx
}

#[derive(Debug)]
struct ActiveEspressoRelay {
    session_id: String,
    seq: u64,
    source_observed_at_ms: i64,
    profile_id: Option<String>,
    profile_name: String,
    target_weight_g: Option<f64>,
    target_temp_c: Option<f64>,
    current_temp_c: Option<f64>,
    temperature_scale: Option<&'static str>,
    heating_eta_s: Option<f64>,
    last_keyframe_temp_c: Option<f64>,
    stage_names: Vec<String>,
    last_state: String,
    last_stage_name: Option<String>,
    last_extracting: bool,
    has_extracted: bool,
    elapsed_ms: u64,
    ring: Vec<Value>,
    pending_batch: Vec<Value>,
    last_flush: Instant,
    last_keyframe: Instant,
    dirty_stage: bool,
    non_active_debounce: NonActiveDebounce,
    breaker_cooldown_until: Option<Instant>,
    ws_rx: watch::Receiver<Option<DirectWsHandle>>,
    http_in_flight: Arc<AtomicBool>,
    consecutive_failures: Arc<AtomicU32>,
    breaker_trip_count: Arc<AtomicU32>,
    breaker_tripped: Arc<AtomicBool>,
}

#[derive(Debug)]
struct ActivePourOverRelay {
    session_id: String,
    seq: u64,
    source_observed_at_ms: i64,
    last_state: PourOverLiveState,
    ring: Vec<Value>,
    pending_batch: Vec<Value>,
    last_flush: Instant,
    last_keyframe: Instant,
    dirty_stage: bool,
    breaker_cooldown_until: Option<Instant>,
    ws_rx: watch::Receiver<Option<DirectWsHandle>>,
    http_in_flight: Arc<AtomicBool>,
    consecutive_failures: Arc<AtomicU32>,
    breaker_trip_count: Arc<AtomicU32>,
    breaker_tripped: Arc<AtomicBool>,
}

fn read_loaded_profile_hints(app: &App) -> (Option<f64>, Option<f64>, Vec<String>) {
    let Some(entry) = app.profiles.last_profile() else {
        return (None, None, Vec::new());
    };
    let Some(profile) = entry.get("profile") else {
        return (None, None, Vec::new());
    };
    let target_weight = opt_json_f64(profile, "final_weight");
    let target_temp = opt_json_f64(profile, "temperature");
    let stage_names = profile
        .get("stages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("name").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(24)
                .collect()
        })
        .unwrap_or_default();
    (target_weight, target_temp, stage_names)
}

fn valid_temp_c(v: f64) -> Option<f64> {
    (v.is_finite() && v > 0.0 && v < 150.0).then_some(v)
}

fn active_temperature_scale(app: &App) -> Option<&'static str> {
    let esp_scale = app
        .machine
        .esp_info()
        .and_then(|info| info.temperature_scale);
    let raw = esp_scale.or_else(|| {
        app.config.get_str(
            crate::config::keys::USER,
            crate::config::keys::TEMPERATURE_SCALE,
        )
    });
    match raw.as_deref() {
        Some(crate::config::TEMPERATURE_SCALE_PRECISE) => {
            Some(crate::config::TEMPERATURE_SCALE_PRECISE)
        }
        Some(crate::config::TEMPERATURE_SCALE_CLASSIC) => {
            Some(crate::config::TEMPERATURE_SCALE_CLASSIC)
        }
        _ => None,
    }
}

/// Resolve the brew temperature that matches what the Dial displays for the
/// machine's active `temperature_scale` (`"precise"` or `"classic"`), falling
/// back to the legacy `ShotData.temperature` (`sensors.t`) on older ESP
/// firmware where `t_precise`/`t_classic` are `"NaN"`.
fn resolve_display_temperature_c(
    legacy_temp_c: Option<f64>,
    sensors: Option<&esp::SensorData>,
    temperature_scale: Option<&str>,
) -> Option<f64> {
    if let Some(sensor) = sensors {
        match temperature_scale {
            Some(crate::config::TEMPERATURE_SCALE_PRECISE) => {
                if let Some(precise) = sensor.precise_temp.as_f64().and_then(valid_temp_c) {
                    return Some(precise);
                }
            }
            Some(crate::config::TEMPERATURE_SCALE_CLASSIC) => {
                if let Some(classic) = sensor.classic_temp.as_f64().and_then(valid_temp_c) {
                    return Some(classic);
                }
            }
            _ => {}
        }
    }
    legacy_temp_c.and_then(valid_temp_c)
}

fn resolve_heating_eta_s(sensors: Option<&esp::SensorData>) -> Option<f64> {
    sensors
        .and_then(|s| s.heating_eta_s.as_f64())
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 3600.0)
}

fn build_espresso_sample(status: &Value, display_temp_c: Option<f64>) -> Value {
    let sensors = status.get("sensors").unwrap_or(&Value::Null);
    let setpoints = status.get("setpoints").unwrap_or(&Value::Null);
    let time_ms = status
        .get("time")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
        .unwrap_or(0);
    let sample_temp = display_temp_c.unwrap_or_else(|| json_f64(sensors, "t"));
    let mut sample = json!({
        "time": time_ms,
        "p": json_f64(sensors, "p"),
        "f": json_f64(sensors, "f"),
        "w": json_f64(sensors, "w"),
        "t": sample_temp,
        "g": json_f64(sensors, "g"),
    });
    if let Some(obj) = sample.as_object_mut() {
        if let Some(stage) = status.get("name").and_then(Value::as_str)
            && !stage.trim().is_empty()
        {
            obj.insert("stage".into(), json!(stage.trim()));
        }
        if let Some(sp) = opt_json_f64(setpoints, "pressure") {
            obj.insert("setpointPressure".into(), json!(sp));
        }
        if let Some(sf) = opt_json_f64(setpoints, "flow") {
            obj.insert("setpointFlow".into(), json!(sf));
        }
    }
    sample
}

async fn send_live_packet(
    http: &reqwest::Client,
    api_base: &str,
    token: &str,
    payload: &Value,
) -> bool {
    let Ok(body) = serde_json::to_vec(payload) else {
        return false;
    };
    let url = format!("{api_base}/api/machine-uploads/v1/live-state");
    let res = tokio::time::timeout(
        SEND_TIMEOUT,
        http.post(url)
            .bearer_auth(token)
            .header("Content-Type", "application/json")
            .body(body)
            .send(),
    )
    .await;
    match res {
        Ok(Ok(resp)) if resp.status().is_success() => true,
        Ok(Ok(resp)) => {
            tracing::debug!("Community live relay rejected with HTTP {}", resp.status());
            false
        }
        Ok(Err(err)) => {
            tracing::debug!("Community live relay request failed: {err}");
            false
        }
        Err(_) => {
            tracing::debug!("Community live relay timed out (>2s)");
            false
        }
    }
}

/// Non-blocking HTTP POST helper (at most 1 in-flight request per brew so the
/// telemetry select loop NEVER stalls waiting for a serverless round-trip).
#[allow(clippy::too_many_arguments)]
fn spawn_http_relay(
    app: Arc<App>,
    payload: Value,
    in_flight: Arc<AtomicBool>,
    failures: Arc<AtomicU32>,
    trip_count: Arc<AtomicU32>,
    breaker: Arc<AtomicBool>,
    label: &'static str,
    session_id: String,
) {
    if breaker.load(Ordering::Relaxed) {
        return;
    }
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        if let Some((api_base, token, _machine_name, _serial)) =
            app.community.live_relay_credentials(&app).await
        {
            if send_live_packet(app.community.http_client(), &api_base, &token, &payload).await {
                failures.store(0, Ordering::Relaxed);
                trip_count.store(0, Ordering::Relaxed);
            } else {
                let count = failures.fetch_add(1, Ordering::Relaxed) + 1;
                if count >= CIRCUIT_BREAKER_FAILURES {
                    let trips = trip_count.fetch_add(1, Ordering::Relaxed) + 1;
                    breaker.store(true, Ordering::Relaxed);
                    tracing::warn!(
                        "Community live relay circuit breaker tripped after {} failures (trip #{}, {} {})",
                        count,
                        trips,
                        label,
                        session_id
                    );
                }
            }
        }
        in_flight.store(false, Ordering::Release);
    });
}

/// Priority HTTP delivery for terminal (`ended: true`) transitions and idle
/// reconciliation. Completely independent of the telemetry circuit breaker
/// and in-flight guard, with bounded 1s -> 2s -> 4s retry backoff.
fn spawn_priority_http_relay(
    app: Arc<App>,
    payload: Value,
    label: &'static str,
    session_id: String,
) {
    tokio::spawn(async move {
        for attempt in 0..=PRIORITY_RETRY_DELAYS.len() {
            if let Some((api_base, token, _machine_name, _serial)) =
                app.community.live_relay_credentials(&app).await
                && send_live_packet(app.community.http_client(), &api_base, &token, &payload).await
            {
                return;
            }
            if let Some(delay) = PRIORITY_RETRY_DELAYS.get(attempt) {
                tokio::time::sleep(*delay).await;
            }
        }
        tracing::warn!(
            "Community priority live relay exhausted retries ({} {})",
            label,
            session_id
        );
    });
}

fn maybe_recover_breaker(
    breaker_tripped: &AtomicBool,
    consecutive_failures: &AtomicU32,
    breaker_trip_count: &AtomicU32,
    breaker_cooldown_until: &mut Option<Instant>,
    dirty_stage: &mut bool,
    now: Instant,
    jitter_seed: u64,
) {
    if !breaker_tripped.load(Ordering::Relaxed) {
        *breaker_cooldown_until = None;
        return;
    }
    match *breaker_cooldown_until {
        None => {
            let trips = breaker_trip_count.load(Ordering::Relaxed).max(1);
            *breaker_cooldown_until = Some(now + next_breaker_cooldown(trips, jitter_seed));
        }
        Some(until) if now >= until => {
            consecutive_failures.store(0, Ordering::Relaxed);
            breaker_tripped.store(false, Ordering::Relaxed);
            *breaker_cooldown_until = None;
            *dirty_stage = true;
        }
        _ => {}
    }
}

pub async fn run_live_relay(app: Arc<App>, mut rx: mpsc::Receiver<LiveTapEvent>) {
    let mut espresso: Option<ActiveEspressoRelay> = None;
    let mut pour_over: Option<ActivePourOverRelay> = None;
    let mut idle_reconcile_done = false;
    let mut last_idle_reconcile_attempt: Option<Instant> = None;
    let idle_reconcile_in_flight = Arc::new(AtomicBool::new(false));
    let idle_reconcile_succeeded = Arc::new(AtomicBool::new(false));
    let mut ticker = tokio::time::interval(WS_FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_event = rx.recv() => {
                let Some(event) = maybe_event else {
                    break;
                };
                match event {
                    LiveTapEvent::Espresso(status) => {
                        let now = Instant::now();
                        let observed_at_ms = unix_now_ms();
                        let active = is_active_espresso_status(&status);
                        if active {
                            idle_reconcile_done = true;
                            let temperature_scale = active_temperature_scale(&app);
                            let latest_sensors = app.machine.sensor_sensors();
                            let legacy_temp_c = status
                                .get("sensors")
                                .and_then(|s| opt_json_f64(s, "t"))
                                .and_then(valid_temp_c);
                            let live_temp_c = resolve_display_temperature_c(
                                legacy_temp_c,
                                latest_sensors.as_ref(),
                                temperature_scale,
                            );
                            let extracting = status.get("extracting").and_then(Value::as_bool).unwrap_or(false);
                            let heating_eta_s = if extracting {
                                None
                            } else {
                                resolve_heating_eta_s(latest_sensors.as_ref())
                            };
                            let sample = build_espresso_sample(&status, live_temp_c);
                            let elapsed_ms = sample.get("time").and_then(Value::as_u64).unwrap_or(0);
                            let profile_id = status.get("id").and_then(Value::as_str).map(String::from);
                            let profile_name = status
                                .get("loaded_profile")
                                .or_else(|| status.get("profile"))
                                .and_then(Value::as_str)
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "Espresso".into());
                            let state_str = status.get("state").and_then(Value::as_str).unwrap_or("brewing").to_string();
                            let stage_name = status.get("name").and_then(Value::as_str).map(|s| s.trim().to_string());
                            let live_target_temp_c = status
                                .get("setpoints")
                                .and_then(|s| opt_json_f64(s, "temperature"))
                                .and_then(valid_temp_c);

                            let relay = espresso.get_or_insert_with(|| {
                                let (target_weight_g, hint_target_temp_c, stage_names) = read_loaded_profile_hints(&app);
                                let resolved_target_temp = live_target_temp_c.or(hint_target_temp_c);
                                let session_id = app.community.ensure_active_espresso_brew_id();
                                let ws_rx = spawn_direct_ws_opener(
                                    app.clone(),
                                    session_id.clone(),
                                    "espresso",
                                    Some(OpenStreamNotifyMeta {
                                        profile_name: profile_name.clone(),
                                        target_temp_c: resolved_target_temp,
                                        current_temp_c: live_temp_c,
                                        stage_name: stage_name.clone(),
                                    }),
                                );
                                ActiveEspressoRelay {
                                    session_id,
                                    seq: 0,
                                    source_observed_at_ms: observed_at_ms,
                                    profile_id: profile_id.clone(),
                                    profile_name: profile_name.clone(),
                                    target_weight_g,
                                    target_temp_c: resolved_target_temp,
                                    current_temp_c: live_temp_c,
                                    temperature_scale,
                                    heating_eta_s,
                                    last_keyframe_temp_c: None,
                                    stage_names,
                                    last_state: state_str.clone(),
                                    last_stage_name: stage_name.clone(),
                                    last_extracting: extracting,
                                    has_extracted: extracting,
                                    elapsed_ms,
                                    ring: Vec::with_capacity(64),
                                    pending_batch: Vec::with_capacity(MAX_BATCH_SAMPLES),
                                    last_flush: now - PRE_EXTRACT_HTTP_INTERVAL,
                                    last_keyframe: now - PRE_EXTRACT_HTTP_INTERVAL,
                                    dirty_stage: true,
                                    non_active_debounce: NonActiveDebounce::default(),
                                    breaker_cooldown_until: None,
                                    ws_rx,
                                    http_in_flight: Arc::new(AtomicBool::new(false)),
                                    consecutive_failures: Arc::new(AtomicU32::new(0)),
                                    breaker_trip_count: Arc::new(AtomicU32::new(0)),
                                    breaker_tripped: Arc::new(AtomicBool::new(false)),
                                }
                            });

                            relay.non_active_debounce = NonActiveDebounce::default();
                            relay.source_observed_at_ms = observed_at_ms;

                            // Reset ring if a back-to-back shot restarted at time 0.
                            if let Some(prev_t) = relay.ring.last().and_then(|v| v.get("time")).and_then(Value::as_u64)
                                && elapsed_ms < prev_t
                            {
                                // Close out the previous session with ended: true before replacing it.
                                relay.seq += 1;
                                let old_ws_topic = relay
                                    .ws_rx
                                    .borrow()
                                    .as_ref()
                                    .filter(|w| w.is_alive())
                                    .map(|w| w.stream_topic.clone());
                                let (machine_name, serial) = app
                                    .community
                                    .live_relay_credentials(&app)
                                    .await
                                    .map(|(_, _, m, s)| (m, s))
                                    .unwrap_or_else(|| ("Meticulous".into(), None));
                                let end_payload = build_espresso_payload(
                                    relay,
                                    &machine_name,
                                    serial.as_deref(),
                                    old_ws_topic.as_deref(),
                                    !relay.ring.is_empty(),
                                    true,
                                    "completed",
                                    Some("back_to_back_restart"),
                                );
                                if let Some(ws) = relay.ws_rx.borrow().as_ref() {
                                    ws.try_broadcast(&end_payload, relay.seq);
                                }
                                spawn_priority_http_relay(
                                    app.clone(),
                                    end_payload,
                                    "espresso",
                                    relay.session_id.clone(),
                                );

                                relay.ring.clear();
                                relay.pending_batch.clear();
                                let next_session_id = format!("esp-{}", Uuid::new_v4());
                                app.community.set_active_espresso_brew_id(Some(next_session_id.clone()));
                                relay.session_id = next_session_id;
                                relay.seq = 0;
                                relay.has_extracted = extracting;
                                relay.ws_rx = spawn_direct_ws_opener(
                                    app.clone(),
                                    relay.session_id.clone(),
                                    "espresso",
                                    Some(OpenStreamNotifyMeta {
                                        profile_name: profile_name.clone(),
                                        target_temp_c: live_target_temp_c.or(relay.target_temp_c),
                                        current_temp_c: live_temp_c,
                                        stage_name: stage_name.clone(),
                                    }),
                                );
                                relay.consecutive_failures.store(0, Ordering::Relaxed);
                                relay.breaker_trip_count.store(0, Ordering::Relaxed);
                                relay.breaker_tripped.store(false, Ordering::Relaxed);
                                relay.breaker_cooldown_until = None;
                            }

                            let became_extracting = !relay.last_extracting && extracting;
                            let stage_changed = relay.last_state != state_str
                                || relay.last_stage_name != stage_name
                                || became_extracting;

                            if became_extracting {
                                // A long preheat/hold (5-15 min) may have closed the initial WS or
                                // tripped the HTTP breaker on a transient Wi-Fi hiccup. Always
                                // recover cleanly when extraction actually begins.
                                relay.consecutive_failures.store(0, Ordering::Relaxed);
                                relay.breaker_trip_count.store(0, Ordering::Relaxed);
                                relay.breaker_tripped.store(false, Ordering::Relaxed);
                                relay.breaker_cooldown_until = None;
                                let ws_alive = relay
                                    .ws_rx
                                    .borrow()
                                    .as_ref()
                                    .map(DirectWsHandle::is_alive)
                                    .unwrap_or(false);
                                if !ws_alive {
                                    relay.ws_rx = spawn_direct_ws_opener(
                                        app.clone(),
                                        relay.session_id.clone(),
                                        "espresso",
                                        None,
                                    );
                                }
                            }

                            relay.profile_id = profile_id;
                            relay.profile_name = profile_name;
                            if live_temp_c.is_some() {
                                relay.current_temp_c = live_temp_c;
                            }
                            relay.temperature_scale = temperature_scale;
                            relay.heating_eta_s = heating_eta_s;
                            if live_target_temp_c.is_some() {
                                relay.target_temp_c = live_target_temp_c;
                            }
                            relay.last_state = state_str;
                            relay.last_stage_name = stage_name;
                            relay.last_extracting = extracting;
                            if extracting {
                                relay.has_extracted = true;
                            }
                            relay.elapsed_ms = elapsed_ms;
                            if stage_changed {
                                relay.dirty_stage = true;
                            }

                            if extracting {
                                push_ring_decimated(&mut relay.ring, sample.clone());
                                if relay.pending_batch.len() >= MAX_BATCH_SAMPLES {
                                    relay.pending_batch.remove(0);
                                }
                                relay.pending_batch.push(sample);
                            }
                        } else if let Some(relay) = espresso.as_mut() {
                            relay.source_observed_at_ms = observed_at_ms;
                            if let EspressoTerminationDecision::Terminate {
                                lifecycle_state,
                                reason,
                            } = classify_espresso_non_active(
                                &status,
                                relay.has_extracted,
                                &mut relay.non_active_debounce,
                                now,
                            ) && let Some(mut finished) = espresso.take()
                            {
                                app.community.set_active_espresso_brew_id(None);
                                app.community.set_espresso_relay_open(false);
                                finished.seq += 1;
                                finished.source_observed_at_ms = observed_at_ms;
                                let ws_topic = finished
                                    .ws_rx
                                    .borrow()
                                    .as_ref()
                                    .filter(|w| w.is_alive())
                                    .map(|w| w.stream_topic.clone());
                                let (machine_name, serial) = app
                                    .community
                                    .live_relay_credentials(&app)
                                    .await
                                    .map(|(_, _, m, s)| (m, s))
                                    .unwrap_or_else(|| ("Meticulous".into(), None));
                                let payload = build_espresso_payload(
                                    &finished,
                                    &machine_name,
                                    serial.as_deref(),
                                    ws_topic.as_deref(),
                                    !finished.ring.is_empty(),
                                    true,
                                    lifecycle_state,
                                    Some(reason),
                                );
                                if let Some(ws) = finished.ws_rx.borrow().as_ref() {
                                    ws.try_broadcast(&payload, finished.seq);
                                }
                                spawn_priority_http_relay(
                                    app.clone(),
                                    payload,
                                    "espresso",
                                    finished.session_id.clone(),
                                );
                            }
                        } else {
                            app.community.set_active_espresso_brew_id(None);
                            app.community.set_espresso_relay_open(false);
                        }
                    }
                    LiveTapEvent::PourOver(snap) => {
                        let observed_at_ms = unix_now_ms();
                        let active = is_active_pour_over_stage(&snap);
                        if active {
                            idle_reconcile_done = true;
                            let now = Instant::now();
                            let run_id = snap
                                .run_id
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("po-{}", Uuid::new_v4()));
                            let point = json!({
                                "tMs": snap.elapsed_ms.max(0.0).round() as u64,
                                "weightG": snap.weight_g,
                                "flowGps": snap.flow_gps,
                            });

                            let needs_new = pour_over
                                .as_ref()
                                .map(|r| r.session_id != run_id)
                                .unwrap_or(true);
                            if needs_new {
                                let profile_name = if snap.profile_name.trim().is_empty() {
                                    if snap.mode == "free_pour" {
                                        "Free Pour".to_string()
                                    } else {
                                        "Pour Over".to_string()
                                    }
                                } else {
                                    snap.profile_name.trim().to_string()
                                };
                                let target_temp_c = (snap.temperature_c.is_finite()
                                    && snap.temperature_c > 0.0
                                    && snap.temperature_c < 150.0)
                                    .then_some(snap.temperature_c);
                                let ws_rx = spawn_direct_ws_opener(
                                    app.clone(),
                                    run_id.clone(),
                                    "pour_over",
                                    Some(OpenStreamNotifyMeta {
                                        profile_name,
                                        target_temp_c,
                                        current_temp_c: None,
                                        stage_name: Some(snap.stage.clone()),
                                    }),
                                );
                                pour_over = Some(ActivePourOverRelay {
                                    session_id: run_id,
                                    seq: 0,
                                    source_observed_at_ms: observed_at_ms,
                                    last_state: (*snap).clone(),
                                    ring: Vec::with_capacity(64),
                                    pending_batch: Vec::with_capacity(MAX_BATCH_SAMPLES),
                                    last_flush: now - HTTP_FLUSH_INTERVAL,
                                    last_keyframe: now - KEYFRAME_INTERVAL,
                                    dirty_stage: true,
                                    breaker_cooldown_until: None,
                                    ws_rx,
                                    http_in_flight: Arc::new(AtomicBool::new(false)),
                                    consecutive_failures: Arc::new(AtomicU32::new(0)),
                                    breaker_trip_count: Arc::new(AtomicU32::new(0)),
                                    breaker_tripped: Arc::new(AtomicBool::new(false)),
                                });
                            }
                            if let Some(relay) = pour_over.as_mut() {
                                let stage_changed = relay.last_state.stage != snap.stage;
                                let setup_milestone_changed =
                                    relay.last_state.prep_rig_settled != snap.prep_rig_settled
                                        || relay.last_state.prep_suspicious_hardware
                                            != snap.prep_suspicious_hardware
                                        || (relay.last_state.dose_g - snap.dose_g).abs() >= 0.05
                                        || relay.last_state.brewer_id != snap.brewer_id
                                        || (relay.last_state.temperature_c - snap.temperature_c)
                                            .abs()
                                            >= 0.5;
                                let entered_ready =
                                    matches!(
                                        relay.last_state.stage.as_str(),
                                        "waiting_for_rig" | "weigh_coffee"
                                    ) && snap.stage == "ready";
                                let started_pouring =
                                    relay.last_state.stage == "ready" && snap.stage == "pouring";
                                relay.source_observed_at_ms = observed_at_ms;
                                if stage_changed || setup_milestone_changed {
                                    relay.dirty_stage = true;
                                }
                                if entered_ready || started_pouring {
                                    relay.consecutive_failures.store(0, Ordering::Relaxed);
                                    relay.breaker_trip_count.store(0, Ordering::Relaxed);
                                    relay.breaker_tripped.store(false, Ordering::Relaxed);
                                    relay.breaker_cooldown_until = None;
                                    let ws_alive = relay
                                        .ws_rx
                                        .borrow()
                                        .as_ref()
                                        .map(DirectWsHandle::is_alive)
                                        .unwrap_or(false);
                                    if !ws_alive {
                                        relay.ws_rx = spawn_direct_ws_opener(
                                            app.clone(),
                                            relay.session_id.clone(),
                                            "pour_over",
                                            None,
                                        );
                                    }
                                }
                                if matches!(
                                    snap.stage.as_str(),
                                    "waiting_for_rig" | "weigh_coffee" | "ready"
                                ) {
                                    relay.ring.clear();
                                    relay.pending_batch.clear();
                                } else if matches!(snap.stage.as_str(), "pouring" | "waiting" | "drawdown") {
                                    push_ring_decimated(&mut relay.ring, point.clone());
                                    if relay.pending_batch.len() >= MAX_BATCH_SAMPLES {
                                        relay.pending_batch.remove(0);
                                    }
                                    relay.pending_batch.push(point);
                                }
                                relay.last_state = *snap;
                            }
                        } else if let Some(mut finished) = pour_over.take() {
                            let lifecycle_state = if snap.stage.eq_ignore_ascii_case("result") {
                                "completed"
                            } else {
                                "aborted"
                            };
                            let terminal_reason = if lifecycle_state == "completed" {
                                "pour_over_completed"
                            } else {
                                "pour_over_aborted"
                            };
                            finished.last_state = *snap;
                            finished.source_observed_at_ms = observed_at_ms;
                            finished.seq += 1;
                            let ws_topic = finished
                                .ws_rx
                                .borrow()
                                .as_ref()
                                .filter(|w| w.is_alive())
                                .map(|w| w.stream_topic.clone());
                            let (machine_name, serial) = app
                                .community
                                .live_relay_credentials(&app)
                                .await
                                .map(|(_, _, m, s)| (m, s))
                                .unwrap_or_else(|| ("Meticulous".into(), None));
                            let payload = build_pour_over_payload(
                                &finished,
                                &machine_name,
                                serial.as_deref(),
                                ws_topic.as_deref(),
                                true,
                                true,
                                lifecycle_state,
                                Some(terminal_reason),
                            );
                            if let Some(ws) = finished.ws_rx.borrow().as_ref() {
                                ws.try_broadcast(&payload, finished.seq);
                            }
                            spawn_priority_http_relay(
                                app.clone(),
                                payload,
                                "pour-over",
                                finished.session_id.clone(),
                            );
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                let now = Instant::now();
                if !idle_reconcile_done {
                    if espresso.is_some()
                        || pour_over.is_some()
                        || idle_reconcile_succeeded.load(Ordering::Relaxed)
                    {
                        idle_reconcile_done = true;
                    } else if !idle_reconcile_in_flight.load(Ordering::Acquire)
                        && last_idle_reconcile_attempt
                            .is_none_or(|t| now.duration_since(t) >= IDLE_RECONCILE_POLL_INTERVAL)
                        && app.machine.is_idle()
                        && !app.pour_over_session.has_active_session()
                    {
                        last_idle_reconcile_attempt = Some(now);
                        if idle_reconcile_in_flight
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                        {
                            let app_clone = app.clone();
                            let in_flight = idle_reconcile_in_flight.clone();
                            let succeeded = idle_reconcile_succeeded.clone();
                            tokio::spawn(async move {
                                if let Some((api_base, token, _machine_name, _serial)) =
                                    app_clone.community.live_relay_credentials(&app_clone).await
                                {
                                    let body = json!({
                                        "action": "idle_reconcile",
                                        "producerGeneration": producer_generation(),
                                        "sourceObservedAt": format_observed_at_iso(unix_now_ms()),
                                    });
                                    if send_live_packet(
                                        app_clone.community.http_client(),
                                        &api_base,
                                        &token,
                                        &body,
                                    )
                                    .await
                                    {
                                        succeeded.store(true, Ordering::Relaxed);
                                    }
                                }
                                in_flight.store(false, Ordering::Release);
                            });
                        }
                    }
                }

                if let Some(relay) = espresso.as_mut() {
                    maybe_recover_breaker(
                        &relay.breaker_tripped,
                        &relay.consecutive_failures,
                        &relay.breaker_trip_count,
                        &mut relay.breaker_cooldown_until,
                        &mut relay.dirty_stage,
                        now,
                        relay.seq.wrapping_add(relay.source_observed_at_ms as u64),
                    );

                    if !relay.breaker_tripped.load(Ordering::Relaxed)
                        && let Some((_api_base, _token, machine_name, serial)) =
                            app.community.live_relay_credentials(&app).await
                    {
                        let ws_topic = relay
                            .ws_rx
                            .borrow()
                            .as_ref()
                            .filter(|w| w.is_alive())
                            .map(|w| w.stream_topic.clone());
                        let interval = if !relay.last_extracting {
                            if ws_topic.is_some() {
                                PRE_EXTRACT_WS_INTERVAL
                            } else {
                                PRE_EXTRACT_HTTP_INTERVAL
                            }
                        } else if ws_topic.is_some() {
                            WS_FLUSH_INTERVAL
                        } else {
                            HTTP_FLUSH_INTERVAL
                        };
                        let keyframe_interval = if !relay.last_extracting {
                            PRE_EXTRACT_HTTP_INTERVAL
                        } else {
                            KEYFRAME_INTERVAL
                        };
                        let pre_extract_temp_crossed = !relay.last_extracting
                            && now.duration_since(relay.last_keyframe)
                                >= PRE_EXTRACT_TEMP_HTTP_MIN_INTERVAL
                            && match (relay.current_temp_c, relay.last_keyframe_temp_c) {
                                (Some(cur), Some(prev)) => {
                                    (cur - prev).abs() >= PRE_EXTRACT_TEMP_HTTP_DELTA_C
                                }
                                (Some(_), None) => true,
                                _ => false,
                            };
                        if relay.dirty_stage
                            || pre_extract_temp_crossed
                            || now.duration_since(relay.last_flush) >= interval
                        {
                            relay.seq += 1;
                            let include_keyframe = relay.seq == 1
                                || relay.dirty_stage
                                || pre_extract_temp_crossed
                                || now.duration_since(relay.last_keyframe) >= keyframe_interval;
                            let payload = build_espresso_payload(
                                relay,
                                &machine_name,
                                serial.as_deref(),
                                ws_topic.as_deref(),
                                include_keyframe,
                                false,
                                "active",
                                None,
                            );
                            relay.pending_batch.clear();
                            relay.dirty_stage = false;
                            relay.last_flush = now;
                            if include_keyframe {
                                relay.last_keyframe = now;
                                relay.last_keyframe_temp_c = relay.current_temp_c;
                            }

                            let sent_over_ws = relay
                                .ws_rx
                                .borrow()
                                .as_ref()
                                .map(|ws| ws.try_broadcast(&payload, relay.seq))
                                .unwrap_or(false);

                            // When direct WS is live, only send 1 lightweight HTTP keyframe every 3 s
                            // (or 5 s keepalive during pre-extraction) on private `live-brew:<userId>`
                            // so mid-shot joiners pick up `streamTopic` and durable checkpoints stay fresh.
                            if !sent_over_ws || include_keyframe {
                                spawn_http_relay(
                                    app.clone(),
                                    payload,
                                    relay.http_in_flight.clone(),
                                    relay.consecutive_failures.clone(),
                                    relay.breaker_trip_count.clone(),
                                    relay.breaker_tripped.clone(),
                                    "espresso",
                                    relay.session_id.clone(),
                                );
                            }
                        }
                    }
                }

                if pour_over.is_some()
                    && app.community.take_pour_over_terminal_pending()
                    && let Some(mut finished) = pour_over.take()
                {
                    let latest = app.pour_over_session.snapshot();
                    let lifecycle_state = if latest.stage.eq_ignore_ascii_case("result") {
                        "completed"
                    } else {
                        "aborted"
                    };
                    finished.last_state = latest;
                    finished.seq += 1;
                    finished.source_observed_at_ms = unix_now_ms();
                    let ws_topic = finished
                        .ws_rx
                        .borrow()
                        .as_ref()
                        .filter(|w| w.is_alive())
                        .map(|w| w.stream_topic.clone());
                    let (machine_name, serial) = app
                        .community
                        .live_relay_credentials(&app)
                        .await
                        .map(|(_, _, m, s)| (m, s))
                        .unwrap_or_else(|| ("Meticulous".into(), None));
                    let payload = build_pour_over_payload(
                        &finished,
                        &machine_name,
                        serial.as_deref(),
                        ws_topic.as_deref(),
                        !finished.ring.is_empty(),
                        true,
                        lifecycle_state,
                        Some("reconciled_inactive_session"),
                    );
                    if let Some(ws) = finished.ws_rx.borrow().as_ref() {
                        ws.try_broadcast(&payload, finished.seq);
                    }
                    spawn_priority_http_relay(
                        app.clone(),
                        payload,
                        "pour-over",
                        finished.session_id.clone(),
                    );
                }

                if let Some(relay) = pour_over.as_mut() {
                    maybe_recover_breaker(
                        &relay.breaker_tripped,
                        &relay.consecutive_failures,
                        &relay.breaker_trip_count,
                        &mut relay.breaker_cooldown_until,
                        &mut relay.dirty_stage,
                        now,
                        relay.seq.wrapping_add(relay.source_observed_at_ms as u64),
                    );

                    if !relay.breaker_tripped.load(Ordering::Relaxed)
                        && let Some((_api_base, _token, machine_name, serial)) =
                            app.community.live_relay_credentials(&app).await
                    {
                        let ws_topic = relay
                            .ws_rx
                            .borrow()
                            .as_ref()
                            .filter(|w| w.is_alive())
                            .map(|w| w.stream_topic.clone());
                        let interval = if ws_topic.is_some() { WS_FLUSH_INTERVAL } else { HTTP_FLUSH_INTERVAL };
                        if relay.dirty_stage || now.duration_since(relay.last_flush) >= interval {
                            relay.seq += 1;
                            let include_keyframe = relay.seq == 1
                                || relay.dirty_stage
                                || now.duration_since(relay.last_keyframe) >= KEYFRAME_INTERVAL;
                            let payload = build_pour_over_payload(
                                relay,
                                &machine_name,
                                serial.as_deref(),
                                ws_topic.as_deref(),
                                include_keyframe,
                                false,
                                "active",
                                None,
                            );
                            relay.pending_batch.clear();
                            relay.dirty_stage = false;
                            relay.last_flush = now;
                            if include_keyframe {
                                relay.last_keyframe = now;
                            }

                            let sent_over_ws = relay
                                .ws_rx
                                .borrow()
                                .as_ref()
                                .map(|ws| ws.try_broadcast(&payload, relay.seq))
                                .unwrap_or(false);

                            if !sent_over_ws || include_keyframe {
                                spawn_http_relay(
                                    app.clone(),
                                    payload,
                                    relay.http_in_flight.clone(),
                                    relay.consecutive_failures.clone(),
                                    relay.breaker_trip_count.clone(),
                                    relay.breaker_tripped.clone(),
                                    "pour-over",
                                    relay.session_id.clone(),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_espresso_payload(
    relay: &ActiveEspressoRelay,
    machine_name: &str,
    serial: Option<&str>,
    stream_topic: Option<&str>,
    include_keyframe: bool,
    ended: bool,
    lifecycle_state: &str,
    terminal_reason: Option<&str>,
) -> Value {
    let mut meta = json!({
        "profileId": relay.profile_id,
        "profileName": relay.profile_name,
        "targetWeightG": relay.target_weight_g,
        "targetTempC": relay.target_temp_c,
        "currentTempC": relay.current_temp_c,
        "stageNames": relay.stage_names,
        "state": relay.last_state,
        "stageName": relay.last_stage_name,
        "extracting": relay.last_extracting,
    });
    if let Some(meta_obj) = meta.as_object_mut() {
        if let Some(scale) = relay.temperature_scale {
            meta_obj.insert("temperatureScale".into(), json!(scale));
        }
        if let Some(eta_s) = relay.heating_eta_s {
            meta_obj.insert("heatingEtaS".into(), json!(eta_s));
        }
    }
    let mut esp = json!({
        "meta": meta,
        "samples": relay.pending_batch,
    });
    if include_keyframe
        && !relay.ring.is_empty()
        && let Some(obj) = esp.as_object_mut()
    {
        obj.insert(
            "keyframe".into(),
            json!(downsample_values(&relay.ring, MAX_KEYFRAME_POINTS)),
        );
    }
    let mut root = json!({
        "v": 1,
        "brewType": "espresso",
        "sessionId": relay.session_id,
        "seq": relay.seq,
        "producerGeneration": producer_generation(),
        "sourceObservedAt": format_observed_at_iso(relay.source_observed_at_ms),
        "lifecycleState": lifecycle_state,
        "elapsedMs": relay.elapsed_ms,
        "machineName": machine_name,
        "machineSerial": serial,
        "ended": ended,
        "espresso": esp,
    });
    if let Some(obj) = root.as_object_mut() {
        if let Some(topic) = stream_topic {
            obj.insert("streamTopic".into(), json!(topic));
        }
        if let Some(reason) = terminal_reason {
            obj.insert("terminalReason".into(), json!(reason));
        }
    }
    root
}

#[allow(clippy::too_many_arguments)]
fn build_pour_over_payload(
    relay: &ActivePourOverRelay,
    machine_name: &str,
    serial: Option<&str>,
    stream_topic: Option<&str>,
    include_keyframe: bool,
    ended: bool,
    lifecycle_state: &str,
    terminal_reason: Option<&str>,
) -> Value {
    let mut po = json!({
        "state": relay.last_state,
        "samples": relay.pending_batch,
    });
    if include_keyframe
        && !relay.ring.is_empty()
        && let Some(obj) = po.as_object_mut()
    {
        obj.insert(
            "keyframe".into(),
            json!(downsample_values(&relay.ring, MAX_KEYFRAME_POINTS)),
        );
    }
    let mut root = json!({
        "v": 1,
        "brewType": "pour_over",
        "sessionId": relay.session_id,
        "seq": relay.seq,
        "producerGeneration": producer_generation(),
        "sourceObservedAt": format_observed_at_iso(relay.source_observed_at_ms),
        "lifecycleState": lifecycle_state,
        "elapsedMs": relay.last_state.elapsed_ms.max(0.0).round() as u64,
        "machineName": machine_name,
        "machineSerial": serial,
        "ended": ended,
        "pourOver": po,
    });
    if let Some(obj) = root.as_object_mut() {
        if let Some(topic) = stream_topic {
            obj.insert("streamTopic".into(), json!(topic));
        }
        if let Some(reason) = terminal_reason {
            obj.insert("terminalReason".into(), json!(reason));
        }
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn espresso_allowlist_activates_on_retraction_and_extraction_while_ignoring_idle_and_purge() {
        assert!(!is_active_espresso_status(
            &json!({"state": "idle", "extracting": false, "name": "idle"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "purge", "extracting": false, "name": "purge"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "home", "extracting": false, "name": "home"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "remove cup"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "click to purge"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "starting..."})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "heating"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "Pour water and click to continue"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "click to start"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "Preheating"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "Retracting"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": true, "name": "Fill"})
        ));
        assert!(is_active_espresso_status(
            &json!({"state": "brewing", "extracting": true, "name": "Infusion"})
        ));
    }

    #[test]
    fn pour_over_allowlist_activates_on_setup_through_brew_and_ignores_idle_or_result() {
        let mut snap = PourOverLiveState::idle();
        assert!(!is_active_pour_over_stage(&snap));
        snap.active = true;
        snap.stage = "waiting_for_rig".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "weigh_coffee".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "ready".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "pouring".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "drawdown".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "result".into();
        assert!(!is_active_pour_over_stage(&snap));
        snap.stage = "idle".into();
        assert!(!is_active_pour_over_stage(&snap));
    }

    #[test]
    fn keyframe_downsampling_bounds_points_and_keeps_endpoints() {
        let pts: Vec<Value> = (0..250).map(|i| json!({"time": i * 100})).collect();
        let sampled = downsample_values(&pts, 120);
        assert!(sampled.len() <= 121);
        assert_eq!(sampled.first(), pts.first());
        assert_eq!(sampled.last(), pts.last());
    }

    #[test]
    fn transient_idle_glitch_during_preheat_does_not_terminate_session() {
        let mut debounce = NonActiveDebounce::default();
        let t0 = Instant::now();
        let idle = json!({"state": "idle", "extracting": false, "name": "idle"});

        // Single glitch frame must keep the session active.
        assert_eq!(
            classify_espresso_non_active(&idle, false, &mut debounce, t0),
            EspressoTerminationDecision::KeepActive
        );
        // Second frame within 2.5s must still keep active.
        assert_eq!(
            classify_espresso_non_active(
                &idle,
                false,
                &mut debounce,
                t0 + Duration::from_millis(2500)
            ),
            EspressoTerminationDecision::KeepActive
        );
        // Sustained non-active frame at >= 3s terminates as aborted pre-extraction.
        assert_eq!(
            classify_espresso_non_active(&idle, false, &mut debounce, t0 + Duration::from_secs(3)),
            EspressoTerminationDecision::Terminate {
                lifecycle_state: "aborted",
                reason: "aborted_to_idle",
            }
        );
    }

    #[test]
    fn explicit_remove_cup_after_extraction_terminates_immediately_as_completed() {
        let mut debounce = NonActiveDebounce::default();
        let t0 = Instant::now();
        let remove_cup = json!({"state": "brewing", "extracting": false, "name": "remove cup"});

        assert_eq!(
            classify_espresso_non_active(&remove_cup, true, &mut debounce, t0),
            EspressoTerminationDecision::Terminate {
                lifecycle_state: "completed",
                reason: "extraction_completed",
            }
        );
    }

    #[test]
    fn explicit_error_terminates_immediately_as_aborted() {
        let mut debounce = NonActiveDebounce::default();
        let t0 = Instant::now();
        let err = json!({"state": "error", "extracting": false, "name": "error"});

        assert_eq!(
            classify_espresso_non_active(&err, false, &mut debounce, t0),
            EspressoTerminationDecision::Terminate {
                lifecycle_state: "aborted",
                reason: "machine_error",
            }
        );
    }

    #[test]
    fn breaker_cooldown_is_bounded_between_2s_and_9s() {
        assert_eq!(next_breaker_cooldown(1, 0), Duration::from_secs(2));
        assert_eq!(next_breaker_cooldown(2, 500), Duration::from_millis(4500));
        assert_eq!(next_breaker_cooldown(3, 999), Duration::from_millis(8999));
        assert_eq!(next_breaker_cooldown(10, 250), Duration::from_millis(8250));
    }

    #[test]
    fn espresso_payload_preserves_source_observed_timestamp_and_generation() {
        let (_tx, ws_rx) = watch::channel(None);
        let now = Instant::now();
        let relay = ActiveEspressoRelay {
            session_id: "esp-test-1".into(),
            seq: 7,
            source_observed_at_ms: 1_750_000_000_123,
            profile_id: Some("prof-1".into()),
            profile_name: "Light Roast".into(),
            target_weight_g: Some(40.0),
            target_temp_c: Some(92.0),
            current_temp_c: Some(91.5),
            temperature_scale: Some("precise"),
            heating_eta_s: Some(18.5),
            last_keyframe_temp_c: Some(91.0),
            stage_names: vec!["Fill".into(), "Bloom".into()],
            last_state: "brewing".into(),
            last_stage_name: Some("click to start".into()),
            last_extracting: false,
            has_extracted: false,
            elapsed_ms: 0,
            ring: Vec::new(),
            pending_batch: Vec::new(),
            last_flush: now,
            last_keyframe: now,
            dirty_stage: false,
            non_active_debounce: NonActiveDebounce::default(),
            breaker_cooldown_until: None,
            ws_rx,
            http_in_flight: Arc::new(AtomicBool::new(false)),
            consecutive_failures: Arc::new(AtomicU32::new(0)),
            breaker_trip_count: Arc::new(AtomicU32::new(0)),
            breaker_tripped: Arc::new(AtomicBool::new(false)),
        };

        let payload = build_espresso_payload(
            &relay,
            "Meticulous",
            None,
            None,
            true,
            false,
            "active",
            None,
        );
        assert_eq!(
            payload["sourceObservedAt"],
            json!("2025-06-15T15:06:40.123Z")
        );
        assert_eq!(payload["lifecycleState"], json!("active"));
        assert!(payload["producerGeneration"].as_u64().unwrap_or(0) > 0);
        assert!(payload.get("terminalReason").is_none());
        assert_eq!(
            payload["espresso"]["meta"]["temperatureScale"],
            json!("precise")
        );
        assert_eq!(payload["espresso"]["meta"]["heatingEtaS"], json!(18.5));
    }

    #[test]
    fn display_temperature_honors_active_scale_and_falls_back_on_legacy_firmware() {
        let sensors = esp::SensorData {
            precise_temp: esp::PyNum::Float(87.6),
            classic_temp: esp::PyNum::Float(92.1),
            ..Default::default()
        };

        assert_eq!(
            resolve_display_temperature_c(Some(92.4), Some(&sensors), Some("precise")),
            Some(87.6)
        );
        assert_eq!(
            resolve_display_temperature_c(Some(92.4), Some(&sensors), Some("classic")),
            Some(92.1)
        );
        assert_eq!(
            resolve_display_temperature_c(Some(92.4), Some(&sensors), None),
            Some(92.4)
        );

        let legacy_sensors = esp::SensorData::default(); // precise/classic default to NanString
        assert_eq!(
            resolve_display_temperature_c(Some(92.4), Some(&legacy_sensors), Some("precise")),
            Some(92.4)
        );
        assert_eq!(
            resolve_display_temperature_c(Some(92.4), None, Some("precise")),
            Some(92.4)
        );
    }

    #[test]
    fn espresso_sample_uses_resolved_display_temperature() {
        let status = json!({
            "time": 1200,
            "name": "Infusion",
            "sensors": { "p": 8.5, "f": 1.2, "w": 5.4, "t": 93.2, "g": 1.1 },
        });
        let sample = build_espresso_sample(&status, Some(88.4));
        assert_eq!(sample["t"], json!(88.4));
        assert_eq!(sample["p"], json!(8.5));

        let fallback = build_espresso_sample(&status, None);
        assert_eq!(fallback["t"], json!(93.2));
    }

    /// 1. **Customer/Dial regression prevented:** late-joining live viewers
    ///    must still see the start of a long brew rather than having early
    ///    samples evicted.
    /// 2. **Expected-value source:** `push_ring_decimated` and `MAX_RING_SAMPLES`.
    /// 3. **Bug caught:** evicting t=0 or exceeding `MAX_RING_SAMPLES`.
    #[test]
    fn push_ring_decimated_preserves_start_and_bounds_length() {
        let mut ring = Vec::new();
        for i in 0..=MAX_RING_SAMPLES {
            push_ring_decimated(&mut ring, json!({"t": i}));
        }
        assert_eq!(ring.len(), MAX_RING_SAMPLES / 2 + 1);
        assert_eq!(ring.first().unwrap()["t"], json!(0));
        assert_eq!(ring.last().unwrap()["t"], json!(MAX_RING_SAMPLES));
    }
}
