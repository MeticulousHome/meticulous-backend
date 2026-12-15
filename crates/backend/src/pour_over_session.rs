//! Backend-owned live Pour Over session engine, equipment-weight cache,
//! proportional dose scaler, motion-aware pour detector, and `pour_over`
//! Socket.IO stream.
//!
//! Keeping this state machine in `meticulous-backend` lets the Qt Dial and the
//! Phone/Tablet Companion App act as thin, frame-synchronized clients of one
//! brew session (mirroring how Espresso already works) with zero duplicate
//! brew saves.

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

// ---- BrewWeightFilter & lift pause constants -------------------------------
const LIFT_DROP_THRESHOLD_G: f64 = 20.0;
const LIFT_RETURN_STABLE_MS: f64 = 500.0;
const LIFT_RETURN_STABLE_RANGE_G: f64 = 1.0;
const LIFT_RETURN_MATCH_TOLERANCE_G: f64 = 6.0;
const AUTO_FINISH_YIELD_STABLE_MS: f64 = 2000.0;
const AUTO_FINISH_YIELD_STABLE_RANGE_G: f64 = 0.8;
const AUTO_FINISH_MIN_WATER_G: f64 = 20.0;
const AUTO_FINISH_MIN_ELAPSED_MS: f64 = 15_000.0;
const AUTO_FINISH_EMPTY_SCALE_MS: f64 = 15_000.0;
const AUTO_FINISH_EMPTY_MIN_ELAPSED_MS: f64 = 45_000.0;
const AUTO_FINISH_EMPTY_MIN_WATER_G: f64 = 40.0;
const EMPTY_SCALE_MAX_WEIGHT_G: f64 = 15.0;
const IDLE_ACTIVITY_DELTA_G: f64 = 1.5;
const MAX_IGNORED_NON_FINITE_WEIGHT_FRAMES: u32 = 5;
const READY_LIFT_RESET_MS: f64 = 2500.0;
const PREP_IDLE_TIMEOUT_MS: f64 = 5.0 * 60.0 * 1000.0;

