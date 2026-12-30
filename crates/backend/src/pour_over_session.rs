//! Backend-owned live Pour Over session engine, equipment-weight cache,
//! proportional dose scaler, motion-aware pour detector, and `pour_over`
//! Socket.IO stream.
//!
//! Keeping this state machine in `meticulous-backend` lets the Qt Dial and the
//! Phone/Tablet Companion App act as thin, frame-synchronized clients of one
//! brew session (mirroring how Espresso already works) with zero duplicate
//! brew saves.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tstype::{Ts, field};
use uuid::Uuid;

use crate::app::App;
use crate::unified_profiles::{BrewCompletedEvent, BrewType};

// ---- PourDetector constants (responsive gentle-bloom & motion-aware) -------
const START_FLOW_GPS: f64 = 0.35;
const STOP_FLOW_GPS: f64 = 0.28;
const START_CONFIRM_MS: f64 = 500.0;
const START_MIN_RETAINED_G: f64 = 1.5;
const START_RETURN_TOLERANCE_G: f64 = 0.7;
const START_MAX_NEGATIVE_TRAVEL_G: f64 = 1.0;
const START_CANDIDATE_TIMEOUT_MS: f64 = 8000.0;
const START_MIN_RISING_SAMPLES: u32 = 3;
const STOP_HOLD_MS: f64 = 950.0;
const DETECTOR_MIN_WINDOW_MS: f64 = 150.0;
const STOP_CANCEL_WEIGHT_GAIN_G: f64 = 0.35;
const STOP_CANCEL_FLOW_GPS: f64 = 0.45;
const MIN_RETAINED_POUR_G: f64 = 1.5;
const MAX_REPORTED_POUR_FLOW_GPS: f64 = 15.0;

// ---- Mechanical disturbance (dripper shake / swirl / pre-lift grab) guards -
const SHAKE_DROP_THRESHOLD_G: f64 = 1.5;
const SHAKE_RATE_MIN_STEP_G: f64 = 4.5;
const SHAKE_MAX_STEP_GPS: f64 = 40.0;
const SHAKE_SETTLE_MS: f64 = 450.0;
const SHAKE_SETTLE_RANGE_G: f64 = 0.9;
const SHAKE_MAX_NET_POUR_GPS: f64 = 18.0;
const SHAKE_RESUME_RISE_MIN_G: f64 = 0.25;
const SHAKE_RESUME_RISE_MAX_GPS: f64 = 22.0;
const SHAKE_RESUME_RISE_COUNT: u32 = 3;
const SHAKE_RESUME_RISE_MIN_MS: f64 = 450.0;
const WATER_CONFIRM_WINDOW_MS: f64 = 700.0;
const WATER_CONFIRM_MIN_SPAN_MS: f64 = 600.0;

// ---- PourFlowEstimator (recency-weighted OLS + dt-normalized EMA) ----------
const FLOW_WINDOW_MS: f64 = 1250.0;
const FLOW_MIN_SPAN_MS: f64 = 150.0;
const FLOW_STILL_LOOKBACK_MS: f64 = 450.0;
const FLOW_STILL_MAX_GAIN_G: f64 = 0.15;
const FLOW_POUR_TAU_MS: f64 = 320.0;
const FLOW_STOP_TAU_MS: f64 = 180.0;
const FLOW_REANCHOR_STABLE_MS: f64 = 450.0;
const FLOW_REANCHOR_STABLE_RANGE_G: f64 = 0.6;
const FLOW_MAX_ESTIMATED_GPS: f64 = 20.0;

// ---- BrewWeightFilter & lift pause constants -------------------------------
const LIFT_DROP_THRESHOLD_G: f64 = 20.0;
const LIFT_RETURN_STABLE_MS: f64 = 500.0;
const LIFT_RETURN_STABLE_RANGE_G: f64 = 1.0;
const LIFT_RETURN_MATCH_TOLERANCE_G: f64 = 10.0;
const PREP_READY_HARDWARE_MAX_SETTLE_S: f64 = 2.5;
const AUTO_FINISH_YIELD_STABLE_MS: f64 = 2000.0;
const AUTO_FINISH_YIELD_STABLE_RANGE_G: f64 = 1.5;
const AUTO_FINISH_YIELD_MAX_WAIT_MS: f64 = 3000.0;
const AUTO_FINISH_MIN_WATER_G: f64 = 20.0;
const AUTO_FINISH_MIN_ELAPSED_MS: f64 = 15_000.0;
const AUTO_FINISH_EMPTY_SCALE_MS: f64 = 15_000.0;
const AUTO_FINISH_EMPTY_SCALE_RECIPE_POURED_MS: f64 = 3_000.0;
const AUTO_FINISH_EMPTY_MIN_ELAPSED_MS: f64 = 45_000.0;
const AUTO_FINISH_EMPTY_MIN_WATER_G: f64 = 40.0;
const PREP_GROUNDS_ADD_MAX_DURATION_MS: f64 = 8_000.0;
const EMPTY_SCALE_MAX_WEIGHT_G: f64 = 15.0;
const IDLE_ACTIVITY_DELTA_G: f64 = 1.5;
const MAX_IGNORED_NON_FINITE_WEIGHT_FRAMES: u32 = 5;
const READY_LIFT_RESET_MS: f64 = 2500.0;
const PREP_IDLE_TIMEOUT_MS: f64 = 5.0 * 60.0 * 1000.0;
/// A started brew nobody touches while waiting, drawing down or paused is finished and saved.
const ABANDONED_BREW_TIMEOUT_MS: f64 = 10.0 * 60.0 * 1000.0;

// ---- Unified Setup: Brewer + Server latch & Add Coffee auto-arm ------------
const PREP_RIG_MIN_WEIGHT_G: f64 = 20.0;
const PREP_RIG_STABLE_MS: f64 = 600.0;
const PREP_RIG_STABLE_RANGE_G: f64 = 0.6;
const PREP_HARDWARE_MAX_DOSE_G: f64 = 60.0;
const PREP_KNOWN_BREWER_TOLERANCE_G: f64 = 12.0;
const PREP_COMMUNITY_CLUSTER_TOLERANCE_G: f64 = 16.0;
const PREP_MEASURED_BREWER_MIN_G: f64 = 45.0;
const PREP_PAIR_MATCH_TOLERANCE_G: f64 = 6.0;
const READY_NEGATIVE_REZERO_MIN_G: f64 = 3.0;
const PREP_COFFEE_AUTO_ARM_STABLE_MS: f64 = 2000.0;
const PREP_COFFEE_AUTO_ARM_STABLE_RANGE_G: f64 = 0.35;
const PREP_BEAN_CAPTURE_STABLE_MS: f64 = 800.0;
const PREP_BEAN_CAPTURE_STABLE_RANGE_G: f64 = 0.4;
const PREP_CAPTURED_RIG_ARM_MS: f64 = 1200.0;
const PREP_AUTO_ARM_MIN_RIG_WEIGHT_G: f64 = 95.0;
const PREP_READY_HARDWARE_ADD_MIN_G: f64 = 30.0;
const PREP_COFFEE_MIN_RATIO: f64 = 0.75;
const PREP_COFFEE_MAX_RATIO: f64 = 1.40;
const PREP_SUSPICIOUS_MIN_G: f64 = 32.0;
/// Continuous pour-rate stream in `waiting_for_rig`/`weigh_coffee` crossing above
/// `max_auto` (`target_dose * 1.4`) auto-starts Pour 1 from the pre-pour settled rig
/// weight so pouring straight into a preloaded brewer never loses Pour 1.
const PREP_POUR_THROUGH_MIN_STEP_GPS: f64 = 0.5;
const PREP_POUR_THROUGH_MIN_AVG_GPS: f64 = 1.0;
const PREP_POUR_THROUGH_MAX_GPS: f64 = 22.0;
const PREP_POUR_THROUGH_MIN_WINDOWS: u32 = 4;
const PREP_POUR_THROUGH_MIN_SPAN_MS: f64 = 1_500.0;
const GUIDED_STOP_TOLERANCE_G: f64 = 3.0;
/// Proportional stop tolerance (15% of a pour's planned water, clamped to `[3g, 12g]`)
/// so obeying the Dial's early "STOP POURING" lead (~4–8g at 7–8 g/s) marks the pour
/// complete and enters drawdown instead of getting stuck on "POUR N NOW".
const GUIDED_STOP_TOLERANCE_RATIO: f64 = 0.15;
const GUIDED_STOP_TOLERANCE_MAX_G: f64 = 12.0;
const MAX_PLAUSIBLE_WATER_RISE_GPS: f64 = 15.0;
const MAX_FILTER_INTERVAL_MS: f64 = 250.0;

// ---- Session constants -----------------------------------------------------
const SAMPLE_INTERVAL_MS: f64 = 200.0;
const MAX_BREW_DURATION_MS: f64 = 10.0 * 60.0 * 1000.0;
const MAX_POURS: usize = 20;
const VESSEL_MATCH_TOLERANCE_G: f64 = 5.0;
const DEFAULT_FREE_POUR_DOSE_G: f64 = 15.0;
const DEFAULT_FREE_POUR_TEMP_C: f64 = 93.0;
const EQUIPMENT_CACHE_FILE: &str = "equipment.json";

fn round_tenth(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn monotonic_now_ms() -> f64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---- Synced Equipment Cache ------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedBrewerWeightCluster {
    pub weight_g: f64,
    #[serde(default)]
    pub min_g: f64,
    #[serde(default)]
    pub max_g: f64,
    #[serde(default)]
    pub sample_count: u32,
    #[serde(default)]
    pub user_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedBrewer {
    pub id: String,
    #[serde(default)]
    pub variant_id: Option<String>,
    pub label: String,
    pub weight_g: f64,
    #[serde(default)]
    pub wet_filter_offset_g: f64,
    #[serde(default)]
    pub effective_weight_g: f64,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default = "default_weight_source")]
    pub weight_source: String,
    #[serde(default)]
    pub is_estimate: bool,
    #[serde(default)]
    pub weight_clusters: Vec<SyncedBrewerWeightCluster>,
}

fn default_weight_source() -> String {
    "measured".into()
}

impl SyncedBrewer {
    pub fn effective_weight(&self) -> f64 {
        if self.effective_weight_g > 0.0 {
            round_tenth(self.effective_weight_g)
        } else {
            round_tenth((self.weight_g + self.wet_filter_offset_g).max(0.0))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedVessel {
    pub id: String,
    pub name: String,
    pub weight_g: f64,
    #[serde(default = "default_sample_count")]
    pub sample_count: u32,
    #[serde(default)]
    pub auto_learned: bool,
}

fn default_sample_count() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PourOverEquipmentContext {
    #[serde(default)]
    pub brewers: Vec<SyncedBrewer>,
    #[serde(default)]
    pub vessels: Vec<SyncedVessel>,
    #[serde(default)]
    pub default_brewer_id: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl PourOverEquipmentContext {
    pub fn resolve_brewer(&self, requested_id: Option<&str>) -> Option<&SyncedBrewer> {
        if let Some(id) = requested_id
            && let Some(found) = self
                .brewers
                .iter()
                .find(|b| b.id == id || b.variant_id.as_deref() == Some(id))
        {
            return Some(found);
        }
        if let Some(default_id) = self.default_brewer_id.as_deref()
            && let Some(found) = self.brewers.iter().find(|b| b.id == default_id)
        {
            return Some(found);
        }
        self.brewers
            .iter()
            .find(|b| b.is_default)
            .or_else(|| self.brewers.first())
    }

    pub fn match_vessel(&self, observed_server_g: f64) -> Option<&SyncedVessel> {
        if !observed_server_g.is_finite() || observed_server_g <= 0.0 {
            return None;
        }
        let mut best: Option<(&SyncedVessel, f64)> = None;
        for vessel in &self.vessels {
            let diff = (vessel.weight_g - observed_server_g).abs();
            if diff <= VESSEL_MATCH_TOLERANCE_G
                && best.is_none_or(|(_, best_diff)| diff < best_diff)
            {
                best = Some((vessel, diff));
            }
        }
        best.map(|(v, _)| v)
    }
}

// ---- Pour Targets & Proportional Dose Scaling ------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PourTarget {
    pub number: usize,
    pub start_time_ms: f64,
    pub water_g: f64,
    pub stop_weight_g: f64,
    #[serde(default)]
    pub flow_gps: Option<f64>,
    #[serde(default)]
    pub flow_range_gps: Option<[f64; 2]>,
    #[serde(default)]
    pub pattern: Option<String>,
}

pub fn scale_pour_targets_with_delay(
    base_dose_g: f64,
    base_targets: &[PourTarget],
    new_dose_g: f64,
) -> (f64, Vec<PourTarget>, f64) {
    let base_dose = base_dose_g.max(1.0);
    let clamped_dose = round_tenth(new_dose_g.clamp(5.0, 60.0));
    let k = clamped_dose / base_dose;
    if base_targets.is_empty() {
        return (clamped_dose, Vec::new(), 0.0);
    }
    let base_total = base_targets.last().map_or(0.0, |t| t.stop_weight_g);
    let scaled_total = (base_total * k).round().max(1.0);

    let mut scaled = Vec::with_capacity(base_targets.len());
    let mut prev_base_stop = 0.0;
    let mut prev_scaled_stop = 0.0;
    let mut cumulative_delay_ms = 0.0;

    for (idx, t) in base_targets.iter().enumerate() {
        let is_last = idx + 1 == base_targets.len();
        let base_water = (t.stop_weight_g - prev_base_stop).max(0.0);
        let scaled_stop = if is_last {
            scaled_total
        } else {
            (t.stop_weight_g * k).round().max(prev_scaled_stop + 1.0)
        };
        let scaled_water = (scaled_stop - prev_scaled_stop).max(0.0);
        let effective_flow = t.flow_gps.filter(|&f| f > 0.0).unwrap_or(4.0);
        let base_dur_ms = (base_water / effective_flow) * 1000.0;
        let scaled_dur_ms = (scaled_water / effective_flow) * 1000.0;
        let start_time_ms = if idx == 0 {
            t.start_time_ms.round()
        } else {
            (t.start_time_ms + cumulative_delay_ms).round()
        };

        scaled.push(PourTarget {
            number: t.number,
            start_time_ms,
            water_g: scaled_water,
            stop_weight_g: scaled_stop,
            flow_gps: t.flow_gps,
            flow_range_gps: t.flow_range_gps,
            pattern: t.pattern.clone(),
        });

        if scaled_dur_ms > base_dur_ms + 500.0 {
            cumulative_delay_ms += ((scaled_dur_ms - base_dur_ms) / 1000.0).round() * 1000.0;
        }
        prev_base_stop = t.stop_weight_g;
        prev_scaled_stop = scaled_stop;
    }

    (clamped_dose, scaled, cumulative_delay_ms)
}

fn parse_profile_targets(profile: &Value) -> (f64, f64, Option<f64>, Vec<PourTarget>) {
    let recipe = profile.get("recipe");
    let dose_g = recipe
        .and_then(|r| r.get("coffee_dose_g"))
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0)
        .unwrap_or(DEFAULT_FREE_POUR_DOSE_G);
    let temp_c = recipe
        .and_then(|r| r.get("water_temperature_c"))
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0)
        .unwrap_or(DEFAULT_FREE_POUR_TEMP_C);
    let target_duration_ms = recipe
        .and_then(|r| r.get("target_total_time_s"))
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0)
        .map(|s| s * 1000.0);

    let mut targets = Vec::new();
    let mut cumulative = 0.0;
    if let Some(stages) = profile.get("stages").and_then(Value::as_array) {
        for stage in stages {
            let Some(pour) = stage.get("pour").and_then(Value::as_object) else {
                continue;
            };
            let start_s = stage
                .get("starts_at_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let water_g = pour.get("water_g").and_then(Value::as_f64).unwrap_or(0.0);
            let stop_g = pour
                .get("target_cumulative_water_g")
                .and_then(Value::as_f64)
                .unwrap_or(cumulative + water_g);
            cumulative = stop_g;
            let flow_gps = pour.get("flow_rate_g_s").and_then(Value::as_f64);
            let flow_range_gps = pour
                .get("flow_range_g_s")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    if arr.len() == 2 {
                        Some([arr[0].as_f64()?, arr[1].as_f64()?])
                    } else {
                        None
                    }
                });
            let pattern = pour
                .get("pattern")
                .and_then(Value::as_str)
                .map(str::to_string);
            targets.push(PourTarget {
                number: targets.len() + 1,
                start_time_ms: (start_s * 1000.0).round(),
                water_g: round_tenth(water_g),
                stop_weight_g: round_tenth(stop_g),
                flow_gps,
                flow_range_gps,
                pattern,
            });
        }
    }
    (dose_g, temp_c, target_duration_ms, targets)
}

// ---- PourDetector (motion-aware hysteresis) --------------------------------

#[derive(Debug, Clone, Copy)]
pub struct DetectorSample {
    pub time_ms: f64,
    pub weight_g: f64,
    pub flow_gps: f64,
}

#[derive(Debug, Clone, Copy)]
pub enum DetectorEvent {
    PourStart(DetectorSample),
    PourEnd(DetectorSample),
}

#[derive(Debug, Clone)]
struct StartCandidate {
    sample: DetectorSample,
    baseline_weight_g: f64,
    negative_travel_g: f64,
    rising_samples: u32,
}

#[derive(Debug, Default)]
pub struct PourDetector {
    pouring: bool,
    start_candidate: Option<StartCandidate>,
    stop_candidate: Option<DetectorSample>,
    previous: Option<DetectorSample>,
}

impl PourDetector {
    pub fn reset(&mut self) {
        self.pouring = false;
        self.start_candidate = None;
        self.stop_candidate = None;
        self.previous = None;
    }

    /// Aborts any unconfirmed start/stop candidate without discarding an active pour.
    pub fn reset_candidate(&mut self) {
        self.start_candidate = None;
        self.stop_candidate = None;
    }

    /// Re-anchors the previous sample cleanly after a shake or pause ends.
    pub fn reanchor(&mut self, sample: DetectorSample) {
        self.start_candidate = None;
        self.stop_candidate = None;
        self.previous = Some(sample);
    }

    pub fn process(&mut self, sample: DetectorSample) -> Option<DetectorEvent> {
        self.process_with_committed(sample, 0.0)
    }

