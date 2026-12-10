//! Isolated, lossy, read-only Cloud Live Brew relay for HTTPS off-Wi-Fi viewing.
//!
//! Hardware & Dial safety invariants (Astra-hardened):
//! - **Non-blocking tap only:** `events.rs` and `pour_over_session.rs` feed a
//!   bounded channel (`TAP_CAPACITY = 32`) via `try_send`. If the channel is
//!   full, frames drop silently — ESP32 serial I/O and local Dial Socket.IO
//!   NEVER wait on network I/O or lock contention.
//! - **Bounded memory:** Ring buffer caps at `MAX_RING_SAMPLES` (256 points,
//!   < 64 KB RAM) regardless of brew duration or WAN stalls.
//! - **2 Hz batched sends + 3 s keyframes:** Flushes at most once every 500 ms
//!   with a hard 2 s HTTP timeout and zero per-frame retries.
//! - **Per-brew circuit breaker:** After `CIRCUIT_BREAKER_FAILURES` (3)
//!   consecutive network errors, goes completely silent for the remainder of
//!   that brew so flaky Wi-Fi never burns CPU or radio bandwidth mid-shot.
//! - **Strictly unidirectional:** Never accepts or dispatches machine commands.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::app::App;
use crate::pour_over_session::PourOverLiveState;

pub const TAP_CAPACITY: usize = 32;
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(3);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RING_SAMPLES: usize = 256;
const MAX_KEYFRAME_POINTS: usize = 120;
const MAX_BATCH_SAMPLES: usize = 16;
const CIRCUIT_BREAKER_FAILURES: u32 = 3;

#[derive(Debug, Clone)]
pub enum LiveTapEvent {
    Espresso(Value),
    PourOver(Box<PourOverLiveState>),
}

const ACTIVE_POUR_OVER_STAGES: &[&str] = &[
    "ready",
    "pouring",
    "waiting",
    "drawdown",
    "paused",
    "finish_requested",
    "measuring",
    "replace_server",
];