// ---- Unified Setup: Brewer + Server latch & Add Coffee auto-arm ------------
const PREP_RIG_MIN_WEIGHT_G: f64 = 20.0;
const PREP_RIG_STABLE_MS: f64 = 600.0;
const PREP_RIG_STABLE_RANGE_G: f64 = 0.6;
const PREP_HARDWARE_MAX_DOSE_G: f64 = 60.0;
const PREP_KNOWN_BREWER_TOLERANCE_G: f64 = 12.0;
const PREP_COFFEE_AUTO_ARM_STABLE_MS: f64 = 2000.0;
const PREP_COFFEE_AUTO_ARM_STABLE_RANGE_G: f64 = 0.35;
const PREP_COFFEE_MIN_RATIO: f64 = 0.75;
const PREP_COFFEE_MAX_RATIO: f64 = 1.40;
const PREP_SUSPICIOUS_MIN_G: f64 = 32.0;
const GUIDED_STOP_TOLERANCE_G: f64 = 3.0;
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

    pub fn process(&mut self, sample: DetectorSample) -> Option<DetectorEvent> {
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
            if self.start_candidate.is_none() {
                if derived_flow >= START_FLOW_GPS {
                    self.start_candidate = Some(StartCandidate {
                        sample: prev,
                        baseline_weight_g: prev.weight_g,
                        negative_travel_g: 0.0,
                        rising_samples: 1,
                    });
                }
                return None;
            }

            let cand = self.start_candidate.as_mut()?;
            if weight_delta < 0.0 {
                cand.negative_travel_g += -weight_delta;
            } else if derived_flow >= START_FLOW_GPS {
                cand.rising_samples += 1;
            }
            if cand.negative_travel_g > START_MAX_NEGATIVE_TRAVEL_G {
                self.start_candidate = None;
                return None;
            }
            let age_ms = sample.time_ms - cand.sample.time_ms;
            let retained_g = sample.weight_g - cand.baseline_weight_g;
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
                let started = cand.sample;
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
    prep_auto_arm_progress: f64,
    prep_auto_arm_suppressed: bool,
    prep_suppressed_raw_g: Option<f64>,
    ready_lift_since_ms: Option<f64>,
    last_activity_ms: Option<f64>,
    last_activity_weight_g: f64,
    pause_auto_save_sec: Option<u32>,
    water_baseline_raw_g: Option<f64>,
    last_valid_load_raw_g: Option<f64>,
    lift_candidate_ms: Option<f64>,
    completed_target_count: usize,
    weight_g: f64,
    flow_gps: f64,
    stable: bool,
    peak_water_g: f64,
    last_peak_filter_ms: Option<f64>,
    last_sample_ms: f64,
    detector: PourDetector,
    stability: StabilityWindow,
    prep_hardware_stability: StabilityWindow,
    prep_coffee_stability: StabilityWindow,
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

    fn reset_prep_state(&mut self, clear_baseline: bool) {
        if clear_baseline {
            self.prep_baseline_raw_g = None;
            self.prep_coffee_g = None;
        } else if self.prep_baseline_raw_g.is_some() {
            self.prep_coffee_g = Some(0.0);
        }
        self.prep_suspicious_hardware = false;
        self.prep_auto_arm_progress = 0.0;
        self.prep_hardware_stability.reset();
        self.prep_coffee_stability.reset();
    }

    fn arm_ready(&mut self, equipment: &PourOverEquipmentContext) {
        if (self.stage == "waiting_for_rig" || self.stage == "weigh_coffee")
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
        self.stage = "ready".into();
        self.prep_suspicious_hardware = false;
        self.prep_auto_arm_progress = 0.0;
        self.prep_auto_arm_suppressed = false;
        self.prep_suppressed_raw_g = None;
        self.ready_lift_since_ms = None;
        self.pause_auto_save_sec = None;
        self.detector.reset();
        self.stability.reset();
        self.prep_hardware_stability.reset();
        self.prep_coffee_stability.reset();
        self.empty_pause_stability.reset();
    }

    fn advance_completed_targets(&mut self) {
        while let Some(target) = self.pour_targets.get(self.completed_target_count) {
            if self.peak_water_g >= target.stop_weight_g - GUIDED_STOP_TOLERANCE_G {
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
            prep_auto_arm_progress: round_tenth(self.prep_auto_arm_progress * 10.0) / 10.0,
            pause_auto_save_sec: self.pause_auto_save_sec,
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
                prep_auto_arm_progress: 0.0,
                prep_auto_arm_suppressed: false,
                prep_suppressed_raw_g: None,
                ready_lift_since_ms: None,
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
                peak_water_g: 0.0,
                last_peak_filter_ms: None,
                last_sample_ms: 0.0,
                detector: PourDetector::default(),
                stability: StabilityWindow::default(),
                prep_hardware_stability: StabilityWindow::default(),
                prep_coffee_stability: StabilityWindow::default(),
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
                && session.pours.is_empty()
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
            }
            // Any explicit user interaction refreshes the pre-brew idle timer.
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
                session.peak_water_g = 0.0;
                session.last_peak_filter_ms = None;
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
                session.last_sample_ms = 0.0;
                session.weight_g = session.raw_weight_g;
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
        let (snap_opt, auto_finish_record) =
            self.step_scale_frame(now_ms, raw_weight_g, flow_gps);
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

            // Pre-brew idle timeout: auto-abort untouched Setup/Ready after 5 minutes so OLED sleeps.
            // Once pouring starts (`brew_start_ms.is_some()`), there is intentionally no idle timeout
            // so long drawdowns or pauses never abort an in-progress brew.
            if session.brew_start_ms.is_none() {
                match session.last_activity_ms {
                    None => {
                        session.last_activity_ms = Some(now);
                        session.last_activity_weight_g = raw_weight_g;
                    }
                    Some(last_ms) => {
                        if (raw_weight_g - session.last_activity_weight_g).abs()
                            >= IDLE_ACTIVITY_DELTA_G
                        {
                            session.last_activity_ms = Some(now);
                            session.last_activity_weight_g = raw_weight_g;
                        } else if now - last_ms >= PREP_IDLE_TIMEOUT_MS {
                            guard.session = None;
                            return (Some(PourOverLiveState::idle()), None);
                        }
                    }
                }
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

                // 1. Detect lift/removal (e.g. lifting brewer + server to dump rinse water).
                if let Some(base) = session.prep_baseline_raw_g
                    && raw_weight_g < base - 5.0
                {
                    session.stage = "waiting_for_rig".into();
                    session.reset_prep_state(true);
                    session.prep_auto_arm_suppressed = false;
                    session.prep_suppressed_raw_g = None;
                    session.stability.reset();
                    session.apply_scaled_dose(session.prep_target_dose_g);
                }

                if let Some(base) = session.prep_baseline_raw_g {
                    let coffee_g = round_tenth((raw_weight_g - base).max(0.0));
                    session.prep_coffee_g = Some(coffee_g);
                    session.weight_g = if session.stage == "weigh_coffee" {
                        coffee_g
                    } else {
                        raw_weight_g
                    };
                    session.stable = session.stability.update(now, coffee_g, 0.5, 400.0);

                    let upper_dose_bound = (session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO)
                        .max(PREP_SUSPICIOUS_MIN_G);
                    let matches_known_brewer = session.brewer_weight_g >= 30.0
                        && (coffee_g - session.brewer_weight_g).abs()
                            <= PREP_KNOWN_BREWER_TOLERANCE_G
                        && coffee_g > session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO;

                    if coffee_g > PREP_HARDWARE_MAX_DOSE_G || matches_known_brewer {
                        // Heavy hardware (>60g) or known brewer weight placed on top of server:
                        // wait 0.6s steady, then auto-re-zero baseline right back to ADD COFFEE.
                        session.prep_suspicious_hardware = false;
                        session.prep_auto_arm_progress = 0.0;
                        session.prep_coffee_stability.reset();
                        if session.prep_hardware_stability.update(
                            now,
                            raw_weight_g,
                            PREP_RIG_STABLE_RANGE_G,
                            PREP_RIG_STABLE_MS,
                        ) {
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
                        session.prep_hardware_stability.reset();
                        session.prep_coffee_stability.reset();
                    } else {
                        session.prep_suspicious_hardware = false;
                        session.prep_hardware_stability.reset();
                        if coffee_g >= 5.0 {
                            session.apply_scaled_dose(coffee_g);
                        } else if coffee_g < 0.5 {
                            session.apply_scaled_dose(session.prep_target_dose_g);
                        }

                        let min_auto =
                            (session.prep_target_dose_g * PREP_COFFEE_MIN_RATIO).max(5.0);
                        let max_auto = (session.prep_target_dose_g * PREP_COFFEE_MAX_RATIO)
                            .min(PREP_HARDWARE_MAX_DOSE_G);
                        if !session.prep_auto_arm_suppressed
                            && coffee_g >= min_auto
                            && coffee_g <= max_auto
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
                    // Scale empty or waiting for Brewer + Server to settle.
                    session.weight_g = raw_weight_g;
                    session.prep_coffee_g = None;
                    session.prep_suspicious_hardware = false;
                    session.prep_auto_arm_progress = 0.0;
                    session.prep_hardware_stability.reset();
                    session.prep_coffee_stability.reset();
                    if raw_weight_g >= PREP_RIG_MIN_WEIGHT_G {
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
                            session.stability.reset();
                        }
                    } else {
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
                        session.retained_g =
                            Some(round_tenth((session.peak_water_g - bev).max(0.0)));
                        if session.yield_stability.update(
                            now,
                            bev,
                            AUTO_FINISH_YIELD_STABLE_RANGE_G,
                            AUTO_FINISH_YIELD_STABLE_MS,
                        ) {
                            if let Some(lift_ms) = session.lift_candidate_ms
                                && let Some(start_ms) = session.brew_start_ms
                            {
                                session.elapsed_ms =
                                    (lift_ms - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                            }
                            session.active_pour = None;
                            session.stage = "result".into();
                            if !session.saved && !session.saving {
                                session.saving = true;
                                auto_record = Some(session.to_history_record("measured"));
                            }
                            auto_finished = true;
                        }
                    } else {
                        session.yield_stability.reset();
                        session.beverage_g = None;
                        session.retained_g = None;
                    }
                } else {
                    session.yield_stability.reset();
                    session.beverage_g = None;
                    session.retained_g = None;
                }

                if !auto_finished {
                    // Whole-mug lift auto-save: if scale stays empty (< 15g) for 15s after a real
                    // brew (>= 45s elapsed, >= 40g poured) with no calibrated server yield, save cleanly.
                    if session.beverage_g.is_none()
                        && raw_weight_g < EMPTY_SCALE_MAX_WEIGHT_G
                        && session.peak_water_g >= AUTO_FINISH_EMPTY_MIN_WATER_G
                        && lift_brew_elapsed_ms >= AUTO_FINISH_EMPTY_MIN_ELAPSED_MS
                    {
                        let empty_done = session.empty_pause_stability.update(
                            now,
                            raw_weight_g,
                            LIFT_RETURN_STABLE_RANGE_G,
                            AUTO_FINISH_EMPTY_SCALE_MS,
                        );
                        let prog = session
                            .empty_pause_stability
                            .progress(now, AUTO_FINISH_EMPTY_SCALE_MS);
                        let rem =
                            ((1.0 - prog) * (AUTO_FINISH_EMPTY_SCALE_MS / 1000.0)).ceil() as u32;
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
                    let is_stable = session.stability.update(
                        now,
                        raw_weight_g,
                        LIFT_RETURN_STABLE_RANGE_G,
                        LIFT_RETURN_STABLE_MS,
                    );
                    session.stable = is_stable;
                    if is_stable
                        && let Some(prev_load) = session.last_valid_load_raw_g
                        && (raw_weight_g - prev_load).abs() <= LIFT_RETURN_MATCH_TOLERANCE_G
                    {
                        // Full rig returned cleanly -> resume without triggering a phantom pour!
                        session.lift_candidate_ms = None;
                        session.beverage_g = None;
                        session.retained_g = None;
                        session.pause_auto_save_sec = None;
                        session.detector.reset();
                        session.stability.reset();
                        session.yield_stability.reset();
                        session.empty_pause_stability.reset();
                        let all_done = !session.pour_targets.is_empty()
                            && session.completed_target_count >= session.pour_targets.len();
                        session.stage = if all_done {
                            "drawdown".into()
                        } else {
                            "waiting".into()
                        };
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
                    session.weight_g = 0.0;
                    let since = *session.ready_lift_since_ms.get_or_insert(now);
                    if now - since >= READY_LIFT_RESET_MS {
                        session.stage = "waiting_for_rig".into();
                        session.water_baseline_raw_g = None;
                        session.ready_lift_since_ms = None;
                        session.reset_prep_state(true);
                        session.apply_scaled_dose(session.prep_target_dose_g);
                        session.weight_g = raw_weight_g;
                    }
                    Some(session.snapshot())
                } else if session.stage == "ready"
                    && session.brew_start_ms.is_none()
                    && session.ready_lift_since_ms.is_some()
                {
                    // Returned after a quick shake-to-level -> re-anchor baseline cleanly
                    // without triggering a phantom pour!
                    session.ready_lift_since_ms = None;
                    session.water_baseline_raw_g = Some(raw_weight_g);
                    session.last_valid_load_raw_g = Some(raw_weight_g);
                    session.detector.reset();
                    session.weight_g = 0.0;
                    Some(session.snapshot())
                } else if session.brew_start_ms.is_some()
                    && (signed_water_g < session.peak_water_g - LIFT_DROP_THRESHOLD_G
                        || signed_water_g < -10.0)
                {
                    if let Some(start_ms) = session.brew_start_ms {
                        session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                    }
                    session.lift_candidate_ms = Some(now);
                    session.active_pour = None;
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
                        session.retained_g =
                            Some(round_tenth((session.peak_water_g - bev).max(0.0)));
                        let _ = session.yield_stability.update(
                            now,
                            bev,
                            AUTO_FINISH_YIELD_STABLE_RANGE_G,
                            AUTO_FINISH_YIELD_STABLE_MS,
                        );
                    } else {
                        session.beverage_g = None;
                        session.retained_g = None;
                    }
                    session.stage = "paused".into();
                    Some(session.snapshot())
                } else {
                    session.weight_g = weight_g;
                    session.last_valid_load_raw_g = Some(raw_weight_g);

                    if let Some(start_ms) = session.brew_start_ms {
                        session.elapsed_ms = (now - start_ms).clamp(0.0, MAX_BREW_DURATION_MS);
                        let dt = session
                            .last_peak_filter_ms
                            .map_or(0.0, |prev| (now - prev).max(0.0));
                        session.peak_water_g =
                            update_plausible_peak_weight(session.peak_water_g, weight_g, dt);
                        session.last_peak_filter_ms = Some(now);

                        if session.elapsed_ms - session.last_sample_ms >= SAMPLE_INTERVAL_MS {
                            session.last_sample_ms = session.elapsed_ms;
                            session.samples.push(RecordedSample {
                                t: session.elapsed_ms.round(),
                                w: round_tenth(weight_g),
                                f: round_tenth(plausible_peak_flow(flow_gps)),
                                p: session.active_pour.as_ref().map_or(0, |ap| ap.number),
                            });
                        }
                    }

                    let sample = DetectorSample {
                        time_ms: now,
                        weight_g,
                        flow_gps,
                    };
                    match session.detector.process(sample) {
                        Some(DetectorEvent::PourStart(start_sample)) => {
                            let water_before = session.peak_water_g;
                            if session.brew_start_ms.is_none() {
                                session.brew_start_ms = Some(start_sample.time_ms);
                                session.started_at_iso = iso_now();
                                session.peak_water_g = weight_g;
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
                                    .max(plausible_peak_flow(flow_gps)),
                            });
                            session.stage = "pouring".into();
                        }
                        Some(DetectorEvent::PourEnd(end_sample)) => {
                            if let Some(ap) = session.active_pour.take() {
                                let brew_start = session.brew_start_ms.unwrap_or(now);
                                let end_time_ms =
                                    (end_sample.time_ms - brew_start).max(ap.start_time_ms);
                                if let Some(final_w) = resolved_pour_end_weight(
                                    ap.start_weight_g,
                                    ap.peak_weight_g,
                                    Some(end_sample.weight_g),
                                ) {
                                    session.peak_water_g = ap.baseline_water_g.max(final_w);
                                    let water_g = (final_w - ap.start_weight_g).max(0.0);
                                    let dur_s =
                                        ((end_time_ms - ap.start_time_ms) / 1000.0).max(0.1);
                                    session.pours.push(CompletedPour {
                                        number: ap.number,
                                        start_time_ms: ap.start_time_ms.round(),
                                        end_time_ms: end_time_ms.round(),
                                        start_weight_g: round_tenth(ap.start_weight_g),
                                        end_weight_g: round_tenth(final_w),
                                        water_g: round_tenth(water_g),
                                        average_flow_gps: round_tenth(water_g / dur_s),
                                        peak_flow_gps: round_tenth(ap.peak_flow_gps),
                                    });
                                    // Weight-aware stage advancement (never prematurely skips split pours!).
                                    session.advance_completed_targets();
                                    let all_done = !session.pour_targets.is_empty()
                                        && session.completed_target_count
                                            >= session.pour_targets.len();
                                    session.stage = if all_done {
                                        "drawdown".into()
                                    } else {
                                        "waiting".into()
                                    };
                                } else {
                                    // Rejected scale motion on first pour -> return to ready.
                                    session.peak_water_g = ap.baseline_water_g;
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
                                    ap.peak_flow_gps.max(plausible_peak_flow(flow_gps));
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
        let (snap_opt, auto_finish_record) =
            self.step_scale_frame(now_ms, raw_weight_g, flow_gps);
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
        let result = tokio::task::spawn_blocking(move || {
            app_for_blocking
                .pour_over_session
                .persist_record_sync(&app_for_blocking, record)
        })
        .await
        .map_err(|e| format!("pour-over save task failed: {e}"))?;
        result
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
                return Err(format!("Pour Over record validation failed: {}", err.to_json(false)));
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