    pub fn process_with_committed(
        &mut self,
        sample: DetectorSample,
        committed_water_g: f64,
    ) -> Option<DetectorEvent> {
        let previous = self.previous;
        let mut derived_flow = 0.0;
        let mut weight_delta = 0.0;
        let mut elapsed_s = 0.0;
        if let Some(prev) = previous {
            let elapsed_ms = sample.time_ms - prev.time_ms;
            // Real ESP32 / SIL status streams arrive at 20-100 Hz (10-50 ms). Computing a
            // finite-difference flow over 10 ms amplifies 0.01 g ADC jitter into 1.0 g/s
            // spikes that prevent `stop_candidate` from ever settling. Throttle detector
            // evaluation to ~150 ms windows matching the original 5-7 Hz scale cadence.
            if elapsed_ms < DETECTOR_MIN_WINDOW_MS {
                return None;
            }
            elapsed_s = elapsed_ms / 1000.0;
            if elapsed_s > 0.0 {
                weight_delta = sample.weight_g - prev.weight_g;
                derived_flow = weight_delta / elapsed_s;
            }
        }
        self.previous = Some(sample);

        if !self.pouring {
            let prev = previous?;
            if elapsed_s <= 0.0 {
                return None;
            }
            let rate_over_floor = weight_delta / elapsed_s.max(0.25);
            let is_plausible_rise =
                derived_flow >= START_FLOW_GPS && rate_over_floor <= SHAKE_MAX_STEP_GPS;
            if self.start_candidate.is_none() {
                if is_plausible_rise {
                    self.start_candidate = Some(StartCandidate {
                        sample: prev,
                        baseline_weight_g: prev.weight_g.max(committed_water_g),
                        negative_travel_g: 0.0,
                        rising_samples: 1,
                    });
                }
                return None;
            }

            let cand = self.start_candidate.as_mut()?;
            if weight_delta < 0.0 {
                cand.negative_travel_g += -weight_delta;
            } else if is_plausible_rise {
                cand.rising_samples += 1;
            }
            if cand.negative_travel_g > START_MAX_NEGATIVE_TRAVEL_G {
                self.start_candidate = None;
                return None;
            }
            let age_ms = sample.time_ms - cand.sample.time_ms;
            let effective_baseline = cand.baseline_weight_g.max(committed_water_g);
            let retained_g = sample.weight_g - effective_baseline;
            if age_ms >= 300.0 && retained_g <= START_RETURN_TOLERANCE_G && derived_flow <= 0.0 {
                self.start_candidate = None;
                return None;
            }
            if age_ms >= START_CANDIDATE_TIMEOUT_MS && retained_g < START_MIN_RETAINED_G {
                self.start_candidate = None;
                return None;
            }
            let avg_rise_gps = if age_ms > 0.0 {
                retained_g / (age_ms / 1000.0)
            } else {
                0.0
            };
            if age_ms >= START_CONFIRM_MS
                && retained_g >= START_MIN_RETAINED_G
                && cand.rising_samples >= START_MIN_RISING_SAMPLES
                && avg_rise_gps >= START_FLOW_GPS
                && avg_rise_gps.is_finite()
            {
                let mut started = cand.sample;
                started.weight_g = effective_baseline;
                self.pouring = true;
                self.start_candidate = None;
                self.stop_candidate = None;
                return Some(DetectorEvent::PourStart(started));
            }
            return None;
        }

        let effective_flow = sample.flow_gps.max(derived_flow);
        if let Some(stop) = self.stop_candidate {
            // Only cancel an active stop hold when genuine pouring resumes (real retained
            // weight gain or sustained flow above both thresholds), not single-frame ADC jitter.
            let real_weight_resume = sample.weight_g - stop.weight_g > STOP_CANCEL_WEIGHT_GAIN_G;
            let real_flow_resume =
                sample.flow_gps > STOP_CANCEL_FLOW_GPS && derived_flow > STOP_FLOW_GPS;
            if real_weight_resume || real_flow_resume {
                self.stop_candidate = None;
            } else if sample.time_ms - stop.time_ms >= STOP_HOLD_MS {
                self.pouring = false;
                self.stop_candidate = None;
                return Some(DetectorEvent::PourEnd(stop));
            }
        } else if effective_flow <= STOP_FLOW_GPS {
            self.stop_candidate = Some(sample);
        }
        None
    }
}

/// Smooth, disturbance-immune live pour-over flow estimator (1:1 parity with
/// Community's `FlowRateEstimator`).
///
/// Uses a recency-weighted OLS slope over a trailing 1250 ms window followed by
/// a continuous-time (`dt`-normalized) EMA (`tau = 320 ms` while pouring, `180 ms`
/// when still), rejecting mechanical impulses (dripper shakes / grabs) so neither
/// bursty BLE scales nor ESP gravimetric-flow spikes pollute the live flow gauge.
#[derive(Debug, Default)]
pub struct PourFlowEstimator {
    samples: VecDeque<(f64, f64)>,
    smoothed_flow: f64,
    last_t_ms: Option<f64>,
    last_clean_weight_g: Option<f64>,
    reanchor_stability: StabilityWindow,
}

impl PourFlowEstimator {
    pub fn reset(&mut self) {
        self.samples.clear();
        self.smoothed_flow = 0.0;
        self.last_t_ms = None;
        self.last_clean_weight_g = None;
        self.reanchor_stability.reset();
    }

    pub fn reanchor(&mut self, t_ms: f64, weight_g: f64) {
        if !t_ms.is_finite() || !weight_g.is_finite() {
            self.reset();
            return;
        }
        self.samples.clear();
        self.samples.push_back((t_ms, weight_g));
        self.smoothed_flow = 0.0;
        self.last_t_ms = Some(t_ms);
        self.last_clean_weight_g = Some(weight_g);
        self.reanchor_stability.reset();
    }

    pub fn update(&mut self, t_ms: f64, weight_g: f64) -> f64 {
        if !t_ms.is_finite() || !weight_g.is_finite() {
            return round_tenth(self.smoothed_flow);
        }
        if let Some(prev_t) = self.last_t_ms
            && t_ms < prev_t
        {
            return round_tenth(self.smoothed_flow);
        }

        let dt_ms = self
            .last_t_ms
            .map_or(100.0, |prev_t| (t_ms - prev_t).max(10.0));

        if let Some(prev_clean) = self.last_clean_weight_g {
            let dw = weight_g - prev_clean;
            let effective_dt_s = (dt_ms / 1000.0).max(0.25);
            let is_mechanical_spike = dw < -SHAKE_DROP_THRESHOLD_G
                || (dw > SHAKE_RATE_MIN_STEP_G && dw / effective_dt_s > SHAKE_MAX_STEP_GPS);
            if is_mechanical_spike {
                if self.reanchor_stability.update(
                    t_ms,
                    weight_g,
                    FLOW_REANCHOR_STABLE_RANGE_G,
                    FLOW_REANCHOR_STABLE_MS,
                ) {
                    self.reanchor(t_ms, weight_g);
                    return 0.0;
                }
                let decay_alpha = 1.0 - (-dt_ms.min(500.0) / FLOW_STOP_TAU_MS).exp();
                self.smoothed_flow *= 1.0 - decay_alpha;
                if self.smoothed_flow < 0.08 {
                    self.smoothed_flow = 0.0;
                }
                self.last_t_ms = Some(t_ms);
                return round_tenth(self.smoothed_flow);
            }
        }

        self.reanchor_stability.reset();
        self.last_t_ms = Some(t_ms);
        self.last_clean_weight_g = Some(weight_g);
        self.samples.push_back((t_ms, weight_g));

        let cutoff = t_ms - FLOW_WINDOW_MS;
        while self.samples.len() > 2 && self.samples.front().is_some_and(|&(t, _)| t < cutoff) {
            self.samples.pop_front();
        }

        if self.samples.len() < 2 {
            self.smoothed_flow = 0.0;
            return 0.0;
        }

        let (t0, _) = self.samples[0];
        let span_ms = t_ms - t0;
        if span_ms < FLOW_MIN_SPAN_MS {
            return round_tenth(self.smoothed_flow);
        }

        // Fast stop detection over trailing 450 ms so stopping the kettle decays
        // cleanly to 0.0 g/s without hanging on older regression points.
        let Some(&last_sample) = self.samples.back() else {
            return round_tenth(self.smoothed_flow);
        };
        let mut recent_anchor = last_sample;
        for &(st, sw) in self.samples.iter().rev().skip(1) {
            if t_ms - st >= FLOW_STILL_LOOKBACK_MS {
                recent_anchor = (st, sw);
                break;
            }
        }
        let is_still = t_ms - recent_anchor.0 >= FLOW_STILL_LOOKBACK_MS
            && weight_g - recent_anchor.1 <= FLOW_STILL_MAX_GAIN_G;

        let target_flow = if is_still {
            0.0
        } else {
            let span_sec = (span_ms / 1000.0).max(0.15);
            let mut sw = 0.0;
            let mut st = 0.0;
            let mut sy = 0.0;
            let mut stt = 0.0;
            let mut sty = 0.0;
            for &(sample_t, sample_w) in &self.samples {
                let dt = (sample_t - t0) / 1000.0;
                let wt = 0.6 + 0.4 * (dt / span_sec);
                sw += wt;
                st += wt * dt;
                sy += wt * sample_w;
                stt += wt * dt * dt;
                sty += wt * dt * sample_w;
            }
            let denom = sw * stt - st * st;
            let raw_slope = if denom > 1e-9 {
                (sw * sty - st * sy) / denom
            } else {
                0.0
            };
            raw_slope.clamp(0.0, FLOW_MAX_ESTIMATED_GPS)
        };

        let tau_ms = if is_still {
            FLOW_STOP_TAU_MS
        } else {
            FLOW_POUR_TAU_MS
        };
        let alpha = 1.0 - (-dt_ms.min(500.0) / tau_ms).exp();
        self.smoothed_flow += alpha * (target_flow - self.smoothed_flow);
        if self.smoothed_flow < 0.08 {
            self.smoothed_flow = 0.0;
        }
        round_tenth(self.smoothed_flow)
    }
}

pub fn resolved_pour_end_weight(
    start_weight_g: f64,
    peak_weight_g: f64,
    settled_weight_g: Option<f64>,
) -> Option<f64> {
    match settled_weight_g {
        None => Some(start_weight_g.max(peak_weight_g)),
        Some(settled) if settled - start_weight_g < MIN_RETAINED_POUR_G => None,
        Some(settled) => Some(start_weight_g.max(settled)),
    }
}

pub fn plausible_peak_flow(flow_gps: f64) -> f64 {
    if flow_gps.is_finite() && (0.0..=MAX_REPORTED_POUR_FLOW_GPS).contains(&flow_gps) {
        flow_gps
    } else {
        0.0
    }
}

// ---- BrewWeightFilter ------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BrewWeightClass {
    Plausible(f64),
    ServerMissing(f64),
    SetupStillOnScale(f64),
}

pub fn classify_brew_weight_candidate(
    scale_weight_g: f64,
    setup_weight_g: f64,
    water_weight_g: f64,
) -> BrewWeightClass {
    let beverage_g = round_tenth(scale_weight_g + setup_weight_g);
    if beverage_g > water_weight_g + 8.0 {
        BrewWeightClass::SetupStillOnScale(beverage_g)
    } else if beverage_g < (water_weight_g * 0.2).max(8.0) {
        BrewWeightClass::ServerMissing(beverage_g)
    } else {
        BrewWeightClass::Plausible(beverage_g)
    }
}

pub fn update_plausible_peak_weight(
    previous_peak_g: f64,
    sample_weight_g: f64,
    elapsed_ms: f64,
) -> f64 {
    if sample_weight_g <= previous_peak_g {
        return previous_peak_g;
    }
    let bounded_ms = elapsed_ms.clamp(0.0, MAX_FILTER_INTERVAL_MS);
    let allowed_rise = (MAX_PLAUSIBLE_WATER_RISE_GPS * bounded_ms) / 1000.0;
    sample_weight_g.min(previous_peak_g + allowed_rise)
}

#[derive(Debug, Default)]
struct StabilityWindow {
    since_ms: Option<f64>,
    min_g: f64,
    max_g: f64,
}

impl StabilityWindow {
    fn reset(&mut self) {
        self.since_ms = None;
        self.min_g = 0.0;
        self.max_g = 0.0;
    }

    fn progress(&self, now_ms: f64, hold_ms: f64) -> f64 {
        if hold_ms <= 0.0 {
            return 0.0;
        }
        match self.since_ms {
            Some(since) => ((now_ms - since) / hold_ms).clamp(0.0, 1.0),
            None => 0.0,
        }
    }

    fn update(&mut self, now_ms: f64, weight_g: f64, range_g: f64, hold_ms: f64) -> bool {
        match self.since_ms {
            None => {
                self.since_ms = Some(now_ms);
                self.min_g = weight_g;
                self.max_g = weight_g;
                false
            }
            Some(since) => {
                self.min_g = self.min_g.min(weight_g);
                self.max_g = self.max_g.max(weight_g);
                if self.max_g - self.min_g > range_g {
                    self.since_ms = Some(now_ms);
                    self.min_g = weight_g;
                    self.max_g = weight_g;
                    false
                } else {
                    (now_ms - since) >= hold_ms
                }
            }
        }
    }
}

/// Tracks monotonic, pour-rate weight increases across `DETECTOR_MIN_WINDOW_MS`
/// windows so both `disturbance_active` and `paused` can resume seamlessly when
/// clean pouring starts (at 5 Hz or 50+ Hz) without requiring a 500 ms flat hold.
#[derive(Debug, Default)]
struct SmoothRiseTracker {
    start_ms: Option<f64>,
    start_w: f64,
    prev_ms: Option<f64>,
    prev_w: f64,
    rising_windows: u32,
}

impl SmoothRiseTracker {
    fn reset(&mut self, weight_g: f64, now_ms: Option<f64>) {
        self.start_ms = None;
        self.start_w = weight_g;
        self.prev_ms = now_ms;
        self.prev_w = weight_g;
        self.rising_windows = 0;
    }

    fn update(&mut self, now_ms: f64, weight_g: f64, min_weight_g: f64) -> bool {
        let Some(prev_ms) = self.prev_ms else {
            self.prev_ms = Some(now_ms);
            self.prev_w = weight_g;
            return false;
        };
        let dt_ms = now_ms - prev_ms;
        if dt_ms < DETECTOR_MIN_WINDOW_MS {
            return false;
        }
        let dt_s = dt_ms / 1000.0;
        let step_g = weight_g - self.prev_w;
        let step_gps = step_g / dt_s;
        self.prev_ms = Some(now_ms);
        self.prev_w = weight_g;

        if weight_g < min_weight_g {
            self.start_ms = None;
            self.rising_windows = 0;
            return false;
        }
        if (START_FLOW_GPS..=SHAKE_RESUME_RISE_MAX_GPS).contains(&step_gps) {
            if self.start_ms.is_none() {
                self.start_ms = Some(prev_ms);
                self.start_w = weight_g - step_g;
                self.rising_windows = 1;
            } else {
                self.rising_windows += 1;
            }
        } else if step_g < -0.5 || step_gps > SHAKE_MAX_STEP_GPS {
            self.start_ms = None;
            self.rising_windows = 0;
            return false;
        }

        let Some(start_ms) = self.start_ms else {
            return false;
        };
        let span_ms = now_ms - start_ms;
        let gained_g = weight_g - self.start_w;
        let avg_gps = if span_ms > 0.0 {
            gained_g / (span_ms / 1000.0)
        } else {
            0.0
        };
        self.rising_windows >= SHAKE_RESUME_RISE_COUNT
            && span_ms >= SHAKE_RESUME_RISE_MIN_MS
            && gained_g >= MIN_RETAINED_POUR_G
            && (START_FLOW_GPS..=SHAKE_RESUME_RISE_MAX_GPS).contains(&avg_gps)
    }

    /// Strict unbroken pour-stream detector used during setup (`waiting_for_rig` / `weigh_coffee`)
    /// to distinguish pouring water straight into a preloaded brewer from discrete hardware drops
    /// (> 22 g/s or < 1.5s) and paused spoon-by-spoon coffee additions.
    fn update_continuous_pour(
        &mut self,
        now_ms: f64,
        weight_g: f64,
        trigger_weight_g: f64,
    ) -> bool {
        let Some(prev_ms) = self.prev_ms else {
            self.prev_ms = Some(now_ms);
            self.prev_w = weight_g;
            return false;
        };
        let dt_ms = now_ms - prev_ms;
        if dt_ms < DETECTOR_MIN_WINDOW_MS {
            return false;
        }
        let dt_s = dt_ms / 1000.0;
        let step_g = weight_g - self.prev_w;
        let step_gps = step_g / dt_s;
        self.prev_ms = Some(now_ms);
        self.prev_w = weight_g;

        if (PREP_POUR_THROUGH_MIN_STEP_GPS..=PREP_POUR_THROUGH_MAX_GPS).contains(&step_gps) {
            if self.start_ms.is_none() {
                self.start_ms = Some(prev_ms);
                self.start_w = (weight_g - step_g).max(0.0);
                self.rising_windows = 1;
            } else {
                self.rising_windows += 1;
            }
        } else {
            self.start_ms = None;
            self.rising_windows = 0;
            return false;
        }

        let Some(start_ms) = self.start_ms else {
            return false;
        };
        let span_ms = now_ms - start_ms;
        let gained_g = weight_g - self.start_w;
        let avg_gps = if span_ms > 0.0 {
            gained_g / (span_ms / 1000.0)
        } else {
            0.0
        };
        self.rising_windows >= PREP_POUR_THROUGH_MIN_WINDOWS
            && span_ms >= PREP_POUR_THROUGH_MIN_SPAN_MS
            && weight_g > trigger_weight_g
            && gained_g > trigger_weight_g * 0.75
            && (PREP_POUR_THROUGH_MIN_AVG_GPS..=PREP_POUR_THROUGH_MAX_GPS).contains(&avg_gps)
    }
}

// ---- Live Session State & Socket.IO Payload --------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedPour {
    pub number: usize,
    pub start_time_ms: f64,
    pub end_time_ms: f64,
    pub start_weight_g: f64,
    pub end_weight_g: f64,
    pub water_g: f64,
    pub average_flow_gps: f64,
    pub peak_flow_gps: f64,
}