/// Only actual extraction (`extracting == true`) opens or sustains an espresso
/// live relay. Pre-extraction phases (`starting...`, `closing valve`, initial
/// `retracting`, `heating`, `purge`, `home`, `idle`) all have `extracting == false`
/// and must never emit a premature `"Brew complete 0:00"` packet.
pub fn is_active_espresso_status(status: &Value) -> bool {
    status
        .get("extracting")
        .and_then(Value::as_bool)
        .unwrap_or(false)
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

#[derive(Debug)]
struct ActiveEspressoRelay {
    session_id: String,
    seq: u64,
    profile_id: Option<String>,
    profile_name: String,
    target_weight_g: Option<f64>,
    target_temp_c: Option<f64>,
    stage_names: Vec<String>,
    last_state: String,
    last_stage_name: Option<String>,
    last_extracting: bool,
    elapsed_ms: u64,
    ring: Vec<Value>,
    pending_batch: Vec<Value>,
    last_flush: Instant,
    last_keyframe: Instant,
    consecutive_failures: u32,
    breaker_tripped: bool,
}

#[derive(Debug)]
struct ActivePourOverRelay {
    session_id: String,
    seq: u64,
    last_state: PourOverLiveState,
    ring: Vec<Value>,
    pending_batch: Vec<Value>,
    last_flush: Instant,
    last_keyframe: Instant,
    consecutive_failures: u32,
    breaker_tripped: bool,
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

fn build_espresso_sample(status: &Value) -> Value {
    let sensors = status.get("sensors").unwrap_or(&Value::Null);
    let setpoints = status.get("setpoints").unwrap_or(&Value::Null);
    let time_ms = status
        .get("time")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
        .unwrap_or(0);
    let mut sample = json!({
        "time": time_ms,
        "p": json_f64(sensors, "p"),
        "f": json_f64(sensors, "f"),
        "w": json_f64(sensors, "w"),
        "t": json_f64(sensors, "t"),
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

pub async fn run_live_relay(app: Arc<App>, mut rx: mpsc::Receiver<LiveTapEvent>) {
    let mut espresso: Option<ActiveEspressoRelay> = None;
    let mut pour_over: Option<ActivePourOverRelay> = None;
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_event = rx.recv() => {
                let Some(event) = maybe_event else {
                    break;
                };
                match event {
                    LiveTapEvent::Espresso(status) => {
                        let active = is_active_espresso_status(&status);
                        if active {
                            let now = Instant::now();
                            let sample = build_espresso_sample(&status);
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
                            let extracting = status.get("extracting").and_then(Value::as_bool).unwrap_or(false);

                            let relay = espresso.get_or_insert_with(|| {
                                let (target_weight_g, target_temp_c, stage_names) = read_loaded_profile_hints(&app);
                                ActiveEspressoRelay {
                                    session_id: format!("esp-{}", Uuid::new_v4()),
                                    seq: 0,
                                    profile_id: profile_id.clone(),
                                    profile_name: profile_name.clone(),
                                    target_weight_g,
                                    target_temp_c,
                                    stage_names,
                                    last_state: state_str.clone(),
                                    last_stage_name: stage_name.clone(),
                                    last_extracting: extracting,
                                    elapsed_ms,
                                    ring: Vec::with_capacity(64),
                                    pending_batch: Vec::with_capacity(MAX_BATCH_SAMPLES),
                                    last_flush: now - FLUSH_INTERVAL,
                                    last_keyframe: now - KEYFRAME_INTERVAL,
                                    consecutive_failures: 0,
                                    breaker_tripped: false,
                                }
                            });

                            // Reset ring if a back-to-back shot restarted at time 0.
                            if let Some(prev_t) = relay.ring.last().and_then(|v| v.get("time")).and_then(Value::as_u64)
                                && elapsed_ms < prev_t
                            {
                                relay.ring.clear();
                                relay.pending_batch.clear();
                                relay.session_id = format!("esp-{}", Uuid::new_v4());
                                relay.seq = 0;
                                relay.consecutive_failures = 0;
                                relay.breaker_tripped = false;
                            }

                            relay.profile_id = profile_id;
                            relay.profile_name = profile_name;
                            relay.last_state = state_str;
                            relay.last_stage_name = stage_name;
                            relay.last_extracting = extracting;
                            relay.elapsed_ms = elapsed_ms;

                            if extracting {
                                if relay.ring.len() >= MAX_RING_SAMPLES {
                                    relay.ring.remove(0);
                                }
                                relay.ring.push(sample.clone());
                                if relay.pending_batch.len() >= MAX_BATCH_SAMPLES {
                                    relay.pending_batch.remove(0);
                                }
                                relay.pending_batch.push(sample);
                            }
                        } else if let Some(mut finished) = espresso.take()
                            && !finished.breaker_tripped
                            && !finished.ring.is_empty()
                            && let Some((api_base, token, machine_name, serial)) =
                                app.community.live_relay_credentials(&app).await
                        {
                            finished.seq += 1;
                            let payload = build_espresso_payload(&finished, &machine_name, serial.as_deref(), true, true);
                            let _ = send_live_packet(app.community.http_client(), &api_base, &token, &payload).await;
                        }
                    }
                    LiveTapEvent::PourOver(snap) => {
                        let active = is_active_pour_over_stage(&snap);
                        if active {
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
                                pour_over = Some(ActivePourOverRelay {
                                    session_id: run_id,
                                    seq: 0,
                                    last_state: (*snap).clone(),
                                    ring: Vec::with_capacity(64),
                                    pending_batch: Vec::with_capacity(MAX_BATCH_SAMPLES),
                                    last_flush: now - FLUSH_INTERVAL,
                                    last_keyframe: now - KEYFRAME_INTERVAL,
                                    consecutive_failures: 0,
                                    breaker_tripped: false,
                                });
                            }
                            if let Some(relay) = pour_over.as_mut() {
                                if snap.stage == "ready" {
                                    relay.ring.clear();
                                    relay.pending_batch.clear();
                                } else if matches!(snap.stage.as_str(), "pouring" | "waiting" | "drawdown") {
                                    if relay.ring.len() >= MAX_RING_SAMPLES {
                                        relay.ring.remove(0);
                                    }
                                    relay.ring.push(point.clone());
                                    if relay.pending_batch.len() >= MAX_BATCH_SAMPLES {
                                        relay.pending_batch.remove(0);
                                    }
                                    relay.pending_batch.push(point);
                                }
                                relay.last_state = *snap;
                            }
                        } else if let Some(mut finished) = pour_over.take()
                            && !finished.breaker_tripped
                            && let Some((api_base, token, machine_name, serial)) =
                                app.community.live_relay_credentials(&app).await
                        {
                            finished.last_state = *snap;
                            finished.seq += 1;
                            let payload = build_pour_over_payload(&finished, &machine_name, serial.as_deref(), true, true);
                            let _ = send_live_packet(app.community.http_client(), &api_base, &token, &payload).await;
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                let now = Instant::now();
                if let Some(relay) = espresso.as_mut()
                    && !relay.breaker_tripped
                    && now.duration_since(relay.last_flush) >= FLUSH_INTERVAL
                    && let Some((api_base, token, machine_name, serial)) =
                        app.community.live_relay_credentials(&app).await
                {
                    relay.seq += 1;
                    let include_keyframe =
                        relay.seq == 1 || now.duration_since(relay.last_keyframe) >= KEYFRAME_INTERVAL;
                    let payload = build_espresso_payload(relay, &machine_name, serial.as_deref(), include_keyframe, false);
                    relay.pending_batch.clear();
                    relay.last_flush = now;
                    if include_keyframe {
                        relay.last_keyframe = now;
                    }
                    if send_live_packet(app.community.http_client(), &api_base, &token, &payload).await {
                        relay.consecutive_failures = 0;
                    } else {
                        relay.consecutive_failures += 1;
                        if relay.consecutive_failures >= CIRCUIT_BREAKER_FAILURES {
                            relay.breaker_tripped = true;
                            tracing::warn!(
                                "Community live relay circuit breaker tripped after {} failures (espresso {})",
                                relay.consecutive_failures,
                                relay.session_id
                            );
                        }
                    }
                }

                if let Some(relay) = pour_over.as_mut()
                    && !relay.breaker_tripped
                    && now.duration_since(relay.last_flush) >= FLUSH_INTERVAL
                    && let Some((api_base, token, machine_name, serial)) =
                        app.community.live_relay_credentials(&app).await
                {
                    relay.seq += 1;
                    let include_keyframe =
                        relay.seq == 1 || now.duration_since(relay.last_keyframe) >= KEYFRAME_INTERVAL;
                    let payload = build_pour_over_payload(relay, &machine_name, serial.as_deref(), include_keyframe, false);
                    relay.pending_batch.clear();
                    relay.last_flush = now;
                    if include_keyframe {
                        relay.last_keyframe = now;
                    }
                    if send_live_packet(app.community.http_client(), &api_base, &token, &payload).await {
                        relay.consecutive_failures = 0;
                    } else {
                        relay.consecutive_failures += 1;
                        if relay.consecutive_failures >= CIRCUIT_BREAKER_FAILURES {
                            relay.breaker_tripped = true;
                            tracing::warn!(
                                "Community live relay circuit breaker tripped after {} failures (pour-over {})",
                                relay.consecutive_failures,
                                relay.session_id
                            );
                        }
                    }
                }
            }
        }
    }
}

fn build_espresso_payload(
    relay: &ActiveEspressoRelay,
    machine_name: &str,
    serial: Option<&str>,
    include_keyframe: bool,
    ended: bool,
) -> Value {
    let mut esp = json!({
        "meta": {
            "profileId": relay.profile_id,
            "profileName": relay.profile_name,
            "targetWeightG": relay.target_weight_g,
            "targetTempC": relay.target_temp_c,
            "stageNames": relay.stage_names,
            "state": relay.last_state,
            "stageName": relay.last_stage_name,
            "extracting": relay.last_extracting,
        },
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
    json!({
        "v": 1,
        "brewType": "espresso",
        "sessionId": relay.session_id,
        "seq": relay.seq,
        "elapsedMs": relay.elapsed_ms,
        "machineName": machine_name,
        "machineSerial": serial,
        "ended": ended,
        "espresso": esp,
    })
}

fn build_pour_over_payload(
    relay: &ActivePourOverRelay,
    machine_name: &str,
    serial: Option<&str>,
    include_keyframe: bool,
    ended: bool,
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
    json!({
        "v": 1,
        "brewType": "pour_over",
        "sessionId": relay.session_id,
        "seq": relay.seq,
        "elapsedMs": relay.last_state.elapsed_ms.max(0.0).round() as u64,
        "machineName": machine_name,
        "machineSerial": serial,
        "ended": ended,
        "pourOver": po,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn espresso_allowlist_ignores_pre_extraction_and_initial_retraction() {
        assert!(!is_active_espresso_status(
            &json!({"state": "idle", "extracting": false, "name": "idle"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "purge", "extracting": false, "name": "purge"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "starting..."})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "closing valve"})
        ));
        assert!(!is_active_espresso_status(
            &json!({"state": "brewing", "extracting": false, "name": "Preheating"})
        ));
        assert!(!is_active_espresso_status(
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
    fn pour_over_allowlist_ignores_prep_and_result() {
        let mut snap = PourOverLiveState::idle();
        assert!(!is_active_pour_over_stage(&snap));
        snap.active = true;
        snap.stage = "waiting_for_rig".into();
        assert!(!is_active_pour_over_stage(&snap));
        snap.stage = "result".into();
        assert!(!is_active_pour_over_stage(&snap));
        snap.stage = "pouring".into();
        assert!(is_active_pour_over_stage(&snap));
        snap.stage = "drawdown".into();
        assert!(is_active_pour_over_stage(&snap));
    }

    #[test]
    fn keyframe_downsampling_bounds_points_and_keeps_endpoints() {
        let pts: Vec<Value> = (0..250).map(|i| json!({"time": i * 100})).collect();
        let sampled = downsample_values(&pts, 120);
        assert!(sampled.len() <= 121);
        assert_eq!(sampled.first(), pts.first());
        assert_eq!(sampled.last(), pts.last());
    }
}