#[derive(Debug, Clone)]
struct ActivePour {
    number: usize,
    start_time_ms: f64,
    start_weight_g: f64,
    baseline_water_g: f64,
    peak_weight_g: f64,
    peak_flow_gps: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordedSample {
    t: f64,
    w: f64,
    f: f64,
    p: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSessionRequest {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub dose_g: Option<f64>,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub brewer_id: Option<String>,
    #[serde(default)]
    pub brewer_weight_g: Option<f64>,
    #[serde(default)]
    pub auto_tare_on_rig: Option<bool>,
}

fn default_mode() -> String {
    "free_pour".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSessionRequest {
    #[serde(default)]
    pub dose_g: Option<f64>,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub brewer_id: Option<String>,
    #[serde(default)]
    pub brewer_weight_g: Option<f64>,
    #[serde(default)]
    pub brewer_label: Option<String>,
    #[serde(default)]
    pub server_weight_g: Option<f64>,
    #[serde(default)]
    pub vessel_name: Option<String>,
    #[serde(default)]
    pub tare_now: Option<bool>,
    #[serde(default)]
    pub prep_zero: Option<bool>,
    #[serde(default)]
    pub arm_ready: Option<bool>,
    #[serde(default)]
    pub back_to_prep: Option<bool>,
    #[serde(default)]
    pub clear_captured_dose: Option<bool>,
    #[serde(default)]
    pub save_brewer_weight: Option<bool>,
}

/// Typed `pour_over` Socket.IO event payload consumed by both the Dial and the
/// Phone/Tablet Companion App.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PourOverLiveState {
    pub active: bool,
    pub run_id: Option<String>,
    pub mode: String,
    pub profile_id: Option<String>,
    pub profile_name: String,
    pub stage: String,
    pub dose_g: f64,
    pub base_dose_g: f64,
    pub temperature_c: f64,
    pub target_water_g: Option<f64>,
    pub target_duration_ms: Option<f64>,
    pub brewer_id: Option<String>,
    pub brewer_label: Option<String>,
    pub brewer_weight_g: f64,
    pub brewer_is_estimate: bool,
    pub vessel_id: Option<String>,
    pub vessel_name: Option<String>,
    pub server_weight_g: Option<f64>,
    pub elapsed_ms: f64,
    pub weight_g: f64,
    pub flow_gps: f64,
    pub stable: bool,
    pub active_pour_number: Option<usize>,
    pub active_target: Option<PourTarget>,
    pub pour_targets: Vec<PourTarget>,
    pub pours: Vec<CompletedPour>,
    pub beverage_g: Option<f64>,
    pub retained_g: Option<f64>,
    pub water_poured_g: f64,
    pub saved_file: Option<String>,
    pub prep_rig_settled: bool,
    pub prep_coffee_g: Option<f64>,
    pub prep_suspicious_hardware: bool,
    pub prep_dose_captured: bool,
    pub prep_captured_dose_g: Option<f64>,
    pub prep_grounds_auto_tared_g: Option<f64>,
    pub prep_detected_brewer_label: Option<String>,
    pub prep_detected_brewer_weight_g: Option<f64>,
    pub prep_detected_brewer_source: Option<String>,
    pub prep_auto_arm_progress: f64,
    pub pause_auto_save_sec: Option<u32>,
}

impl PourOverLiveState {
    pub fn idle() -> Self {
        Self {
            active: false,
            run_id: None,
            mode: "free_pour".into(),
            profile_id: None,
            profile_name: "Free Pour".into(),
            stage: "idle".into(),
            dose_g: DEFAULT_FREE_POUR_DOSE_G,
            base_dose_g: DEFAULT_FREE_POUR_DOSE_G,
            temperature_c: DEFAULT_FREE_POUR_TEMP_C,
            target_water_g: None,
            target_duration_ms: None,
            brewer_id: None,
            brewer_label: None,
            brewer_weight_g: 0.0,
            brewer_is_estimate: false,
            vessel_id: None,
            vessel_name: None,
            server_weight_g: None,
            elapsed_ms: 0.0,
            weight_g: 0.0,
            flow_gps: 0.0,
            stable: false,
            active_pour_number: None,
            active_target: None,
            pour_targets: Vec::new(),
            pours: Vec::new(),
            beverage_g: None,
            retained_g: None,
            water_poured_g: 0.0,
            saved_file: None,
            prep_rig_settled: false,
            prep_coffee_g: None,
            prep_suspicious_hardware: false,
            prep_dose_captured: false,
            prep_captured_dose_g: None,
            prep_grounds_auto_tared_g: None,
            prep_detected_brewer_label: None,
            prep_detected_brewer_weight_g: None,
            prep_detected_brewer_source: None,
            prep_auto_arm_progress: 0.0,
            pause_auto_save_sec: None,
        }
    }

    pub fn sio_type() -> Ts {
        let pour_target_ty = Ts::named(
            "PourOverTarget",
            "Target pour stage in a live Pour Over session.",
            Ts::object([
                field("number", Ts::Number),
                field("startTimeMs", Ts::Number),
                field("waterG", Ts::Number),
                field("stopWeightG", Ts::Number),
                field("flowGps", Ts::nullable(Ts::Number)),
                field("flowRangeGps", Ts::nullable(Ts::array(Ts::Number))),
                field("pattern", Ts::nullable(Ts::String)),
            ]),
        );
        let completed_pour_ty = Ts::named(
            "PourOverCompletedPour",
            "A completed pour recorded in a live Pour Over session.",
            Ts::object([
                field("number", Ts::Number),
                field("startTimeMs", Ts::Number),
                field("endTimeMs", Ts::Number),
                field("startWeightG", Ts::Number),
                field("endWeightG", Ts::Number),
                field("waterG", Ts::Number),
                field("averageFlowGps", Ts::Number),
                field("peakFlowGps", Ts::Number),
            ]),
        );
        Ts::named(
            "PourOverLiveState",
            "The `pour_over` event emitted during an active backend-owned Pour Over session.",
            Ts::object([
                field("active", Ts::Boolean),
                field("runId", Ts::nullable(Ts::String)),
                field("mode", Ts::String),
                field("profileId", Ts::nullable(Ts::String)),
                field("profileName", Ts::String),
                field("stage", Ts::String),
                field("doseG", Ts::Number),
                field("baseDoseG", Ts::Number),
                field("temperatureC", Ts::Number),
                field("targetWaterG", Ts::nullable(Ts::Number)),
                field("targetDurationMs", Ts::nullable(Ts::Number)),
                field("brewerId", Ts::nullable(Ts::String)),
                field("brewerLabel", Ts::nullable(Ts::String)),
                field("brewerWeightG", Ts::Number),
                field("brewerIsEstimate", Ts::Boolean),
                field("vesselId", Ts::nullable(Ts::String)),
                field("vesselName", Ts::nullable(Ts::String)),
                field("serverWeightG", Ts::nullable(Ts::Number)),
                field("elapsedMs", Ts::Number),
                field("weightG", Ts::Number),
                field("flowGps", Ts::Number),
                field("stable", Ts::Boolean),
                field("activePourNumber", Ts::nullable(Ts::Number)),
                field("activeTarget", Ts::nullable(pour_target_ty.clone())),
                field("pourTargets", Ts::array(pour_target_ty)),
                field("pours", Ts::array(completed_pour_ty)),
                field("beverageG", Ts::nullable(Ts::Number)),
                field("retainedG", Ts::nullable(Ts::Number)),
                field("waterPouredG", Ts::Number),
                field("savedFile", Ts::nullable(Ts::String)),
                field("prepRigSettled", Ts::Boolean),
                field("prepCoffeeG", Ts::nullable(Ts::Number)),
                field("prepSuspiciousHardware", Ts::Boolean),
                field("prepDoseCaptured", Ts::Boolean),
                field("prepCapturedDoseG", Ts::nullable(Ts::Number)),
                field("prepGroundsAutoTaredG", Ts::nullable(Ts::Number)),
                field("prepDetectedBrewerLabel", Ts::nullable(Ts::String)),
                field("prepDetectedBrewerWeightG", Ts::nullable(Ts::Number)),
                field("prepDetectedBrewerSource", Ts::nullable(Ts::String)),
                field("prepAutoArmProgress", Ts::Number),
                field("pauseAutoSaveSec", Ts::nullable(Ts::Number)),
            ]),
        )
    }
}

struct LiveSession {
    run_id: String,
    mode: String,
    profile_id: Option<String>,
    profile_name: String,
    stage: String,
    base_dose_g: f64,
    prep_target_dose_g: f64,
    dose_g: f64,
    temperature_c: f64,
    base_targets: Vec<PourTarget>,
    pour_targets: Vec<PourTarget>,
    base_target_duration_ms: Option<f64>,
    target_duration_ms: Option<f64>,
    brewer_id: Option<String>,
    brewer_label: Option<String>,
    brewer_weight_g: f64,
    brewer_is_estimate: bool,
    vessel_id: Option<String>,
    vessel_name: Option<String>,
    server_weight_g: Option<f64>,
    started_at_iso: String,
    brew_start_ms: Option<f64>,
    elapsed_ms: f64,
    raw_weight_g: f64,
    prep_baseline_raw_g: Option<f64>,
    prep_coffee_g: Option<f64>,
    prep_suspicious_hardware: bool,
    prep_dose_captured: bool,
    prep_captured_dose_g: Option<f64>,
    prep_grounds_added_after_arm: bool,
    prep_grounds_cumulative_g: f64,
    prep_grounds_auto_tared_g: Option<f64>,
    prep_detected_brewer_label: Option<String>,
    prep_detected_brewer_weight_g: Option<f64>,
    prep_detected_brewer_source: Option<String>,
    prep_pending_dose_g: Option<f64>,
    prep_auto_arm_progress: f64,
    prep_auto_arm_suppressed: bool,
    prep_suppressed_raw_g: Option<f64>,
    ready_lift_since_ms: Option<f64>,
    ready_negative_stability: StabilityWindow,
    ready_grounds_stability: StabilityWindow,
    yield_lift_since_ms: Option<f64>,
    last_activity_ms: Option<f64>,
    last_activity_weight_g: f64,
    last_activity_stage: String,
    pause_auto_save_sec: Option<u32>,
    water_baseline_raw_g: Option<f64>,
    last_valid_load_raw_g: Option<f64>,
    lift_candidate_ms: Option<f64>,
    completed_target_count: usize,
    weight_g: f64,
    flow_gps: f64,
    stable: bool,
    committed_water_g: f64,
    peak_water_g: f64,
    last_peak_filter_ms: Option<f64>,
    clean_weight_g: f64,
    clean_weight_time_ms: Option<f64>,
    water_history: VecDeque<(f64, f64)>,
    disturbance_active: bool,
    disturbance_start_ms: Option<f64>,
    disturbance_pre_weight_g: f64,
    disturbance_stability: StabilityWindow,
    disturbance_rise: SmoothRiseTracker,
    pause_resume_rise: SmoothRiseTracker,
    prep_water_pour_rise: SmoothRiseTracker,
    flow_estimator: PourFlowEstimator,
    last_sample_ms: f64,
    detector: PourDetector,
    stability: StabilityWindow,
    prep_hardware_stability: StabilityWindow,
    prep_coffee_stability: StabilityWindow,
    prep_bean_capture_stability: StabilityWindow,
    prep_captured_rig_stability: StabilityWindow,
    empty_pause_stability: StabilityWindow,
    yield_stability: StabilityWindow,
    active_pour: Option<ActivePour>,
    pours: Vec<CompletedPour>,
    samples: Vec<RecordedSample>,
    beverage_g: Option<f64>,
    retained_g: Option<f64>,
    saved_file: Option<String>,
    saved: bool,
    saving: bool,
    consecutive_bad_weight_frames: u32,
}

impl LiveSession {
    fn setup_weight_g(&self) -> f64 {
        round_tenth((self.brewer_weight_g + self.dose_g).max(0.0))
    }

    fn target_water_g(&self) -> Option<f64> {
        self.pour_targets.last().map(|t| t.stop_weight_g)
    }

    /// Every pour of the recipe is in. Never true without a recipe.
    fn recipe_poured(&self) -> bool {
        !self.pour_targets.is_empty() && self.completed_target_count >= self.pour_targets.len()
    }

    /// How long the scale stays empty before the brew is saved. With pours left, or no recipe to
    /// tell, everything may be off the scale for a swirl: only a poured recipe finishes quickly.
    fn empty_scale_finish_ms(&self) -> f64 {
        if self.recipe_poured() {
            AUTO_FINISH_EMPTY_SCALE_RECIPE_POURED_MS
        } else {
            AUTO_FINISH_EMPTY_SCALE_MS
        }
    }

    fn active_target(&self) -> Option<PourTarget> {
        if self.pour_targets.is_empty() {
            return None;
        }
        // Weight-aware stage lock: stay on `completed_target_count` while pouring
        // (never jump ahead mid-stream on split pours or overshoots).
        self.pour_targets.get(self.completed_target_count).cloned()
    }

    fn apply_scaled_dose(&mut self, new_dose_g: f64) {
        let (dose, targets, delay_ms) =
            scale_pour_targets_with_delay(self.base_dose_g, &self.base_targets, new_dose_g);
        self.dose_g = dose;
        self.pour_targets = targets;
        self.target_duration_ms = self.base_target_duration_ms.map(|base| base + delay_ms);
    }

    fn min_auto_arm_rig_weight_g(&self) -> f64 {
        if self.brewer_weight_g >= 30.0 {
            PREP_AUTO_ARM_MIN_RIG_WEIGHT_G.max(self.brewer_weight_g + 20.0)
        } else if self.brewer_weight_g > 0.0 {
            80.0_f64.max(self.brewer_weight_g + 40.0)
        } else {
            PREP_AUTO_ARM_MIN_RIG_WEIGHT_G
        }
    }

    fn grounds_addition_max_g(&self) -> Option<(f64, f64)> {
        if self.prep_grounds_added_after_arm || !self.pours.is_empty() {
            return None;
        }
        let expected = self.prep_captured_dose_g.unwrap_or(self.dose_g);
        if !expected.is_finite() || expected < 5.0 {
            return None;
        }
        let tol = (expected * 0.20).max(2.5);
        let mut max_g = (expected + tol).min(expected * 1.35);
        if let Some(first_target) = self.pour_targets.first() {
            let cap =
                first_target.stop_weight_g * if self.prep_dose_captured { 0.60 } else { 0.55 };
            max_g = max_g.min(cap);
        }
        if max_g < 4.0 {
            return None;
        }
        Some((expected, max_g))
    }

    fn is_grounds_addition_candidate(&self, added_g: f64) -> bool {
        let Some((_, max_g)) = self.grounds_addition_max_g() else {
            return false;
        };
        added_g >= 0.5 && (self.prep_grounds_cumulative_g + added_g) <= max_g
    }

    fn is_grounds_addition_match(&self, added_g: f64) -> bool {
        let Some((expected, max_g)) = self.grounds_addition_max_g() else {
            return false;
        };
        let total_g = self.prep_grounds_cumulative_g + added_g;
        if total_g > max_g {
            return false;
        }
        if self.prep_dose_captured {
            // Bean-first mode: we KNOW grounds still need to be added, so accept both a full
            // single fast dump (~15g) AND split/partial taps (e.g. 8.8g + 6.3g = 15.1g).
            added_g >= 2.0
        } else {
            // Even when beans were weighed before entering Pour Over, a fast initial dump
            // landing right on the recipe dose (±20%, >=5g, <55% of Pour 1 target) is grounds,
            // never a finished Bloom pour.
            let tol = (expected * 0.20).max(2.5);
            let min_g = (expected - tol).max(5.0);
            self.prep_grounds_cumulative_g == 0.0 && added_g >= min_g
        }
    }

    fn auto_tare_grounds_addition(
        &mut self,
        equipment_snapshot: &PourOverEquipmentContext,
        raw_weight_g: f64,
        added_g: f64,
        now: f64,
    ) {
        let cumulative_g = round_tenth(
            (self.prep_grounds_cumulative_g + added_g.max(0.0))
                .clamp(2.0, PREP_HARDWARE_MAX_DOSE_G),
        );
        self.prep_grounds_cumulative_g = cumulative_g;
        let expected = self.prep_captured_dose_g.unwrap_or(self.dose_g);
        let tol = (expected * 0.20).max(2.5);
        if !self.prep_dose_captured || cumulative_g >= (expected - tol).max(4.0) {
            self.prep_grounds_added_after_arm = true;
        }
        self.prep_grounds_auto_tared_g = Some(cumulative_g);
        if let Some(captured) = self.prep_captured_dose_g
            && (cumulative_g - captured).abs() <= 1.5
        {
            self.prep_captured_dose_g = Some(cumulative_g);
            self.prep_target_dose_g = cumulative_g;
            self.apply_scaled_dose(cumulative_g);
        }
        if self.brewer_weight_g > 0.0 && raw_weight_g > self.brewer_weight_g {
            let est_server_g =
                round_tenth((raw_weight_g - self.brewer_weight_g - self.dose_g).max(0.0));
            if est_server_g > 10.0 {
                self.server_weight_g = Some(est_server_g);
                if let Some(vessel) = equipment_snapshot.match_vessel(est_server_g) {
                    self.vessel_id = Some(vessel.id.clone());
                    self.vessel_name = Some(vessel.name.clone());
                }
            }
        }
        self.water_baseline_raw_g = Some(raw_weight_g);
        self.last_valid_load_raw_g = Some(raw_weight_g);
        self.brew_start_ms = None;
        self.started_at_iso.clear();
        self.elapsed_ms = 0.0;
        self.stage = "ready".into();
        self.active_pour = None;
        self.pours.clear();
        self.samples.clear();
        self.last_sample_ms = 0.0;
        self.completed_target_count = 0;
        self.committed_water_g = 0.0;
        self.peak_water_g = 0.0;
        self.last_peak_filter_ms = None;
        self.weight_g = 0.0;
        self.flow_gps = 0.0;
        self.reset_disturbance_state(0.0, Some(now));
        self.flow_estimator.reanchor(now, 0.0);
        self.detector.reset();
        self.stability.reset();
        self.ready_grounds_stability.reset();
    }

    fn lock_captured_dose(&mut self, dose_g: f64) {
        let rounded = round_tenth(dose_g.clamp(5.0, PREP_HARDWARE_MAX_DOSE_G));
        self.prep_dose_captured = true;
        self.prep_captured_dose_g = Some(rounded);
        self.prep_grounds_added_after_arm = false;
        self.prep_grounds_cumulative_g = 0.0;
        self.prep_grounds_auto_tared_g = None;
        self.prep_pending_dose_g = None;
        self.prep_target_dose_g = rounded;
        self.prep_bean_capture_stability.reset();
        self.prep_captured_rig_stability.reset();
        self.apply_scaled_dose(rounded);
    }

    fn reset_prep_state(&mut self, clear_baseline: bool) {
        if clear_baseline {
            self.prep_baseline_raw_g = None;
            self.prep_coffee_g = None;
        } else if self.prep_baseline_raw_g.is_some() {
            self.prep_coffee_g = Some(0.0);
        }
        self.prep_pending_dose_g = None;
        self.prep_suspicious_hardware = false;
        self.prep_grounds_added_after_arm = false;
        self.prep_grounds_cumulative_g = 0.0;
        self.prep_grounds_auto_tared_g = None;
        self.prep_detected_brewer_label = None;
        self.prep_detected_brewer_weight_g = None;
        self.prep_detected_brewer_source = None;
        self.prep_auto_arm_progress = 0.0;
        self.prep_hardware_stability.reset();
        self.prep_coffee_stability.reset();
        self.prep_bean_capture_stability.reset();
        self.prep_captured_rig_stability.reset();
        self.ready_negative_stability.reset();
        self.ready_grounds_stability.reset();
        self.prep_water_pour_rise.reset(0.0, None);
    }

    fn matches_known_brewer_or_cluster(
        &self,
        equipment: &PourOverEquipmentContext,
        weight_delta_g: f64,
    ) -> bool {
        if self.brewer_weight_g >= 30.0
            && (weight_delta_g - self.brewer_weight_g).abs() <= PREP_KNOWN_BREWER_TOLERANCE_G
        {
            return true;
        }
        for b in &equipment.brewers {
            let eff = b.effective_weight();
            if eff >= 30.0 && (weight_delta_g - eff).abs() <= PREP_KNOWN_BREWER_TOLERANCE_G {
                return true;
            }
            for c in &b.weight_clusters {
                if (weight_delta_g - c.weight_g).abs() <= PREP_COMMUNITY_CLUSTER_TOLERANCE_G {
                    return true;
                }
            }
        }
        false
    }

    /// Identify or live-measure a dripper placed sequentially on top of a settled vessel.
    fn detect_sequential_brewer(
        &mut self,
        equipment: &PourOverEquipmentContext,
        added_brewer_g: f64,
        vessel_raw_g: f64,
    ) {
        if !added_brewer_g.is_finite() || added_brewer_g < 25.0 {
            return;
        }
        if vessel_raw_g >= PREP_RIG_MIN_WEIGHT_G {
            let clean_vessel_g = round_tenth(vessel_raw_g);
            self.server_weight_g = Some(clean_vessel_g);
            if let Some(vessel) = equipment.match_vessel(clean_vessel_g) {
                self.vessel_id = Some(vessel.id.clone());
                self.vessel_name = Some(vessel.name.clone());
            }
        }

        let measured_g = round_tenth(added_brewer_g);

        // Tier 1: Personal saved/history brewers (non-catalog) within ±12g.
        let mut best_personal: Option<(&SyncedBrewer, f64)> = None;
        for b in &equipment.brewers {
            let eff = b.effective_weight();
            if b.id.starts_with("catalog:") || eff < 25.0 {
                continue;
            }
            let diff = (measured_g - eff).abs();
            if diff <= PREP_KNOWN_BREWER_TOLERANCE_G
                && best_personal.is_none_or(|(_, best)| diff < best)
            {
                best_personal = Some((b, diff));
            }
        }
        if let Some((brewer, _)) = best_personal {
            self.brewer_id = Some(brewer.id.clone());
            self.brewer_label = Some(brewer.label.clone());
            self.brewer_weight_g = measured_g;
            self.brewer_is_estimate = false;
            self.prep_detected_brewer_label = Some(brewer.label.clone());
            self.prep_detected_brewer_weight_g = Some(measured_g);
            self.prep_detected_brewer_source = Some("saved".into());
            return;
        }

        // Tier 2a: Active brewer's Community material clusters (e.g. V60 Plastic -> Ceramic).
        if let Some(active_id) = self.brewer_id.as_deref()
            && let Some(active_brewer) = equipment
                .brewers
                .iter()
                .find(|b| b.id == active_id || b.variant_id.as_deref() == Some(active_id))
            && !active_brewer.weight_clusters.is_empty()
        {
            let matched_active = active_brewer
                .weight_clusters
                .iter()
                .any(|c| (measured_g - c.weight_g).abs() <= PREP_COMMUNITY_CLUSTER_TOLERANCE_G);
            if matched_active {
                self.brewer_weight_g = measured_g;
                self.brewer_is_estimate = false;
                self.prep_detected_brewer_label = Some(active_brewer.label.clone());
                self.prep_detected_brewer_weight_g = Some(measured_g);
                self.prep_detected_brewer_source = Some("community".into());
                return;
            }
        }

        // Tier 2b: Any brewer's Community empirical cluster within ±16g.
        let mut best_cluster: Option<(&SyncedBrewer, f64)> = None;
        for b in &equipment.brewers {
            for c in &b.weight_clusters {
                let diff = (measured_g - c.weight_g).abs();
                if diff <= PREP_COMMUNITY_CLUSTER_TOLERANCE_G
                    && best_cluster.is_none_or(|(_, best)| diff < best)
                {
                    best_cluster = Some((b, diff));
                }
            }
        }
        if let Some((brewer, _)) = best_cluster {
            self.brewer_id = Some(brewer.id.clone());
            self.brewer_label = Some(brewer.label.clone());
            self.brewer_weight_g = measured_g;
            self.brewer_is_estimate = false;
            self.prep_detected_brewer_label = Some(brewer.label.clone());
            self.prep_detected_brewer_weight_g = Some(measured_g);
            self.prep_detected_brewer_source = Some("community".into());
            return;
        }

        // Tier 3: Unsaved dripper (>= 45g) — use live measured weight directly.
        if measured_g >= PREP_MEASURED_BREWER_MIN_G {
            self.brewer_weight_g = measured_g;
            self.brewer_is_estimate = false;
            let label = self
                .brewer_label
                .clone()
                .unwrap_or_else(|| "Measured brewer".into());
            self.prep_detected_brewer_label = Some(label);
            self.prep_detected_brewer_weight_g = Some(measured_g);
            self.prep_detected_brewer_source = Some("measured".into());
        }
    }

    /// Match a combined rig weight against unique (savedVessel + personalBrewer) pairs (±6g).
    fn try_unique_vessel_brewer_pair_match(
        &mut self,
        equipment: &PourOverEquipmentContext,
        rig_weight_g: f64,
    ) {
        if !rig_weight_g.is_finite()
            || rig_weight_g < PREP_AUTO_ARM_MIN_RIG_WEIGHT_G
            || equipment.vessels.is_empty()
        {
            return;
        }
        let personal_brewers: Vec<&SyncedBrewer> = equipment
            .brewers
            .iter()
            .filter(|b| !b.id.starts_with("catalog:") && b.effective_weight() >= 25.0)
            .collect();
        if personal_brewers.len() < 2 {
            return;
        }

        let mut matched: Option<(&SyncedBrewer, &SyncedVessel, f64)> = None;
        let mut ambiguous = false;
        for brewer in personal_brewers {
            let eff = brewer.effective_weight();
            let mut best_for_brewer: Option<(&SyncedVessel, f64)> = None;
            for vessel in &equipment.vessels {
                if vessel.weight_g < 20.0 {
                    continue;
                }
                let diff = (rig_weight_g - (vessel.weight_g + eff)).abs();
                if diff <= PREP_PAIR_MATCH_TOLERANCE_G
                    && best_for_brewer.is_none_or(|(_, best)| diff < best)
                {
                    best_for_brewer = Some((vessel, diff));
                }
            }
            if let Some((vessel, diff)) = best_for_brewer {
                if matched.is_some() {
                    ambiguous = true;
                    break;
                }
                matched = Some((brewer, vessel, diff));
            }
        }

        if ambiguous {
            return;
        }
        if let Some((brewer, vessel, _)) = matched {
            let eff = brewer.effective_weight();
            self.brewer_id = Some(brewer.id.clone());
            self.brewer_label = Some(brewer.label.clone());
            self.brewer_weight_g = eff;
            self.brewer_is_estimate = brewer.is_estimate;
            self.vessel_id = Some(vessel.id.clone());
            self.vessel_name = Some(vessel.name.clone());
            self.server_weight_g = Some(vessel.weight_g);
            self.prep_detected_brewer_label = Some(brewer.label.clone());
            self.prep_detected_brewer_weight_g = Some(eff);
            self.prep_detected_brewer_source = Some("pair_match".into());
        }
    }

    fn reset_disturbance_state(&mut self, clean_weight_g: f64, now_ms: Option<f64>) {
        self.clean_weight_g = clean_weight_g.max(0.0);
        self.clean_weight_time_ms = now_ms;
        self.water_history.clear();
        if let Some(t) = now_ms {
            self.water_history.push_back((t, self.clean_weight_g));
        }
        self.disturbance_active = false;
        self.disturbance_start_ms = None;
        self.disturbance_pre_weight_g = self.clean_weight_g;
        self.disturbance_stability.reset();
        self.disturbance_rise.reset(self.clean_weight_g, now_ms);
    }

    fn commit_pour_record(
        &mut self,
        ap: ActivePour,
        end_time_ms: f64,
        end_weight_g: Option<f64>,
    ) -> bool {
        let Some(final_w) =
            resolved_pour_end_weight(ap.start_weight_g, ap.peak_weight_g, end_weight_g)
        else {
            return false;
        };
        self.committed_water_g = self.committed_water_g.max(ap.baseline_water_g).max(final_w);
        self.peak_water_g = self.peak_water_g.max(self.committed_water_g);
        let water_g = (final_w - ap.start_weight_g).max(0.0);
        let dur_s = ((end_time_ms - ap.start_time_ms) / 1000.0).max(0.1);
        self.pours.push(CompletedPour {
            number: ap.number,
            start_time_ms: ap.start_time_ms.round(),
            end_time_ms: end_time_ms.round(),
            start_weight_g: round_tenth(ap.start_weight_g),
            end_weight_g: round_tenth(final_w),
            water_g: round_tenth(water_g),
            average_flow_gps: round_tenth(water_g / dur_s),
            peak_flow_gps: round_tenth(ap.peak_flow_gps),
        });
        self.advance_completed_targets();
        true
    }

    fn finalize_active_pour(&mut self, end_time_ms: f64, end_weight_g: Option<f64>) {
        if let Some(ap) = self.active_pour.take() {
            let clamped_end_ms = end_time_ms.max(ap.start_time_ms);
            let _ = self.commit_pour_record(ap, clamped_end_ms, end_weight_g);
        }
    }

    fn arm_ready(&mut self, equipment: &PourOverEquipmentContext) {
        if !self.prep_dose_captured
            && (self.stage == "waiting_for_rig" || self.stage == "weigh_coffee")
            && let Some(prep_base) = self.prep_baseline_raw_g
        {
            let weighed_coffee_g = round_tenth((self.raw_weight_g - prep_base).max(0.0));
            if (1.0..=PREP_HARDWARE_MAX_DOSE_G).contains(&weighed_coffee_g) {
                self.apply_scaled_dose(weighed_coffee_g);
            }
        }
        if self.brewer_weight_g > 0.0 && self.raw_weight_g > self.brewer_weight_g {
            let est_server_g =
                round_tenth((self.raw_weight_g - self.brewer_weight_g - self.dose_g).max(0.0));
            if est_server_g > 10.0 {
                self.server_weight_g = Some(est_server_g);
                if let Some(vessel) = equipment.match_vessel(est_server_g) {
                    self.vessel_id = Some(vessel.id.clone());
                    self.vessel_name = Some(vessel.name.clone());
                }
            }
        }
        self.water_baseline_raw_g = Some(self.raw_weight_g);
        self.last_valid_load_raw_g = Some(self.raw_weight_g);
        self.weight_g = 0.0;
        self.flow_gps = 0.0;
        self.committed_water_g = 0.0;
        self.peak_water_g = 0.0;
        self.last_peak_filter_ms = None;
        self.reset_disturbance_state(0.0, None);
        self.flow_estimator.reset();
        self.stage = "ready".into();
        self.prep_suspicious_hardware = false;
        self.prep_grounds_auto_tared_g = None;
        self.prep_auto_arm_progress = 0.0;
        self.prep_auto_arm_suppressed = false;
        self.prep_suppressed_raw_g = None;
        self.ready_lift_since_ms = None;
        self.pause_auto_save_sec = None;
        self.detector.reset();
        self.stability.reset();
        self.prep_hardware_stability.reset();
        self.prep_coffee_stability.reset();
        self.prep_bean_capture_stability.reset();
        self.prep_captured_rig_stability.reset();
        self.empty_pause_stability.reset();
        self.pause_resume_rise.reset(0.0, None);
        self.prep_water_pour_rise.reset(0.0, None);
    }

    /// Auto-starts Pour 1 directly from setup when the user places a preloaded brewer
    /// on the scale and starts pouring water without tapping Confirm first.
    /// Anchors water zero at the pre-pour settled rig weight (`base_raw_g`) so zero
    /// grams or seconds of Pour 1 are lost.
    fn start_pour_from_prep(
        &mut self,
        base_raw_g: f64,
        raw_weight_g: f64,
        rise_start_ms: f64,
        now_ms: f64,
        equipment: &PourOverEquipmentContext,
    ) {
        self.apply_scaled_dose(self.prep_target_dose_g);
        if self.brewer_weight_g > 0.0 && base_raw_g > self.brewer_weight_g {
            let est_server_g =
                round_tenth((base_raw_g - self.brewer_weight_g - self.dose_g).max(0.0));
            if est_server_g > 10.0 {
                self.server_weight_g = Some(est_server_g);
                if let Some(vessel) = equipment.match_vessel(est_server_g) {
                    self.vessel_id = Some(vessel.id.clone());
                    self.vessel_name = Some(vessel.name.clone());
                }
            }
        }
        let water_g = round_tenth((raw_weight_g - base_raw_g).max(0.0));
        let elapsed_ms = (now_ms - rise_start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
        let span_s = (elapsed_ms / 1000.0).max(0.1);
        let est_flow = plausible_peak_flow(water_g / span_s);

        self.water_baseline_raw_g = Some(base_raw_g);
        self.last_valid_load_raw_g = Some(raw_weight_g);
        self.brew_start_ms = Some(rise_start_ms);
        self.started_at_iso = iso_now();
        self.elapsed_ms = elapsed_ms;
        self.weight_g = water_g;
        self.flow_gps = est_flow;
        self.committed_water_g = water_g;
        self.peak_water_g = water_g;
        self.last_peak_filter_ms = Some(now_ms);
        self.reset_disturbance_state(water_g, Some(now_ms));
        self.flow_estimator.reanchor(now_ms, water_g);
        self.detector.reset();
        self.detector.pouring = true;
        self.detector.previous = Some(DetectorSample {
            time_ms: now_ms,
            weight_g: water_g,
            flow_gps: est_flow,
        });
        self.active_pour = Some(ActivePour {
            number: 1,
            start_time_ms: 0.0,
            start_weight_g: 0.0,
            baseline_water_g: 0.0,
            peak_weight_g: water_g,
            peak_flow_gps: est_flow,
        });
        self.samples.clear();
        self.samples.push(RecordedSample {
            t: 0.0,
            w: 0.0,
            f: round_tenth(est_flow),
            p: 1,
        });
        if elapsed_ms >= SAMPLE_INTERVAL_MS {
            self.samples.push(RecordedSample {
                t: elapsed_ms.round(),
                w: water_g,
                f: round_tenth(est_flow),
                p: 1,
            });
            self.last_sample_ms = elapsed_ms;
        } else {
            self.last_sample_ms = 0.0;
        }
        self.stage = "pouring".into();
        self.prep_coffee_g = None;
        self.prep_suspicious_hardware = false;
        self.prep_grounds_auto_tared_g = None;
        self.prep_detected_brewer_label = None;
        self.prep_detected_brewer_weight_g = None;
        self.prep_detected_brewer_source = None;
        self.prep_pending_dose_g = None;
        self.prep_auto_arm_progress = 0.0;
        self.prep_auto_arm_suppressed = false;
        self.prep_suppressed_raw_g = None;
        self.ready_lift_since_ms = None;
        self.pause_auto_save_sec = None;
        self.stability.reset();
        self.prep_hardware_stability.reset();
        self.prep_coffee_stability.reset();
        self.prep_bean_capture_stability.reset();
        self.prep_captured_rig_stability.reset();
        self.empty_pause_stability.reset();
        self.pause_resume_rise.reset(water_g, Some(now_ms));
        self.prep_water_pour_rise.reset(0.0, None);
    }

    fn advance_completed_targets(&mut self) {
        while let Some(target) = self.pour_targets.get(self.completed_target_count) {
            let tolerance_g = (target.water_g * GUIDED_STOP_TOLERANCE_RATIO)
                .clamp(GUIDED_STOP_TOLERANCE_G, GUIDED_STOP_TOLERANCE_MAX_G);
            if self.peak_water_g >= target.stop_weight_g - tolerance_g {
                self.completed_target_count += 1;
            } else {
                break;
            }
        }
    }

    fn snapshot(&self) -> PourOverLiveState {
        PourOverLiveState {
            active: self.stage != "idle",
            run_id: Some(self.run_id.clone()),
            mode: self.mode.clone(),
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            stage: self.stage.clone(),
            dose_g: self.dose_g,
            base_dose_g: self.base_dose_g,
            temperature_c: self.temperature_c,
            target_water_g: self.target_water_g(),
            target_duration_ms: self.target_duration_ms,
            brewer_id: self.brewer_id.clone(),
            brewer_label: self.brewer_label.clone(),
            brewer_weight_g: self.brewer_weight_g,
            brewer_is_estimate: self.brewer_is_estimate,
            vessel_id: self.vessel_id.clone(),
            vessel_name: self.vessel_name.clone(),
            server_weight_g: self.server_weight_g,
            elapsed_ms: self.elapsed_ms.round(),
            weight_g: round_tenth(self.weight_g),
            flow_gps: round_tenth(self.flow_gps),
            stable: self.stable,
            active_pour_number: self.active_pour.as_ref().map(|p| p.number),
            active_target: self.active_target(),
            pour_targets: self.pour_targets.clone(),
            pours: self.pours.clone(),
            beverage_g: self.beverage_g,
            retained_g: self.retained_g,
            water_poured_g: round_tenth(self.peak_water_g),
            saved_file: self.saved_file.clone(),
            prep_rig_settled: self.prep_baseline_raw_g.is_some(),
            prep_coffee_g: self.prep_coffee_g,
            prep_suspicious_hardware: self.prep_suspicious_hardware,
            prep_dose_captured: self.prep_dose_captured,
            prep_captured_dose_g: self.prep_captured_dose_g,
            prep_grounds_auto_tared_g: self.prep_grounds_auto_tared_g,
            prep_detected_brewer_label: self.prep_detected_brewer_label.clone(),
            prep_detected_brewer_weight_g: self.prep_detected_brewer_weight_g,
            prep_detected_brewer_source: self.prep_detected_brewer_source.clone(),
            prep_auto_arm_progress: round_tenth(self.prep_auto_arm_progress * 10.0) / 10.0,
            pause_auto_save_sec: self.pause_auto_save_sec,
        }
    }

    /// Restarts the idle clock while the brew shows any sign of life (water, weight or
    /// stage) and returns how long it has been untouched.
    fn track_activity(&mut self, now: f64) -> f64 {
        let weight_moved =
            (self.raw_weight_g - self.last_activity_weight_g).abs() >= IDLE_ACTIVITY_DELTA_G;
        let stage_changed = self.stage != self.last_activity_stage;
        match self.last_activity_ms {
            Some(last_ms) if !weight_moved && !stage_changed && self.stage != "pouring" => {
                now - last_ms
            }
            _ => {
                self.last_activity_ms = Some(now);
                self.last_activity_weight_g = self.raw_weight_g;
                self.last_activity_stage.clone_from(&self.stage);
                0.0
            }
        }
    }

    fn to_history_record(&self, status: &str) -> Value {
        let completed_at = iso_now();
        let started_at = if self.started_at_iso.is_empty() {
            completed_at.clone()
        } else {
            self.started_at_iso.clone()
        };
        let mut samples = self.samples.clone();
        if samples.is_empty() {
            samples.push(RecordedSample {
                t: 0.0,
                w: round_tenth(self.peak_water_g),
                f: 0.0,
                p: 0,
            });
        }
        let recipe_targets: Vec<Value> = self
            .pour_targets
            .iter()
            .map(|t| {
                json!({
                    "number": t.number,
                    "startTimeMs": t.start_time_ms,
                    "stopWeightG": t.stop_weight_g,
                    "flowGps": t.flow_gps,
                    "flowRangeGps": t.flow_range_gps,
                })
            })
            .collect();
        json!({
            "schemaVersion": 4,
            "id": self.run_id,
            "brewType": "pour_over",
            "mode": self.mode,
            "name": self.profile_name,
            "source": "dial",
            "startedAt": started_at,
            "completedAt": completed_at,
            "recipe": {
                "profileId": self.profile_id,
                "profileName": self.profile_name,
                "doseG": self.dose_g,
                "temperatureC": self.temperature_c,
                "targetWaterG": self.target_water_g(),
                "targetDurationMs": self.target_duration_ms,
                "pourTargets": recipe_targets,
            },
            "measurements": {
                "emptyServerG": self.server_weight_g,
                "serverBaselineG": self.server_weight_g.unwrap_or(0.0),
                "brewerG": self.brewer_weight_g,
                "setupG": self.setup_weight_g(),
                "doseG": self.dose_g,
                "waterTemperatureC": self.temperature_c,
                "waterPouredG": round_tenth(self.peak_water_g),
                "beverageG": self.beverage_g,
                "retainedG": self.retained_g,
                "durationMs": self.elapsed_ms.round(),
                "status": status,
            },
            "pours": self.pours,
            "samples": samples,
            "completion": if status == "measured" {
                "brewer_removed"
            } else {
                "dial_fallback"
            },
            "sync": {
                "status": "pending",
                "attempts": 0,
                "uploadedAt": null,
            }
        })
    }
}

struct State {
    equipment: PourOverEquipmentContext,
    session: Option<LiveSession>,
}

pub struct PourOverSessionManager {
    equipment_path: PathBuf,
    state: Mutex<State>,
}

impl PourOverSessionManager {
    pub fn new(config_dir: PathBuf) -> Self {
        let equipment_path = config_dir
            .join("community-upload")
            .join(EQUIPMENT_CACHE_FILE);
        let equipment = load_equipment_cache(&equipment_path).unwrap_or_default();
        Self {
            equipment_path,
            state: Mutex::new(State {
                equipment,
                session: None,
            }),
        }
    }

    pub fn equipment(&self) -> PourOverEquipmentContext {
        self.state.lock().equipment.clone()
    }

    pub fn update_equipment(&self, context: PourOverEquipmentContext) {
        let _ = save_equipment_cache(&self.equipment_path, &context);
        self.state.lock().equipment = context;
    }

    pub fn snapshot(&self) -> PourOverLiveState {
        let guard = self.state.lock();
        guard
            .session
            .as_ref()
            .map(LiveSession::snapshot)
            .unwrap_or_else(PourOverLiveState::idle)
    }

    pub fn has_active_session(&self) -> bool {
        self.state
            .lock()
            .session
            .as_ref()
            .is_some_and(|s| s.stage != "idle" && s.stage != "result")
    }

    /// The user turned the knob or pressed a button on the machine: restart the idle clock.
    pub fn note_user_input(&self) {
        if let Some(session) = self.state.lock().session.as_mut() {
            session.last_activity_ms = None;
        }
    }

    pub fn emit_active_to(&self, app: &App, sid: &str) {
        let snap = self.snapshot();
        if snap.active {
            app.sio.emit_to(sid, "pour_over", &json!(snap));
        }
    }

    pub fn start_session(
        &self,
        app: &App,
        req: StartSessionRequest,
    ) -> Result<PourOverLiveState, String> {
        let (mode, profile_id, profile_name, base_dose_g, default_temp_c, target_dur, base_targets) =
            if req.mode == "profile" {
                let pid = req
                    .profile_id
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "profileId is required for profile mode".to_string())?;
                let profile = app
                    .pour_over
                    .get_profile(pid, false)
                    .map_err(|e| format!("Pour Over profile error: {}", e.class_name()))?
                    .ok_or_else(|| "Pour Over profile not found".to_string())?;
                let name = profile
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Pour Over")
                    .to_string();
                let (dose, temp, dur, targets) = parse_profile_targets(&profile);
                (
                    "profile".to_string(),
                    Some(pid.to_string()),
                    name,
                    dose,
                    temp,
                    dur,
                    targets,
                )
            } else {
                (
                    "free_pour".to_string(),
                    None,
                    "Free Pour".to_string(),
                    DEFAULT_FREE_POUR_DOSE_G,
                    DEFAULT_FREE_POUR_TEMP_C,
                    None,
                    Vec::new(),
                )
            };

        let requested_dose = req.dose_g.unwrap_or(base_dose_g);
        let (dose_g, pour_targets, delay_ms) =
            scale_pour_targets_with_delay(base_dose_g, &base_targets, requested_dose);
        let temperature_c = if let Some(temp) = req.temperature_c {
            if !temp.is_finite() || !(1.0..=100.0).contains(&temp) {
                return Err("temperatureC must be between 1 and 100".into());
            }
            round_tenth(temp)
        } else if default_temp_c.is_finite() && (1.0..=100.0).contains(&default_temp_c) {
            round_tenth(default_temp_c)
        } else {
            DEFAULT_FREE_POUR_TEMP_C
        };
        let scaled_target_dur = target_dur.map(|base| base + delay_ms);

        let snap = {
            let mut guard = self.state.lock();
            if let Some(existing) = guard.session.as_ref()
                && existing.brew_start_ms.is_some()
                && existing.stage != "idle"
                && existing.stage != "result"
            {
                return Err("A Pour Over brew is already in progress".into());
            }
            let resolved_brewer = guard
                .equipment
                .resolve_brewer(req.brewer_id.as_deref())
                .cloned();
            let (brewer_id, brewer_label, brewer_weight_g, brewer_is_estimate) =
                match (req.brewer_weight_g, resolved_brewer) {
                    (Some(explicit_g), Some(b)) => (
                        Some(b.id),
                        Some(b.label),
                        round_tenth(explicit_g.max(0.0)),
                        false,
                    ),
                    (Some(explicit_g), None) => (
                        req.brewer_id,
                        Some("Brewer".into()),
                        round_tenth(explicit_g.max(0.0)),
                        false,
                    ),
                    (None, Some(b)) => {
                        let eff = b.effective_weight();
                        (Some(b.id), Some(b.label), eff, b.is_estimate)
                    }
                    (None, None) => (None, None, 0.0, false),
                };

            // Always start in explicit setup (`waiting_for_rig`) — never auto-tare blindly.
            // Seed initial weight from the live scale sensor so frame 0 immediately reports
            // whatever is already on the scale (0.0 g when empty).
            let stage = "waiting_for_rig".to_string();
            let initial_raw_weight_g = round_tenth(
                app.machine
                    .data_sensors()
                    .weight
                    .as_f64()
                    .filter(|w| w.is_finite())
                    .unwrap_or(0.0),
            );

            let session = LiveSession {
                run_id: Uuid::new_v4().to_string(),
                mode,
                profile_id,
                profile_name,
                last_activity_stage: stage.clone(),
                stage,
                base_dose_g,
                prep_target_dose_g: dose_g,
                dose_g,
                temperature_c,
                base_targets: base_targets.clone(),
                pour_targets,
                base_target_duration_ms: target_dur,
                target_duration_ms: scaled_target_dur,
                brewer_id,
                brewer_label,
                brewer_weight_g,
                brewer_is_estimate,
                vessel_id: None,
                vessel_name: None,
                server_weight_g: None,
                started_at_iso: String::new(),
                brew_start_ms: None,
                elapsed_ms: 0.0,
                raw_weight_g: initial_raw_weight_g,
                prep_baseline_raw_g: None,
                prep_coffee_g: None,
                prep_suspicious_hardware: false,
                prep_dose_captured: false,
                prep_captured_dose_g: None,
                prep_grounds_added_after_arm: false,
                prep_grounds_cumulative_g: 0.0,
                prep_grounds_auto_tared_g: None,
                prep_detected_brewer_label: None,
                prep_detected_brewer_weight_g: None,
                prep_detected_brewer_source: None,
                prep_pending_dose_g: None,
                prep_auto_arm_progress: 0.0,
                prep_auto_arm_suppressed: false,
                prep_suppressed_raw_g: None,
                ready_lift_since_ms: None,
                ready_negative_stability: StabilityWindow::default(),
                ready_grounds_stability: StabilityWindow::default(),
                yield_lift_since_ms: None,
                last_activity_ms: None,
                last_activity_weight_g: initial_raw_weight_g,
                pause_auto_save_sec: None,
                water_baseline_raw_g: None,
                last_valid_load_raw_g: None,
                lift_candidate_ms: None,
                completed_target_count: 0,
                weight_g: initial_raw_weight_g,
                flow_gps: 0.0,
                stable: false,
                committed_water_g: 0.0,
                peak_water_g: 0.0,
                last_peak_filter_ms: None,
                clean_weight_g: 0.0,
                clean_weight_time_ms: None,
                water_history: VecDeque::new(),
                disturbance_active: false,
                disturbance_start_ms: None,
                disturbance_pre_weight_g: 0.0,
                disturbance_stability: StabilityWindow::default(),
                disturbance_rise: SmoothRiseTracker::default(),
                pause_resume_rise: SmoothRiseTracker::default(),
                prep_water_pour_rise: SmoothRiseTracker::default(),
                flow_estimator: PourFlowEstimator::default(),
                last_sample_ms: 0.0,
                detector: PourDetector::default(),
                stability: StabilityWindow::default(),
                prep_hardware_stability: StabilityWindow::default(),
                prep_coffee_stability: StabilityWindow::default(),
                prep_bean_capture_stability: StabilityWindow::default(),
                prep_captured_rig_stability: StabilityWindow::default(),
                empty_pause_stability: StabilityWindow::default(),
                yield_stability: StabilityWindow::default(),
                active_pour: None,
                pours: Vec::new(),
                samples: Vec::new(),
                beverage_g: None,
                retained_g: None,
                saved_file: None,
                saved: false,
                saving: false,
                consecutive_bad_weight_frames: 0,
            };
            let snap = session.snapshot();
            guard.session = Some(session);
            snap
        };

        app.sio.emit("pour_over", &json!(snap));
        app.community.tap_pour_over_snapshot(&snap);
        Ok(snap)
    }

    pub fn update_session(
        &self,
        app: &App,
        req: UpdateSessionRequest,
    ) -> Result<PourOverLiveState, String> {
        let mut equipment_to_persist: Option<PourOverEquipmentContext> = None;
        let snap = {
            let mut guard = self.state.lock();
            let equipment_snapshot = guard.equipment.clone();
            let Some(session) = guard.session.as_mut() else {
                return Err("No active Pour Over session".into());
            };
            let lift_brew_elapsed_ms = session
                .lift_candidate_ms
                .zip(session.brew_start_ms)
                .map_or(session.elapsed_ms, |(lift_ms, start_ms)| {
                    (lift_ms - start_ms).max(0.0)
                });
            let can_back_to_prep_from_accidental_pause = req.back_to_prep == Some(true)
                && session.stage == "paused"
                && session.pours.len() <= 1
                && lift_brew_elapsed_ms < AUTO_FINISH_MIN_ELAPSED_MS;
            if session.brew_start_ms.is_some()
                && !can_back_to_prep_from_accidental_pause
                && (req.dose_g.is_some()
                    || req.brewer_id.is_some()
                    || req.prep_zero == Some(true)
                    || req.arm_ready == Some(true)
                    || req.back_to_prep == Some(true)
                    || req.tare_now == Some(true))
            {
                return Err("Cannot change setup or tare after pouring has started".into());
            }

            if let Some(new_dose) = req.dose_g {
                session.apply_scaled_dose(new_dose);
                session.prep_target_dose_g = session.dose_g;
                if session.prep_dose_captured {
                    session.prep_captured_dose_g = Some(session.dose_g);
                }
            }
            if req.clear_captured_dose == Some(true) && session.brew_start_ms.is_none() {
                session.prep_dose_captured = false;
                session.prep_captured_dose_g = None;
                session.prep_grounds_added_after_arm = false;
                session.prep_grounds_auto_tared_g = None;
                session.prep_pending_dose_g = None;
                session.prep_auto_arm_progress = 0.0;
                session.prep_bean_capture_stability.reset();
                session.prep_captured_rig_stability.reset();
                if session.stage == "ready" {
                    session.stage = "waiting_for_rig".into();
                    session.water_baseline_raw_g = None;
                    session.prep_auto_arm_suppressed = true;
                    session.prep_suppressed_raw_g = Some(session.raw_weight_g);
                    session.reset_prep_state(true);
                    session.weight_g = session.raw_weight_g;
                }
            }
            // Any explicit user interaction restarts the idle clock.
            session.last_activity_ms = None;
            if let Some(temp) = req.temperature_c
                && temp.is_finite()
                && (50.0..=100.0).contains(&temp)
            {
                session.temperature_c = round_tenth(temp);
            }
            if let Some(ref bid) = req.brewer_id
                && let Some(found) = equipment_snapshot.resolve_brewer(Some(bid))
            {
                session.brewer_id = Some(found.id.clone());
                session.brewer_label = Some(found.label.clone());
                session.brewer_weight_g = found.effective_weight();
                session.brewer_is_estimate = found.is_estimate;
            }
            if let Some(bw) = req.brewer_weight_g
                && bw.is_finite()
                && (0.0..=2500.0).contains(&bw)
            {
                session.brewer_weight_g = round_tenth(bw);
                session.brewer_is_estimate = false;
                if let Some(label) = req.brewer_label.clone() {
                    session.brewer_label = Some(label);
                }
            }
            if let Some(sw) = req.server_weight_g
                && sw.is_finite()
                && (0.0..=3000.0).contains(&sw)
            {
                session.server_weight_g = Some(round_tenth(sw));
                if let Some(vessel) = equipment_snapshot.match_vessel(sw) {
                    session.vessel_id = Some(vessel.id.clone());
                    session.vessel_name = Some(vessel.name.clone());
                } else if let Some(name) = req.vessel_name {
                    session.vessel_name = Some(name);
                }
            }

            // Persist calibrated dry brewer weight locally so offline brews reuse it immediately.
            if req.save_brewer_weight == Some(true)
                && session.brewer_weight_g > 0.0
                && let Some(ref bid) = session.brewer_id
            {
                let mut next_eq = equipment_snapshot.clone();
                if let Some(existing) = next_eq
                    .brewers
                    .iter_mut()
                    .find(|b| b.id == *bid || b.variant_id.as_deref() == Some(bid.as_str()))
                {
                    existing.weight_g = session.brewer_weight_g;
                    existing.effective_weight_g = session.brewer_weight_g;
                    existing.weight_source = "measured".into();
                    existing.is_estimate = false;
                    equipment_to_persist = Some(next_eq);
                }
            }

            // Physical Tare button in Setup -> atomic prep baseline -> `weigh_coffee`
            if req.prep_zero == Some(true) {
                if session.stage == "ready" {
                    // Undo Ready -> return cleanly to Setup without immediately re-arming.
                    session.stage = "waiting_for_rig".into();
                    session.water_baseline_raw_g = None;
                    session.prep_auto_arm_suppressed = true;
                    session.prep_suppressed_raw_g = Some(session.raw_weight_g);
                    session.reset_prep_state(false);
                    session.detector.reset();
                    session.stability.reset();
                    session.weight_g = session.raw_weight_g;
                } else if session.stage == "waiting_for_rig" || session.stage == "weigh_coffee" {
                    session.prep_baseline_raw_g = Some(session.raw_weight_g);
                    session.prep_coffee_g = Some(0.0);
                    session.prep_auto_arm_suppressed = false;
                    session.prep_suppressed_raw_g = None;
                    session.apply_scaled_dose(session.prep_target_dose_g);
                    session.reset_prep_state(false);
                    session.stage = "weigh_coffee".into();
                    session.weight_g = 0.0;
                    session.detector.reset();
                    session.stability.reset();
                }
            }

            // Explicit Back from Ready (or accidental <15s empty pause) -> Setup
            if req.back_to_prep == Some(true)
                && (session.stage == "ready" || can_back_to_prep_from_accidental_pause)
            {
                session.stage = "waiting_for_rig".into();
                session.brew_start_ms = None;
                session.elapsed_ms = 0.0;
                session.committed_water_g = 0.0;
                session.peak_water_g = 0.0;
                session.last_peak_filter_ms = None;
                session.reset_disturbance_state(0.0, None);
                session.flow_estimator.reset();
                session.lift_candidate_ms = None;
                session.beverage_g = None;
                session.retained_g = None;
                session.water_baseline_raw_g = None;
                session.prep_auto_arm_suppressed = true;
                session.prep_suppressed_raw_g = Some(session.raw_weight_g);
                session.reset_prep_state(false);
                session.detector.reset();
                session.stability.reset();
                session.yield_stability.reset();
                session.samples.clear();
                session.pours.clear();
                session.active_pour = None;
                session.completed_target_count = 0;
                session.last_sample_ms = 0.0;
                session.weight_g = session.raw_weight_g;
                session.flow_gps = 0.0;
            }

            // Press Dial ("Start Brew") or legacy `tare_now: true` -> atomic software zero -> `ready`
            if (req.arm_ready == Some(true) || req.tare_now == Some(true))
                && (session.stage == "waiting_for_rig"
                    || session.stage == "weigh_coffee"
                    || session.stage == "ready")
            {
                session.arm_ready(&equipment_snapshot);
            }

            let snap = session.snapshot();
            if let Some(ref updated_eq) = equipment_to_persist {
                guard.equipment = updated_eq.clone();
            }
            snap
        };

        if let Some(updated_eq) = equipment_to_persist {
            let _ = save_equipment_cache(&self.equipment_path, &updated_eq);
        }
        app.sio.emit("pour_over", &json!(snap));
        app.community.tap_pour_over_snapshot(&snap);
        Ok(snap)
    }

    pub fn finish_session(&self, app: &App) -> Result<PourOverLiveState, String> {
        let record_to_save = self.prepare_finish_record()?;
        if let Some(record) = record_to_save {
            let _ = self.persist_record_sync(app, record);
        }
        let snap = self.snapshot();
        app.sio.emit("pour_over", &json!(snap));
        app.community.tap_pour_over_snapshot(&snap);
        Ok(snap)
    }

    pub async fn finish_session_async(&self, app: &Arc<App>) -> Result<PourOverLiveState, String> {
        let record_to_save = self.prepare_finish_record()?;
        if let Some(record) = record_to_save {
            self.persist_record_async(Arc::clone(app), record).await?;
        }
        let snap = self.snapshot();
        app.sio.emit("pour_over", &json!(snap));
        app.community.tap_pour_over_snapshot(&snap);
        Ok(snap)
    }

    fn prepare_finish_record(&self) -> Result<Option<Value>, String> {
        let mut guard = self.state.lock();
        let Some(session) = guard.session.as_mut() else {
            return Err("No active Pour Over session".into());
        };
        if session.stage == "result" && (session.saved || session.saving) {
            return Ok(None);
        }
        // Middle ground for finishing before any pour starts: reset cleanly to `idle`
        // and return 200 without saving an empty 0 g record or syncing to Community.
        if session.brew_start_ms.is_none() {
            guard.session = None;
            return Ok(None);
        }

        // If user paused by lifting the dripper off a server and brewer weight is known,
        // compute beverage yield cleanly when plausible; otherwise save water poured cleanly.
        // `PourOverMeasurements.status` contract allows only `"measured"` or `"skipped"`.
        let mut status_label = "skipped";
        if let Some(lift_ms) = session.lift_candidate_ms
            && let Some(start_ms) = session.brew_start_ms
        {
            session.elapsed_ms = (lift_ms - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
        }
        if session.active_pour.is_some() {
            let end_w = if session.disturbance_active {
                session.disturbance_pre_weight_g
            } else {
                session.weight_g
            };
            let elapsed_ms = session.elapsed_ms;
            session.finalize_active_pour(elapsed_ms, Some(end_w));
        }
        if session.stage == "paused"
            && session.brewer_weight_g > 0.0
            && let Some(water_base) = session.water_baseline_raw_g
        {
            let signed_delta = session.raw_weight_g - water_base;
            if let BrewWeightClass::Plausible(bev) = classify_brew_weight_candidate(
                signed_delta,
                session.setup_weight_g(),
                session.peak_water_g,
            ) {
                session.beverage_g = Some(bev);
                session.retained_g = Some(round_tenth((session.peak_water_g - bev).max(0.0)));
                status_label = "measured";
            }
        }

        session.active_pour = None;
        session.stage = "result".into();
        if !session.saved && !session.saving {
            session.saving = true;
            Ok(Some(session.to_history_record(status_label)))
        } else {
            Ok(None)
        }
    }

    pub fn abort_session(&self, app: &App) -> PourOverLiveState {
        self.state.lock().session = None;
        let idle = PourOverLiveState::idle();
        app.sio.emit("pour_over", &json!(idle));
        app.community.tap_pour_over_snapshot(&idle);
        idle
    }

    /// Feed a live scale frame (`raw_weight_g`, `flow_gps`) into the active Pour Over
    /// session. Synchronous entry point used by unit tests.
    pub fn tick_scale_frame(
        &self,
        app: &App,
        now_ms: Option<f64>,
        raw_weight_g: f64,
        flow_gps: f64,
    ) {
        let (snap_opt, auto_finish_record) = self.step_scale_frame(now_ms, raw_weight_g, flow_gps);
        if let Some(record) = auto_finish_record {
            let _ = self.persist_record_sync(app, record);
            let final_snap = self.snapshot();
            app.sio.emit("pour_over", &json!(final_snap));
            app.community.tap_pour_over_snapshot(&final_snap);
        } else if let Some(snap) = snap_opt {
            app.sio.emit("pour_over", &json!(snap));
            app.community.tap_pour_over_snapshot(&snap);
        }
    }

    fn step_scale_frame(
        &self,
        now_ms: Option<f64>,
        raw_weight_g: f64,
        flow_gps: f64,
    ) -> (Option<PourOverLiveState>, Option<Value>) {
        let now = now_ms.unwrap_or_else(monotonic_now_ms);

        let mut guard = self.state.lock();
        let equipment_snapshot = guard.equipment.clone();
        let Some(session) = guard.session.as_mut() else {
            return (None, None);
        };
        if session.stage == "idle" || session.stage == "result" {
            return (None, None);
        }

        let raw_weight_g = if raw_weight_g.is_finite() {
            session.consecutive_bad_weight_frames = 0;
            raw_weight_g
        } else {
            session.consecutive_bad_weight_frames =
                session.consecutive_bad_weight_frames.saturating_add(1);
            if session.consecutive_bad_weight_frames < MAX_IGNORED_NON_FINITE_WEIGHT_FRAMES {
                return (None, None);
            }
            if session.consecutive_bad_weight_frames == MAX_IGNORED_NON_FINITE_WEIGHT_FRAMES {
                tracing::warn!(
                    frames = session.consecutive_bad_weight_frames,
                    "Sustained non-finite scale weight frames during Pour Over session"
                );
            }
            0.0
        };
        let flow_gps = if flow_gps.is_finite() { flow_gps } else { 0.0 };

        session.raw_weight_g = raw_weight_g;
        session.flow_gps = flow_gps;
        let mut auto_record: Option<Value> = None;

        // Nobody is brewing: an untouched Setup/Ready is discarded after 5 minutes, and a brew
        // left in `waiting`, `drawdown` or `paused` is finished and saved after 10. The rule lives
        // here, not in a client, so it holds whoever started the brew, and an abandoned brew
        // neither keeps the Dial awake nor blocks the next one.
        let idle_ms = session.track_activity(now);
        if session.brew_start_ms.is_none() {
            if idle_ms >= PREP_IDLE_TIMEOUT_MS {
                guard.session = None;
                return (Some(PourOverLiveState::idle()), None);
            }
        } else if idle_ms >= ABANDONED_BREW_TIMEOUT_MS {
            tracing::info!(
                run_id = session.run_id,
                stage = session.stage,
                "Finishing a Pour Over brew nobody touched for 10 minutes"
            );
            // The same end as the user pressing Finish, which takes the lock itself.
            drop(guard);
            let record = self.prepare_finish_record().unwrap_or_default();
            return (Some(self.snapshot()), record);
        }

        // Phase 0: Unified Setup (`waiting_for_rig` | `weigh_coffee`)
        // Auto-latches Brewer + Server once settled (>= 20g for 0.6s), shows live coffee delta
        // as grounds are added, auto-re-zeros heavy/known hardware, flags uncalibrated
        // lightweight brewers with amber "BREWER? PRESS TARE", and auto-arms `ready` once a
        // plausible coffee dose (75%–140% of recipe target) settles for 2.0s.
        let snap = if session.stage == "waiting_for_rig" || session.stage == "weigh_coffee" {
            // Re-enable auto-arm if the user meaningfully changes weight after backing out.
            if session.prep_auto_arm_suppressed
                && let Some(suppressed_w) = session.prep_suppressed_raw_g
                && (raw_weight_g - suppressed_w).abs() >= 2.0
            {
                session.prep_auto_arm_suppressed = false;
                session.prep_suppressed_raw_g = None;
            }

            let min_auto = (session.prep_target_dose_g * PREP_COFFEE_MIN_RATIO).max(5.0);
            let max_auto =
                (session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO).min(PREP_HARDWARE_MAX_DOSE_G);
            let min_rig_for_auto_arm = session.min_auto_arm_rig_weight_g();

            // Bean-first mode: user already weighed whole beans on the scale and lifted
            // the dosing cup to grind. As soon as Brewer + Server settles on the scale,
            // auto-arm `ready` directly instead of asking for coffee again.
            if session.prep_dose_captured && session.stage == "waiting_for_rig" {
                session.weight_g = raw_weight_g;
                session.prep_coffee_g = None;
                session.prep_suspicious_hardware = false;
                session.prep_hardware_stability.reset();
                session.prep_coffee_stability.reset();
                session.prep_bean_capture_stability.reset();
                if !session.prep_auto_arm_suppressed && raw_weight_g >= min_rig_for_auto_arm {
                    let rig_ready = session.prep_captured_rig_stability.update(
                        now,
                        raw_weight_g,
                        PREP_RIG_STABLE_RANGE_G,
                        PREP_CAPTURED_RIG_ARM_MS,
                    );
                    session.stable =
                        session
                            .stability
                            .update(now, raw_weight_g, PREP_RIG_STABLE_RANGE_G, 400.0);
                    session.prep_auto_arm_progress = session
                        .prep_captured_rig_stability
                        .progress(now, PREP_CAPTURED_RIG_ARM_MS);
                    if rig_ready {
                        session.arm_ready(&equipment_snapshot);
                    }
                } else {
                    session.prep_captured_rig_stability.reset();
                    session.prep_auto_arm_progress = 0.0;
                    if raw_weight_g >= PREP_RIG_MIN_WEIGHT_G {
                        session.stable = session.stability.update(
                            now,
                            raw_weight_g,
                            PREP_RIG_STABLE_RANGE_G,
                            400.0,
                        );
                    } else {
                        session.stable = false;
                        session.stability.reset();
                    }
                }
                return (Some(session.snapshot()), auto_record);
            }

            // 1. Detect lift/removal (e.g. lifting dosing cup to grind, or dumping rinse water).
            if let Some(base) = session.prep_baseline_raw_g
                && raw_weight_g < base - 5.0
            {
                let captured_from_cup = if let Some(pending) = session.prep_pending_dose_g {
                    Some(pending)
                } else if session.stage == "waiting_for_rig"
                    && (min_auto..=max_auto).contains(&base)
                    && session.prep_coffee_g.unwrap_or(0.0) <= 0.5
                    && raw_weight_g <= 1.5
                {
                    Some(round_tenth(base))
                } else {
                    None
                };
                session.stage = "waiting_for_rig".into();
                session.reset_prep_state(true);
                session.prep_auto_arm_suppressed = false;
                session.prep_suppressed_raw_g = None;
                session.stability.reset();
                if let Some(captured) = captured_from_cup {
                    session.lock_captured_dose(captured);
                } else {
                    session.apply_scaled_dose(session.prep_target_dose_g);
                }
            }

            if let Some(base) = session.prep_baseline_raw_g {
                let coffee_g = round_tenth((raw_weight_g - base).max(0.0));
                let can_pour_from_settled_rig =
                    session.stage == "weigh_coffee" || base >= min_rig_for_auto_arm;
                if !session.prep_auto_arm_suppressed
                    && can_pour_from_settled_rig
                    && session
                        .prep_water_pour_rise
                        .update_continuous_pour(now, coffee_g, max_auto)
                {
                    let rise_start_ms = session.prep_water_pour_rise.start_ms.unwrap_or(now);
                    session.start_pour_from_prep(
                        base,
                        raw_weight_g,
                        rise_start_ms,
                        now,
                        &equipment_snapshot,
                    );
                    return (Some(session.snapshot()), auto_record);
                }
                session.prep_coffee_g = Some(coffee_g);
                session.weight_g = if session.stage == "weigh_coffee" {
                    coffee_g
                } else {
                    raw_weight_g
                };
                session.stable = session.stability.update(now, coffee_g, 0.5, 400.0);

                let upper_dose_bound =
                    (session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO).max(PREP_SUSPICIOUS_MIN_G);
                let matches_known_brewer = coffee_g >= 30.0
                    && coffee_g > session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO
                    && session.matches_known_brewer_or_cluster(&equipment_snapshot, coffee_g);

                if coffee_g > PREP_HARDWARE_MAX_DOSE_G || matches_known_brewer {
                    // Heavy hardware (>60g) or known brewer weight placed on top of server:
                    // wait 0.6s steady, identify/measure the dripper, then re-zero to ADD COFFEE.
                    session.prep_suspicious_hardware = false;
                    session.prep_auto_arm_progress = 0.0;
                    session.prep_pending_dose_g = None;
                    session.prep_bean_capture_stability.reset();
                    session.prep_coffee_stability.reset();
                    if session.prep_hardware_stability.update(
                        now,
                        raw_weight_g,
                        PREP_RIG_STABLE_RANGE_G,
                        PREP_RIG_STABLE_MS,
                    ) {
                        let added_hardware_g = round_tenth((raw_weight_g - base).max(0.0));
                        session.detect_sequential_brewer(
                            &equipment_snapshot,
                            added_hardware_g,
                            base,
                        );
                        session.prep_baseline_raw_g = Some(raw_weight_g);
                        session.prep_coffee_g = Some(0.0);
                        if session.stage == "weigh_coffee" {
                            session.weight_g = 0.0;
                        }
                        session.prep_hardware_stability.reset();
                        session.apply_scaled_dose(session.prep_target_dose_g);
                    }
                } else if coffee_g > upper_dose_bound {
                    // Uncalibrated lightweight brewer (e.g. 35–60g plastic V60 on top of server):
                    // never auto-arm and flag clearly with amber "BREWER? PRESS TARE".
                    session.prep_suspicious_hardware = true;
                    session.prep_auto_arm_progress = 0.0;
                    session.prep_pending_dose_g = None;
                    session.prep_bean_capture_stability.reset();
                    session.prep_hardware_stability.reset();
                    session.prep_coffee_stability.reset();
                } else {
                    session.prep_suspicious_hardware = false;
                    session.prep_hardware_stability.reset();
                    if coffee_g >= 5.0 {
                        session.apply_scaled_dose(coffee_g);
                    } else if coffee_g < 0.5 {
                        session.prep_pending_dose_g = None;
                        session.prep_bean_capture_stability.reset();
                        session.apply_scaled_dose(session.prep_target_dose_g);
                    }

                    if (min_auto..=max_auto).contains(&coffee_g) {
                        if session.prep_bean_capture_stability.update(
                            now,
                            coffee_g,
                            PREP_BEAN_CAPTURE_STABLE_RANGE_G,
                            PREP_BEAN_CAPTURE_STABLE_MS,
                        ) {
                            session.prep_pending_dose_g = Some(coffee_g);
                        }
                    } else {
                        session.prep_bean_capture_stability.reset();
                        if coffee_g < min_auto - 1.0 {
                            session.prep_pending_dose_g = None;
                        }
                    }

                    let can_auto_arm_on_this_load =
                        session.stage == "weigh_coffee" || raw_weight_g >= min_rig_for_auto_arm;
                    if !session.prep_auto_arm_suppressed
                        && can_auto_arm_on_this_load
                        && (min_auto..=max_auto).contains(&coffee_g)
                    {
                        let ready_now = session.prep_coffee_stability.update(
                            now,
                            coffee_g,
                            PREP_COFFEE_AUTO_ARM_STABLE_RANGE_G,
                            PREP_COFFEE_AUTO_ARM_STABLE_MS,
                        );
                        session.prep_auto_arm_progress = session
                            .prep_coffee_stability
                            .progress(now, PREP_COFFEE_AUTO_ARM_STABLE_MS);
                        if ready_now {
                            session.arm_ready(&equipment_snapshot);
                        }
                    } else {
                        session.prep_coffee_stability.reset();
                        session.prep_auto_arm_progress = 0.0;
                    }
                }
            } else {
                // Scale empty or waiting for Brewer + Server (or tared-cup beans) to settle.
                session.weight_g = raw_weight_g;
                session.prep_coffee_g = None;
                session.prep_suspicious_hardware = false;
                session.prep_auto_arm_progress = 0.0;
                session.prep_hardware_stability.reset();
                session.prep_coffee_stability.reset();

                if let Some(pending) = session.prep_pending_dose_g
                    && raw_weight_g < pending - 3.0
                {
                    session.lock_captured_dose(pending);
                    session.stability.reset();
                    return (Some(session.snapshot()), auto_record);
                }

                if (min_auto..=max_auto).contains(&raw_weight_g)
                    && raw_weight_g < PREP_RIG_MIN_WEIGHT_G
                {
                    let rounded = round_tenth(raw_weight_g);
                    session.apply_scaled_dose(rounded);
                    let beans_steady = session.prep_bean_capture_stability.update(
                        now,
                        raw_weight_g,
                        PREP_BEAN_CAPTURE_STABLE_RANGE_G,
                        PREP_BEAN_CAPTURE_STABLE_MS,
                    );
                    session.stable = beans_steady;
                    if beans_steady {
                        session.prep_pending_dose_g = Some(rounded);
                    }
                    session.stability.reset();
                } else if raw_weight_g >= PREP_RIG_MIN_WEIGHT_G {
                    session.prep_bean_capture_stability.reset();
                    let settled = session.stability.update(
                        now,
                        raw_weight_g,
                        PREP_RIG_STABLE_RANGE_G,
                        PREP_RIG_STABLE_MS,
                    );
                    session.stable = settled;
                    if settled {
                        session.prep_baseline_raw_g = Some(raw_weight_g);
                        session.prep_coffee_g = Some(0.0);
                        session.prep_water_pour_rise.reset(0.0, Some(now));
                        session
                            .try_unique_vessel_brewer_pair_match(&equipment_snapshot, raw_weight_g);
                        session.stability.reset();
                    }
                } else {
                    session.prep_bean_capture_stability.reset();
                    session.stable = false;
                    session.stability.reset();
                }
            }
            Some(session.snapshot())
        } else if session.stage == "paused" {
            // Dripper lifted: compute live beverage yield when a calibrated dripper is removed
            // leaving the server on the scale. Holding steady for 2.0s automatically finishes,
            // saves, and syncs the brew with zero button presses; setting the full rig back
            // down within that window resumes cleanly.
            if let Some(start_ms) = session.brew_start_ms {
                session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
            }
            let mut auto_finished = false;
            let lift_brew_elapsed_ms = session
                .lift_candidate_ms
                .zip(session.brew_start_ms)
                .map_or(session.elapsed_ms, |(lift_ms, start_ms)| {
                    (lift_ms - start_ms).max(0.0)
                });
            if session.brewer_weight_g > 0.0
                && session.peak_water_g >= AUTO_FINISH_MIN_WATER_G
                && lift_brew_elapsed_ms >= AUTO_FINISH_MIN_ELAPSED_MS
                && let Some(water_base) = session.water_baseline_raw_g
            {
                let signed_delta = raw_weight_g - water_base;
                if let BrewWeightClass::Plausible(bev) = classify_brew_weight_candidate(
                    signed_delta,
                    session.setup_weight_g(),
                    session.peak_water_g,
                ) {
                    session.beverage_g = Some(bev);
                    session.retained_g = Some(round_tenth((session.peak_water_g - bev).max(0.0)));
                    let yield_since = *session.yield_lift_since_ms.get_or_insert(now);
                    let yield_stable = session.yield_stability.update(
                        now,
                        bev,
                        AUTO_FINISH_YIELD_STABLE_RANGE_G,
                        AUTO_FINISH_YIELD_STABLE_MS,
                    );
                    let yield_hold_reached = now - yield_since >= AUTO_FINISH_YIELD_MAX_WAIT_MS;
                    if yield_stable || yield_hold_reached {
                        if let Some(lift_ms) = session.lift_candidate_ms
                            && let Some(start_ms) = session.brew_start_ms
                        {
                            session.elapsed_ms =
                                (lift_ms - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                        }
                        session.active_pour = None;
                        session.yield_lift_since_ms = None;
                        session.stage = "result".into();
                        if !session.saved && !session.saving {
                            session.saving = true;
                            auto_record = Some(session.to_history_record("measured"));
                        }
                        auto_finished = true;
                    }
                } else {
                    session.yield_stability.reset();
                    session.yield_lift_since_ms = None;
                    session.beverage_g = None;
                    session.retained_g = None;
                }
            } else {
                session.yield_stability.reset();
                session.yield_lift_since_ms = None;
                session.beverage_g = None;
                session.retained_g = None;
            }

            if !auto_finished {
                // Whole-mug lift auto-save: if scale stays empty (< 15g) for 15s (3s once the recipe
                // is poured) after a real brew (>= 45s elapsed, >= 40g poured) with no calibrated
                // server yield, save cleanly.
                if session.beverage_g.is_none()
                    && raw_weight_g < EMPTY_SCALE_MAX_WEIGHT_G
                    && session.peak_water_g >= AUTO_FINISH_EMPTY_MIN_WATER_G
                    && lift_brew_elapsed_ms >= AUTO_FINISH_EMPTY_MIN_ELAPSED_MS
                {
                    let finish_ms = session.empty_scale_finish_ms();
                    let empty_done = session.empty_pause_stability.update(
                        now,
                        raw_weight_g,
                        LIFT_RETURN_STABLE_RANGE_G,
                        finish_ms,
                    );
                    let prog = session.empty_pause_stability.progress(now, finish_ms);
                    let rem = ((1.0 - prog) * (finish_ms / 1000.0)).ceil() as u32;
                    session.pause_auto_save_sec = Some(rem.max(1));
                    if empty_done {
                        if let Some(lift_ms) = session.lift_candidate_ms
                            && let Some(start_ms) = session.brew_start_ms
                        {
                            session.elapsed_ms =
                                (lift_ms - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                        }
                        session.active_pour = None;
                        session.pause_auto_save_sec = None;
                        session.stage = "result".into();
                        if !session.saved && !session.saving {
                            session.saving = true;
                            auto_record = Some(session.to_history_record("skipped"));
                        }
                        auto_finished = true;
                    }
                } else {
                    session.empty_pause_stability.reset();
                    session.pause_auto_save_sec = None;
                }
            }

            if !auto_finished {
                let water_base = session.water_baseline_raw_g.unwrap_or(0.0);
                let signed_water_g = raw_weight_g - water_base;
                let anchor_water_g = session.committed_water_g.max(session.peak_water_g);
                let min_resume_water_g = (anchor_water_g - LIFT_RETURN_MATCH_TOLERANCE_G).max(-2.0);
                let is_stable = session.stability.update(
                    now,
                    raw_weight_g,
                    LIFT_RETURN_STABLE_RANGE_G,
                    LIFT_RETURN_STABLE_MS,
                );
                session.stable = is_stable;
                let resumed_by_settle = is_stable
                    && session.beverage_g.is_none()
                    && signed_water_g >= min_resume_water_g;
                let resumed_by_pour = session.beverage_g.is_none()
                    && session
                        .pause_resume_rise
                        .update(now, signed_water_g, min_resume_water_g);

                if resumed_by_settle || resumed_by_pour {
                    // Full rig returned cleanly (either held steady after a lift-to-swirl, or
                    // set back down and immediately poured into) -> resume without getting stuck!
                    let rise_start_ms = session.pause_resume_rise.start_ms.unwrap_or(now);
                    let rise_start_w = session.pause_resume_rise.start_w.max(0.0);
                    let resumed_water_g = signed_water_g.max(anchor_water_g).max(0.0);
                    session.lift_candidate_ms = None;
                    session.yield_lift_since_ms = None;
                    session.beverage_g = None;
                    session.retained_g = None;
                    session.pause_auto_save_sec = None;
                    session.weight_g = resumed_water_g;
                    session.last_valid_load_raw_g = Some(raw_weight_g);
                    session.reset_disturbance_state(resumed_water_g, Some(now));
                    session.pause_resume_rise.reset(resumed_water_g, Some(now));
                    session.stability.reset();
                    session.yield_stability.reset();
                    session.empty_pause_stability.reset();
                    if resumed_by_pour {
                        let start_w = anchor_water_g.max(rise_start_w).min(resumed_water_g);
                        let span_s = ((now - rise_start_ms) / 1000.0).max(0.1);
                        let est_flow = plausible_peak_flow((resumed_water_g - start_w) / span_s);
                        session.flow_estimator.reanchor(now, resumed_water_g);
                        session.flow_gps = est_flow;
                        session.detector.reset();
                        session.detector.pouring = true;
                        session.detector.previous = Some(DetectorSample {
                            time_ms: now,
                            weight_g: resumed_water_g,
                            flow_gps: est_flow,
                        });
                        let brew_start = session.brew_start_ms.unwrap_or(now);
                        let next_num = (session.pours.len() + 1).min(MAX_POURS);
                        session.active_pour = Some(ActivePour {
                            number: next_num,
                            start_time_ms: (rise_start_ms - brew_start).max(0.0),
                            start_weight_g: start_w,
                            baseline_water_g: anchor_water_g,
                            peak_weight_g: resumed_water_g,
                            peak_flow_gps: est_flow,
                        });
                        session.committed_water_g = session.committed_water_g.max(start_w);
                        session.peak_water_g = session.peak_water_g.max(resumed_water_g);
                        session.stage = "pouring".into();
                    } else {
                        if resumed_water_g > anchor_water_g + MIN_RETAINED_POUR_G {
                            session.committed_water_g =
                                session.committed_water_g.max(resumed_water_g);
                            session.peak_water_g = session.peak_water_g.max(resumed_water_g);
                            session.advance_completed_targets();
                        }
                        session.flow_gps = 0.0;
                        session.flow_estimator.reanchor(now, resumed_water_g);
                        session.detector.reset();
                        session.stage = if session.recipe_poured() {
                            "drawdown".into()
                        } else {
                            "waiting".into()
                        };
                    }
                }
            }
            Some(session.snapshot())
        } else {
            // Active brewing stages: ready | pouring | waiting | drawdown
            let water_base = session.water_baseline_raw_g.unwrap_or(0.0);
            let signed_water_g = raw_weight_g - water_base;
            let weight_g = signed_water_g.max(0.0);

            // Pre-pour lift in `ready`:
            // - Short lift (< 2.5s, e.g. shake/tap to level the coffee bed): stay in `ready`
            //   and reset `PourDetector` so setting it back down never triggers a phantom pour!
            // - Sustained removal (>= 2.5s, e.g. dumping rinse water or starting over):
            //   drop cleanly back to Setup (`waiting_for_rig`).
            if session.stage == "ready"
                && session.brew_start_ms.is_none()
                && signed_water_g < -LIFT_DROP_THRESHOLD_G
            {
                session.detector.reset();
                session.flow_estimator.reset();
                session.weight_g = 0.0;
                session.flow_gps = 0.0;
                let since = *session.ready_lift_since_ms.get_or_insert(now);
                if now - since >= READY_LIFT_RESET_MS {
                    let captured_before_lift = if !session.prep_dose_captured {
                        session.prep_pending_dose_g
                    } else {
                        None
                    };
                    session.stage = "waiting_for_rig".into();
                    session.water_baseline_raw_g = None;
                    session.ready_lift_since_ms = None;
                    session.reset_prep_state(true);
                    if let Some(captured) = captured_before_lift {
                        session.lock_captured_dose(captured);
                    } else {
                        session.apply_scaled_dose(session.prep_target_dose_g);
                    }
                    session.weight_g = raw_weight_g;
                }
                Some(session.snapshot())
            } else if session.stage == "ready"
                && session.brew_start_ms.is_none()
                && session.ready_lift_since_ms.is_some()
            {
                // Returned after a quick shake-to-level -> re-anchor baseline cleanly
                // without triggering a phantom pour! If grounds landed during the shake,
                // record them so any remaining tail still auto-tares as grounds.
                session.ready_lift_since_ms = None;
                session.ready_negative_stability.reset();
                let delta_from_prev_base = round_tenth((raw_weight_g - water_base).max(0.0));
                if delta_from_prev_base >= 2.0
                    && session.is_grounds_addition_match(delta_from_prev_base)
                {
                    session.auto_tare_grounds_addition(
                        &equipment_snapshot,
                        raw_weight_g,
                        delta_from_prev_base,
                        now,
                    );
                } else {
                    session.water_baseline_raw_g = Some(raw_weight_g);
                    session.last_valid_load_raw_g = Some(raw_weight_g);
                    session.reset_disturbance_state(0.0, Some(now));
                    session.flow_estimator.reanchor(now, 0.0);
                    session.detector.reset();
                    session.weight_g = 0.0;
                    session.flow_gps = 0.0;
                }
                Some(session.snapshot())
            } else if session.stage == "ready"
                && session.brew_start_ms.is_none()
                && (-LIFT_DROP_THRESHOLD_G..=-READY_NEGATIVE_REZERO_MIN_G).contains(&signed_water_g)
            {
                // Swapping to a 3..20g lighter vessel while armed in Ready before pouring:
                // once steady for 600ms, re-zero baseline downward so Pour 1 keeps every gram.
                session.detector.reset();
                session.weight_g = 0.0;
                session.flow_gps = 0.0;
                if session.ready_negative_stability.update(
                    now,
                    raw_weight_g,
                    PREP_RIG_STABLE_RANGE_G,
                    PREP_RIG_STABLE_MS,
                ) {
                    session.water_baseline_raw_g = Some(raw_weight_g);
                    session.last_valid_load_raw_g = Some(raw_weight_g);
                    if session.brewer_weight_g > 0.0 && raw_weight_g > session.brewer_weight_g {
                        let est_server_g = round_tenth(
                            (raw_weight_g - session.brewer_weight_g - session.dose_g).max(0.0),
                        );
                        if est_server_g > 10.0 {
                            session.server_weight_g = Some(est_server_g);
                            if let Some(vessel) = equipment_snapshot.match_vessel(est_server_g) {
                                session.vessel_id = Some(vessel.id.clone());
                                session.vessel_name = Some(vessel.name.clone());
                            }
                        }
                    }
                    session.reset_disturbance_state(0.0, Some(now));
                    session.flow_estimator.reanchor(now, 0.0);
                    session.ready_negative_stability.reset();
                }
                Some(session.snapshot())
            } else if session.brew_start_ms.is_some()
                && (signed_water_g
                    < session.committed_water_g.max(session.peak_water_g) - LIFT_DROP_THRESHOLD_G
                    || signed_water_g < -10.0)
            {
                if let Some(start_ms) = session.brew_start_ms {
                    session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                }
                session.lift_candidate_ms = Some(now);
                // Preserve a genuine in-progress pour if the user lifted right after pouring
                // (e.g. lift-to-swirl), but discard a brief (< 2.5 s) disturbed press right
                // before a lift (e.g. flipping a Switch lever or grabbing the dripper).
                if let Some(ap) = session.active_pour.take() {
                    let elapsed_ms = session.elapsed_ms;
                    let pour_dur_ms = (elapsed_ms - ap.start_time_ms).max(0.0);
                    if session.disturbance_active && pour_dur_ms < 2500.0 {
                        session.committed_water_g = ap.baseline_water_g;
                        session.peak_water_g = ap.baseline_water_g;
                    } else {
                        let confirmed_w = session.committed_water_g.max(session.peak_water_g);
                        let safe_end_w = if session.disturbance_active
                            || ap.peak_weight_g > confirmed_w + 10.0
                        {
                            confirmed_w
                        } else {
                            ap.peak_weight_g
                        };
                        let clamped_end_ms = elapsed_ms.max(ap.start_time_ms);
                        let _ = session.commit_pour_record(ap, clamped_end_ms, Some(safe_end_w));
                    }
                }
                let anchor_water_g = session.committed_water_g.max(session.peak_water_g);
                session.last_valid_load_raw_g = Some(water_base + anchor_water_g);
                session.disturbance_active = false;
                session.disturbance_start_ms = None;
                session.disturbance_stability.reset();
                session.disturbance_rise.reset(signed_water_g, Some(now));
                session.pause_resume_rise.reset(signed_water_g, Some(now));
                session.flow_estimator.reset();
                session.flow_gps = 0.0;
                session.detector.reset();
                session.stability.reset();
                session.yield_stability.reset();
                let lift_brew_elapsed_ms = session
                    .brew_start_ms
                    .map_or(0.0, |start_ms| (now - start_ms).max(0.0));
                if session.brewer_weight_g > 0.0
                    && session.peak_water_g >= AUTO_FINISH_MIN_WATER_G
                    && lift_brew_elapsed_ms >= AUTO_FINISH_MIN_ELAPSED_MS
                    && let BrewWeightClass::Plausible(bev) = classify_brew_weight_candidate(
                        signed_water_g,
                        session.setup_weight_g(),
                        session.peak_water_g,
                    )
                {
                    session.beverage_g = Some(bev);
                    session.retained_g = Some(round_tenth((session.peak_water_g - bev).max(0.0)));
                    session.yield_lift_since_ms = Some(now);
                    let _ = session.yield_stability.update(
                        now,
                        bev,
                        AUTO_FINISH_YIELD_STABLE_RANGE_G,
                        AUTO_FINISH_YIELD_STABLE_MS,
                    );
                } else {
                    session.yield_lift_since_ms = None;
                    session.beverage_g = None;
                    session.retained_g = None;
                }
                if session.beverage_g.is_none()
                    && raw_weight_g < EMPTY_SCALE_MAX_WEIGHT_G
                    && session.peak_water_g >= AUTO_FINISH_EMPTY_MIN_WATER_G
                    && lift_brew_elapsed_ms >= AUTO_FINISH_EMPTY_MIN_ELAPSED_MS
                {
                    let finish_ms = session.empty_scale_finish_ms();
                    session.empty_pause_stability.reset();
                    let _ = session.empty_pause_stability.update(
                        now,
                        raw_weight_g,
                        LIFT_RETURN_STABLE_RANGE_G,
                        finish_ms,
                    );
                    session.pause_auto_save_sec = Some((finish_ms / 1000.0).ceil() as u32);
                } else {
                    session.empty_pause_stability.reset();
                    session.pause_auto_save_sec = None;
                }
                session.stage = "paused".into();
                Some(session.snapshot())
            } else {
                // Mechanical disturbance (dripper shake / swirl / bump / pre-lift grab) guard.
                if session.clean_weight_time_ms.is_none() {
                    session.clean_weight_g =
                        if session.stage == "ready" && session.brew_start_ms.is_none() {
                            0.0
                        } else {
                            weight_g
                        };
                    session.clean_weight_time_ms = Some(now);
                }
                let clean_dt_s =
                    ((now - session.clean_weight_time_ms.unwrap_or(now)) / 1000.0).max(0.25);
                let step_from_clean = weight_g - session.clean_weight_g;

                if !session.disturbance_active {
                    let reference_floor = session.clean_weight_g.max(session.committed_water_g);
                    let is_downward_dip = signed_water_g < -SHAKE_DROP_THRESHOLD_G
                        || weight_g < reference_floor - SHAKE_DROP_THRESHOLD_G;
                    let is_upward_impulse = step_from_clean > SHAKE_RATE_MIN_STEP_G
                        && step_from_clean / clean_dt_s > SHAKE_MAX_STEP_GPS;

                    if is_downward_dip || is_upward_impulse {
                        session.disturbance_active = true;
                        session.disturbance_start_ms = Some(now);
                        session.disturbance_pre_weight_g = session
                            .active_pour
                            .as_ref()
                            .map_or(session.committed_water_g, |ap| {
                                session.committed_water_g.max(ap.peak_weight_g)
                            });
                        session.disturbance_stability.reset();
                        session.disturbance_rise.reset(weight_g, Some(now));
                        session.water_history.clear();
                        session.detector.reset_candidate();
                        session
                            .flow_estimator
                            .reanchor(now, session.disturbance_pre_weight_g);
                        session.weight_g = session.disturbance_pre_weight_g;
                        session.flow_gps = 0.0;
                        if let Some(start_ms) = session.brew_start_ms {
                            session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                            if session.elapsed_ms - session.last_sample_ms >= SAMPLE_INTERVAL_MS {
                                session.last_sample_ms = session.elapsed_ms;
                                session.samples.push(RecordedSample {
                                    t: session.elapsed_ms.round(),
                                    w: round_tenth(session.disturbance_pre_weight_g),
                                    f: 0.0,
                                    p: session.active_pour.as_ref().map_or(0, |ap| ap.number),
                                });
                            }
                        }
                        return (Some(session.snapshot()), auto_record);
                    }
                } else {
                    if let Some(start_ms) = session.brew_start_ms {
                        session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                    }
                    let settled = session.disturbance_stability.update(
                        now,
                        weight_g,
                        SHAKE_SETTLE_RANGE_G,
                        SHAKE_SETTLE_MS,
                    );

                    // Also detect seamless resumption of clean pouring out of a brief swirl
                    // or bump using the local rise rate (not total jump / 0.1 s), without
                    // requiring a full 450 ms flat pause first.
                    // While still in `ready` expecting grounds, hold off on `resumed_pouring`
                    // as long as weight stays inside the expected coffee dose band so a fast
                    // single-shot 15g grounds dump settles and auto-tares instead of starting Pour 1.
                    let disturbance_elapsed_s =
                        (now - session.disturbance_start_ms.unwrap_or(now)) / 1000.0;
                    let awaiting_grounds_settle = session.stage == "ready"
                        && session.brew_start_ms.is_none()
                        && disturbance_elapsed_s <= PREP_READY_HARDWARE_MAX_SETTLE_S
                        && session.is_grounds_addition_candidate(weight_g);
                    let resumed_pouring = !awaiting_grounds_settle
                        && session.disturbance_rise.update(
                            now,
                            weight_g,
                            session.disturbance_pre_weight_g + 0.5,
                        );

                    if settled || resumed_pouring {
                        let disturbance_dur_s =
                            ((now - session.disturbance_start_ms.unwrap_or(now)) / 1000.0).max(0.5);

                        // Pre-pour grounds addition while `ready` after bean-first dose lock:
                        // auto-tare cleanly instead of counting grounds as Pour 1.
                        if settled
                            && !resumed_pouring
                            && session.stage == "ready"
                            && session.brew_start_ms.is_none()
                            && session.is_grounds_addition_match(weight_g)
                        {
                            session.auto_tare_grounds_addition(
                                &equipment_snapshot,
                                raw_weight_g,
                                weight_g,
                                now,
                            );
                            return (Some(session.snapshot()), auto_record);
                        }

                        // Pre-pour hardware addition while `ready` (e.g. placing the Brewer on top
                        // of a Server that already auto-armed): a discrete step settling quickly
                        // (<= 2.5 s) re-anchors water zero, whereas a multi-second rising bloom
                        // pour is never zeroed out.
                        if settled
                            && !resumed_pouring
                            && disturbance_dur_s <= PREP_READY_HARDWARE_MAX_SETTLE_S
                            && session.stage == "ready"
                            && session.brew_start_ms.is_none()
                            && weight_g >= PREP_READY_HARDWARE_ADD_MIN_G
                        {
                            let prev_base_raw_g = session.water_baseline_raw_g.unwrap_or(0.0);
                            session.detect_sequential_brewer(
                                &equipment_snapshot,
                                round_tenth(weight_g),
                                prev_base_raw_g,
                            );
                            session.water_baseline_raw_g = Some(raw_weight_g);
                            session.last_valid_load_raw_g = Some(raw_weight_g);
                            if session.server_weight_g.is_none()
                                && session.brewer_weight_g > 0.0
                                && raw_weight_g > session.brewer_weight_g
                            {
                                let est_server_g = round_tenth(
                                    (raw_weight_g - session.brewer_weight_g - session.dose_g)
                                        .max(0.0),
                                );
                                if est_server_g > 10.0 {
                                    session.server_weight_g = Some(est_server_g);
                                    if let Some(vessel) =
                                        equipment_snapshot.match_vessel(est_server_g)
                                    {
                                        session.vessel_id = Some(vessel.id.clone());
                                        session.vessel_name = Some(vessel.name.clone());
                                    }
                                }
                            }
                            session.reset_disturbance_state(0.0, Some(now));
                            session.flow_estimator.reanchor(now, 0.0);
                            session.weight_g = 0.0;
                            session.flow_gps = 0.0;
                            session.detector.reset();
                            return (Some(session.snapshot()), auto_record);
                        }

                        let net_gain_g = weight_g - session.disturbance_pre_weight_g;
                        let returned_to_baseline =
                            weight_g <= session.disturbance_pre_weight_g + MIN_RETAINED_POUR_G;
                        let plausible_net_pour = net_gain_g > MIN_RETAINED_POUR_G
                            && net_gain_g / disturbance_dur_s <= SHAKE_MAX_NET_POUR_GPS;

                        if returned_to_baseline || plausible_net_pour || resumed_pouring {
                            let recovered_weight_g = if returned_to_baseline {
                                session.committed_water_g.max(weight_g)
                            } else {
                                weight_g
                            };
                            let rise_start_ms = session.disturbance_rise.start_ms.unwrap_or(now);
                            let rise_start_w = session.disturbance_rise.start_w.max(0.0);
                            session.disturbance_active = false;
                            session.disturbance_start_ms = None;
                            session.disturbance_stability.reset();
                            session
                                .disturbance_rise
                                .reset(recovered_weight_g, Some(now));
                            session.clean_weight_g = recovered_weight_g;
                            session.clean_weight_time_ms = Some(now);
                            session.weight_g = recovered_weight_g;
                            if let Some(ap) = session.active_pour.as_mut() {
                                if recovered_weight_g < ap.peak_weight_g {
                                    ap.peak_weight_g = ap.start_weight_g.max(recovered_weight_g);
                                } else {
                                    ap.peak_weight_g = ap.peak_weight_g.max(recovered_weight_g);
                                }
                            }
                            if !returned_to_baseline {
                                session.committed_water_g =
                                    session.committed_water_g.max(recovered_weight_g);
                                session.peak_water_g =
                                    session.peak_water_g.max(session.committed_water_g);
                            }
                            session.last_valid_load_raw_g = Some(
                                session
                                    .water_baseline_raw_g
                                    .map_or(raw_weight_g, |base| base + recovered_weight_g),
                            );
                            session.water_history.clear();
                            session.water_history.push_back((now, recovered_weight_g));
                            session.flow_estimator.reanchor(now, recovered_weight_g);
                            session.flow_gps = if resumed_pouring {
                                let span_s = ((now - rise_start_ms) / 1000.0).max(0.1);
                                plausible_peak_flow(
                                    ((recovered_weight_g - rise_start_w) / span_s).max(0.0),
                                )
                            } else {
                                0.0
                            };
                            if resumed_pouring && session.active_pour.is_none() {
                                let baseline_w = session.disturbance_pre_weight_g.max(0.0);
                                if session.brew_start_ms.is_none() {
                                    session.brew_start_ms = Some(rise_start_ms);
                                    session.started_at_iso = iso_now();
                                }
                                let brew_start = session.brew_start_ms.unwrap_or(now);
                                let next_num = (session.pours.len() + 1).min(MAX_POURS);
                                session.active_pour = Some(ActivePour {
                                    number: next_num,
                                    start_time_ms: (rise_start_ms - brew_start).max(0.0),
                                    start_weight_g: baseline_w,
                                    baseline_water_g: baseline_w,
                                    peak_weight_g: recovered_weight_g,
                                    peak_flow_gps: session.flow_gps,
                                });
                                session.detector.pouring = true;
                                session.stage = "pouring".into();
                            }
                            session.detector.reanchor(DetectorSample {
                                time_ms: now,
                                weight_g: recovered_weight_g,
                                flow_gps: session.flow_gps,
                            });
                            if session.brew_start_ms.is_some()
                                && session.elapsed_ms - session.last_sample_ms >= SAMPLE_INTERVAL_MS
                            {
                                session.last_sample_ms = session.elapsed_ms;
                                session.samples.push(RecordedSample {
                                    t: session.elapsed_ms.round(),
                                    w: round_tenth(recovered_weight_g),
                                    f: round_tenth(session.flow_gps),
                                    p: session.active_pour.as_ref().map_or(0, |ap| ap.number),
                                });
                            }
                            return (Some(session.snapshot()), auto_record);
                        }
                    }

                    // Still disturbed: hold pre-shake weight & 0 flow so live numbers ignore the shake.
                    session.weight_g = session.disturbance_pre_weight_g;
                    session.flow_gps = 0.0;
                    if session.brew_start_ms.is_some()
                        && session.elapsed_ms - session.last_sample_ms >= SAMPLE_INTERVAL_MS
                    {
                        session.last_sample_ms = session.elapsed_ms;
                        session.samples.push(RecordedSample {
                            t: session.elapsed_ms.round(),
                            w: round_tenth(session.disturbance_pre_weight_g),
                            f: 0.0,
                            p: session.active_pour.as_ref().map_or(0, |ap| ap.number),
                        });
                    }
                    return (Some(session.snapshot()), auto_record);
                }

                let smoothed_flow = session.flow_estimator.update(now, weight_g);
                session.clean_weight_g = weight_g;
                session.clean_weight_time_ms = Some(now);
                session.weight_g = weight_g;
                session.flow_gps = smoothed_flow;
                session.last_valid_load_raw_g = Some(raw_weight_g);

                // Direct settled grounds catch in `ready`: covers fast 1-2 frame dumps
                // (e.g. +8.8g or +15g below SHAKE_MAX_STEP_GPS and below 3-sample PourStart)
                // that sit flat without triggering either disturbance_active or PourStart.
                if session.stage == "ready"
                    && session.brew_start_ms.is_none()
                    && session.is_grounds_addition_match(weight_g)
                {
                    if session.ready_grounds_stability.update(
                        now,
                        raw_weight_g,
                        PREP_RIG_STABLE_RANGE_G,
                        SHAKE_SETTLE_MS,
                    ) {
                        session.auto_tare_grounds_addition(
                            &equipment_snapshot,
                            raw_weight_g,
                            weight_g,
                            now,
                        );
                        return (Some(session.snapshot()), auto_record);
                    }
                } else {
                    session.ready_grounds_stability.reset();
                }

                if let Some(start_ms) = session.brew_start_ms {
                    session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                    let dt = session
                        .last_peak_filter_ms
                        .map_or(0.0, |prev| (now - prev).max(0.0));
                    session.water_history.push_back((now, weight_g));
                    while session.water_history.len() > 2
                        && session
                            .water_history
                            .front()
                            .is_some_and(|&(t, _)| t < now - WATER_CONFIRM_WINDOW_MS)
                    {
                        session.water_history.pop_front();
                    }
                    if session.water_history.len() >= 2
                        && let Some(&(oldest_t, _)) = session.water_history.front()
                        && now - oldest_t >= WATER_CONFIRM_MIN_SPAN_MS
                    {
                        let min_confirmed = session
                            .water_history
                            .iter()
                            .map(|&(_, w)| w)
                            .fold(f64::INFINITY, f64::min);
                        if min_confirmed.is_finite() {
                            session.committed_water_g =
                                session.committed_water_g.max(update_plausible_peak_weight(
                                    session.committed_water_g,
                                    min_confirmed,
                                    dt,
                                ));
                            session.peak_water_g =
                                session.peak_water_g.max(session.committed_water_g);
                        }
                    }
                    session.last_peak_filter_ms = Some(now);

                    if session.elapsed_ms - session.last_sample_ms >= SAMPLE_INTERVAL_MS {
                        session.last_sample_ms = session.elapsed_ms;
                        session.samples.push(RecordedSample {
                            t: session.elapsed_ms.round(),
                            w: round_tenth(weight_g),
                            f: round_tenth(plausible_peak_flow(smoothed_flow)),
                            p: session.active_pour.as_ref().map_or(0, |ap| ap.number),
                        });
                    }
                }

                let sample = DetectorSample {
                    time_ms: now,
                    weight_g,
                    flow_gps: flow_gps.min(smoothed_flow.max(0.0)),
                };
                match session
                    .detector
                    .process_with_committed(sample, session.committed_water_g)
                {
                    Some(DetectorEvent::PourStart(start_sample)) => {
                        let water_before = session.committed_water_g.max(session.peak_water_g);
                        if session.prep_grounds_added_after_arm {
                            session.prep_grounds_auto_tared_g = None;
                        }
                        session.prep_detected_brewer_label = None;
                        session.prep_detected_brewer_weight_g = None;
                        session.prep_detected_brewer_source = None;
                        if session.brew_start_ms.is_none() {
                            session.brew_start_ms = Some(start_sample.time_ms);
                            session.started_at_iso = iso_now();
                            session.committed_water_g = start_sample.weight_g.max(0.0);
                            session.peak_water_g = session.committed_water_g;
                            session.last_peak_filter_ms = Some(now);
                        }
                        let brew_start = session.brew_start_ms.unwrap_or(now);
                        let next_num = (session.pours.len() + 1).min(MAX_POURS);
                        session.active_pour = Some(ActivePour {
                            number: next_num,
                            start_time_ms: (start_sample.time_ms - brew_start).max(0.0),
                            start_weight_g: start_sample.weight_g.max(0.0),
                            baseline_water_g: water_before,
                            peak_weight_g: start_sample.weight_g.max(weight_g),
                            peak_flow_gps: plausible_peak_flow(start_sample.flow_gps)
                                .max(plausible_peak_flow(smoothed_flow)),
                        });
                        session.stage = "pouring".into();
                    }
                    Some(DetectorEvent::PourEnd(end_sample)) => {
                        if let Some(ap) = session.active_pour.take() {
                            let brew_start = session.brew_start_ms.unwrap_or(now);
                            let end_time_ms =
                                (end_sample.time_ms - brew_start).max(ap.start_time_ms);
                            let added_g = ap.peak_weight_g.max(end_sample.weight_g);
                            if session.pours.is_empty()
                                && end_time_ms <= PREP_GROUNDS_ADD_MAX_DURATION_MS
                                && session.is_grounds_addition_match(added_g)
                            {
                                session.auto_tare_grounds_addition(
                                    &equipment_snapshot,
                                    raw_weight_g,
                                    added_g,
                                    now,
                                );
                                return (Some(session.snapshot()), auto_record);
                            }
                            let baseline_water_g = ap.baseline_water_g;
                            if session.commit_pour_record(
                                ap,
                                end_time_ms,
                                Some(end_sample.weight_g),
                            ) {
                                session.stage = if session.recipe_poured() {
                                    "drawdown".into()
                                } else {
                                    "waiting".into()
                                };
                            } else {
                                // Rejected scale motion on first pour -> return to ready.
                                session.committed_water_g = baseline_water_g;
                                session.peak_water_g = baseline_water_g;
                                if session.pours.is_empty() {
                                    session.brew_start_ms = None;
                                    session.elapsed_ms = 0.0;
                                    session.samples.clear();
                                    session.last_sample_ms = 0.0;
                                    session.stage = "ready".into();
                                } else {
                                    session.stage = "waiting".into();
                                }
                            }
                        }
                    }
                    None => {
                        if let Some(ap) = session.active_pour.as_mut() {
                            ap.peak_weight_g = ap.peak_weight_g.max(weight_g);
                            ap.peak_flow_gps =
                                ap.peak_flow_gps.max(plausible_peak_flow(smoothed_flow));
                        }
                    }
                }
                Some(session.snapshot())
            }
        };
        (snap, auto_record)
    }

    /// Async wrapper used by `events::live()` so auto-finish SQLite/zstd writes
    /// run inside `tokio::task::spawn_blocking` and never stall the status loop.
    pub fn tick_scale_frame_async(
        &self,
        app: &Arc<App>,
        now_ms: Option<f64>,
        raw_weight_g: f64,
        flow_gps: f64,
    ) {
        let (snap_opt, auto_finish_record) = self.step_scale_frame(now_ms, raw_weight_g, flow_gps);
        if let Some(record) = auto_finish_record {
            if let Some(snap) = snap_opt {
                app.sio.emit("pour_over", &json!(snap));
                app.community.tap_pour_over_snapshot(&snap);
            }
            let app_clone = Arc::clone(app);
            tokio::spawn(async move {
                if app_clone
                    .pour_over_session
                    .persist_record_async(Arc::clone(&app_clone), record)
                    .await
                    .is_ok()
                {
                    let final_snap = app_clone.pour_over_session.snapshot();
                    app_clone.sio.emit("pour_over", &json!(final_snap));
                    app_clone.community.tap_pour_over_snapshot(&final_snap);
                }
            });
        } else if let Some(snap) = snap_opt {
            app.sio.emit("pour_over", &json!(snap));
            app.community.tap_pour_over_snapshot(&snap);
        }
    }

    async fn persist_record_async(&self, app: Arc<App>, record: Value) -> Result<(), String> {
        let app_for_blocking = Arc::clone(&app);
        tokio::task::spawn_blocking(move || {
            app_for_blocking
                .pour_over_session
                .persist_record_sync(&app_for_blocking, record)
        })
        .await
        .map_err(|e| format!("pour-over save task failed: {e}"))?
    }

    fn persist_record_sync(&self, app: &App, record: Value) -> Result<(), String> {
        let validated = match history::pour_over::PourOverSession::validate(&record) {
            Ok(v) => v,
            Err(err) => {
                if let Some(session) = self.state.lock().session.as_mut() {
                    session.saving = false;
                }
                tracing::error!(
                    details = %err.to_json(false),
                    "Could not validate backend-owned Pour Over session record"
                );
                return Err(format!(
                    "Pour Over record validation failed: {}",
                    err.to_json(false)
                ));
            }
        };
        let saved = match app
            .history
            .db()
            .and_then(|db| db.save_pour_over(&validated).map_err(|e| e.to_string()))
        {
            Ok(s) => s,
            Err(err) => {
                if let Some(session) = self.state.lock().session.as_mut() {
                    session.saving = false;
                }
                tracing::error!(error = %err, "Failed to persist backend-owned Pour Over session");
                return Err(err);
            }
        };
        let file = saved
            .history
            .get("file")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let id = saved
            .history
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if let Some(session) = self.state.lock().session.as_mut() {
            session.saving = false;
            session.saved = true;
            if !file.is_empty() {
                session.saved_file = Some(file.clone());
            }
        }
        if saved.created && !id.is_empty() {
            let _ = app.brew_events.send(BrewCompletedEvent {
                brew_type: BrewType::PourOver,
                id,
                file,
            });
        }
        Ok(())
    }
}

fn load_equipment_cache(path: &Path) -> Option<PourOverEquipmentContext> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_equipment_cache(path: &Path, context: &PourOverEquipmentContext) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "missing parent for equipment cache".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("create equipment dir: {e}"))?;
    let bytes = serde_json::to_vec_pretty(context).map_err(|e| format!("encode equipment: {e}"))?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("open tmp equipment: {e}"))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write tmp equipment: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename equipment cache: {e}"))
}

#[cfg(test)]
mod smooth_and_shake_tests {
    use super::*;

    #[test]
    fn flow_estimator_smooths_bursty_staircase_and_decays_cleanly_on_stop() {
        let mut est = PourFlowEstimator::default();
        let mut w = 0.0;
        let mut steady_flows = Vec::new();
        // Simulate a 4.5 g/s pour delivered as uneven alternating steps every 250 ms
        // (+0.4g, +1.85g, +0.4g, +1.85g -> average 4.5 g/s).
        for i in 0..40 {
            let t = (i as f64) * 250.0;
            if i > 0 {
                w += if i % 2 == 1 { 0.4 } else { 1.85 };
            }
            let f = est.update(t, w);
            if i >= 10 {
                steady_flows.push(f);
            }
        }
        let max_f = steady_flows.iter().copied().fold(0.0_f64, f64::max);
        let min_f = steady_flows.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            (4.0..=5.0).contains(&min_f) && (4.0..=5.0).contains(&max_f),
            "expected smooth flow near 4.5 g/s, got min={min_f} max={max_f}"
        );
        let max_step_jitter = steady_flows
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_step_jitter <= 0.6,
            "expected low frame-to-frame jitter, got {max_step_jitter}"
        );

        // Stop pouring -> decays to 0.0 g/s within ~1.2 s.
        let stop_start = 40.0 * 250.0;
        let mut final_f = 99.0;
        for j in 1..=6 {
            final_f = est.update(stop_start + (j as f64) * 200.0, w);
        }
        assert!(
            final_f <= 0.2,
            "expected rapid decay to ~0 g/s on stop, got {final_f}"
        );
    }

    #[test]
    fn flow_estimator_rejects_mechanical_shake_spikes() {
        let mut est = PourFlowEstimator::default();
        let mut w = 100.0;
        for i in 0..8 {
            est.update((i as f64) * 250.0, w);
            w += 1.0;
        }
        let before = est.update(2000.0, w);
        assert!(before > 3.0 && before < 5.0);

        // Sudden dripper shake down -6g and swirl press +80g in 200 ms.
        let f_dip = est.update(2200.0, w - 6.0);
        let f_spike = est.update(2400.0, w + 80.0);
        assert!(
            f_dip <= before && f_spike <= f_dip,
            "shake spikes must never inflate flow: before={before} dip={f_dip} spike={f_spike}"
        );
    }

    #[test]
    fn pour_detector_ignores_return_from_dip_below_committed_water() {
        let mut det = PourDetector::default();
        let committed = 176.5;
        // Weight dipped to 172.5 during a shake and climbs back to 176.4.
        let frames = [
            (0.0, 172.5),
            (250.0, 173.5),
            (500.0, 174.6),
            (750.0, 175.6),
            (1000.0, 176.4),
        ];
        for (t, w) in frames {
            let ev = det.process_with_committed(
                DetectorSample {
                    time_ms: t,
                    weight_g: w,
                    flow_gps: 4.0,
                },
                committed,
            );
            assert!(
                ev.is_none(),
                "returning to pre-shake committed water must never start a phantom pour"
            );
        }
    }
}
