//! Safety validation and detection for displacement-driven (`over: "piston_position"`)
//! espresso profile stages (spring-lever profiles).
//!
//! The JSON schema accepts arbitrary numbers, strings, and triggers in
//! `dynamics.points`, `limits`, and `exit_triggers`. For displacement-driven
//! stages, malformed or accidentally inverted raw `motor_position` curves
//! (e.g. `[[73, 80], [0, 20]]` instead of forward displacement `[[0, 80], [34, 20]]`),
//! duplicate X points (`dx == 0`), cubic spline overshoot, negative retraction
//! power, missing cross-axis limits, or unbounded stage durations would behave
//! dangerously on the piston. These checks run on the preprocessed profile so
//! `$variable` values are validated against the exact same bounds.

use std::collections::HashSet;

use serde_json::Value;

use crate::converter::MAX_PISTON_POSITION;

/// Usable piston travel limit in mm (`MAX_PISTON_POSITION - 2`, matching
/// `manual_program::MANUAL_PISTON_LIMIT` and `ComplexProfileConverter`).
pub const MAX_DISPLACEMENT_MM: f64 = (MAX_PISTON_POSITION - 2) as f64;

/// Minimum displacement step (mm) between adjacent curve points so `f32`
/// firmware conversion cannot collapse two distinct `f64` knots into `dx == 0`.
pub const MIN_DISPLACEMENT_STEP_MM: f64 = 0.01;

/// Maximum motor power setpoint (%) for a displacement stage (OEPF `power`: 0–100%).
pub const MAX_DISPLACEMENT_POWER: f64 = 100.0;

/// Maximum pressure setpoint / limit (bar) for a displacement stage
/// (OEPF `pressure`: 0–12 bar, matching `manual_program::MANUAL_CONTROLLER_MAX`).
pub const MAX_DISPLACEMENT_PRESSURE: f64 = 12.0;

/// Maximum flow setpoint / limit (mL/s) for a displacement stage
/// (matching `manual_program::MANUAL_CONTROLLER_MAX`).
pub const MAX_DISPLACEMENT_FLOW: f64 = 12.0;

/// Minimum effective positive pressure/flow limit so lower-precision firmware
/// quantization cannot round a tiny limit (e.g. `1e-9`) down to `0` (disabled).
pub const MIN_EFFECTIVE_LIMIT: f64 = 0.1;

/// Maximum allowed `time` exit trigger (seconds) for a displacement stage so a
/// stalled curve can never run indefinitely.
pub const MAX_POWER_DISPLACEMENT_TIMEOUT_S: f64 = 120.0;

/// Maximum cumulative displacement-stage timeout budget (seconds) across an
/// entire profile so chaining many stages cannot create an unbounded motor hold.
pub const MAX_TOTAL_DISPLACEMENT_TIMEOUT_S: f64 = 180.0;

/// Conservative timeout budget slice (seconds) charged to a single-point
/// `pressure`/`flow` displacement stage that omits an explicit `time` trigger
/// so chaining single-point stages cannot bypass [`MAX_TOTAL_DISPLACEMENT_TIMEOUT_S`].
pub const SINGLE_POINT_FALLBACK_BUDGET_S: f64 = 60.0;

/// Small epsilon for decimal-to-binary `f64` subtraction (e.g. `35.01 - 35.00`).
const STEP_EPSILON_MM: f64 = 1e-9;

/// Maximum allowed `final_weight` (g) for a displacement profile.
pub const MAX_DISPLACEMENT_FINAL_WEIGHT_G: f64 = 300.0;

/// ESP32 / backend reserved control-state labels that must not be used as
/// displacement stage names (avoids colliding with idle/abort/extraction checks).
const RESERVED_STAGE_NAMES: &[&str] = &[
    "idle",
    "heating",
    "purge",
    "retracting",
    "closing valve",
    "home",
    "boot",
    "starting...",
    "click to start",
    "pour water and click to continue",
];

/// Why a displacement-driven (`over: "piston_position"`) stage fails safety validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DisplacementValidationError(pub String);

/// Whether any stage of `profile` uses `dynamics.over == "piston_position"`.
pub fn uses_piston_position_dynamics(profile: &Value) -> bool {
    let Some(stages) = profile.get("stages").and_then(Value::as_array) else {
        return false;
    };
    stages.iter().any(stage_uses_piston_position)
}

fn stage_uses_piston_position(stage: &Value) -> bool {
    stage
        .get("dynamics")
        .and_then(|d| d.get("over"))
        .and_then(Value::as_str)
        == Some("piston_position")
}

/// Validate every `over: "piston_position"` stage of an already-preprocessed
/// profile (all `$variable` references resolved to numbers).
pub fn validate_displacement_stages(
    preprocessed: &Value,
) -> Result<(), DisplacementValidationError> {
    let Some(stages) = preprocessed.get("stages").and_then(Value::as_array) else {
        return Ok(());
    };
    if !stages.iter().any(stage_uses_piston_position) {
        return Ok(());
    }

    // Reject duplicate variable keys on displacement profiles so variable
    // resolution cannot silently shadow a safety-relevant target or limit.
    if let Some(vars) = preprocessed.get("variables").and_then(Value::as_array) {
        let mut seen_keys = HashSet::new();
        for var in vars {
            if let Some(key) = var.get("key").and_then(Value::as_str)
                && !seen_keys.insert(key)
            {
                return Err(DisplacementValidationError(format!(
                    "duplicate variable key '{key}' is not allowed in a piston_position profile"
                )));
            }
        }
    }

    if let Some(weight) = preprocessed.get("final_weight") {
        let valid_weight = weight
            .as_f64()
            .is_some_and(|w| w.is_finite() && w > 0.0 && w <= MAX_DISPLACEMENT_FINAL_WEIGHT_G);
        if !valid_weight {
            return Err(DisplacementValidationError(format!(
                "piston_position profile final_weight must be between 0 and {MAX_DISPLACEMENT_FINAL_WEIGHT_G} g"
            )));
        }
    }

    let mut total_timeout_s = 0.0;
    for (stage_idx, stage) in stages.iter().enumerate() {
        if !stage_uses_piston_position(stage) {
            continue;
        }
        total_timeout_s += validate_stage(stage_idx, stage)?;
    }
    if total_timeout_s > MAX_TOTAL_DISPLACEMENT_TIMEOUT_S {
        return Err(DisplacementValidationError(format!(
            "total piston_position stage timeout {total_timeout_s:.1} s exceeds maximum {MAX_TOTAL_DISPLACEMENT_TIMEOUT_S} s"
        )));
    }
    Ok(())
}

fn validate_stage(stage_idx: usize, stage: &Value) -> Result<f64, DisplacementValidationError> {
    if let Some(name) = stage.get("name").and_then(Value::as_str) {
        let normalized = name.trim().to_ascii_lowercase();
        if RESERVED_STAGE_NAMES.contains(&normalized.as_str()) {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} name '{name}' collides with a reserved machine control state"
            )));
        }
    }

    let stage_type = stage
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let dynamics = stage.get("dynamics");
    let points = dynamics
        .and_then(|d| d.get("points"))
        .and_then(Value::as_array);
    let Some(points) = points.filter(|p| !p.is_empty()) else {
        return Err(DisplacementValidationError(format!(
            "stage {stage_idx} piston_position dynamics must have at least one point"
        )));
    };

    let (y_max, y_unit) = match stage_type {
        "power" => (MAX_DISPLACEMENT_POWER, "%"),
        "pressure" => (MAX_DISPLACEMENT_PRESSURE, " bar"),
        "flow" => (MAX_DISPLACEMENT_FLOW, " mL/s"),
        other => {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} unsupported type '{other}' for piston_position dynamics"
            )));
        }
    };

    // Restrict displacement curves to `"linear"` or `"none"` (reject `"curve"`)
    // because unclamped cubic/Catmull-Rom interpolation can overshoot above the
    // 0..100% / 0..12 envelope or dip negative (retracting the piston mid-shot).
    if dynamics
        .and_then(|d| d.get("interpolation"))
        .and_then(Value::as_str)
        == Some("curve")
    {
        return Err(DisplacementValidationError(format!(
            "stage {stage_idx} {stage_type} piston_position stage must use 'linear' or 'none' interpolation (not 'curve')"
        )));
    }

    let mut prev_x: Option<f64> = None;
    for (point_idx, point) in points.iter().enumerate() {
        let Some(coords) = point.as_array().filter(|c| c.len() == 2) else {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} point {point_idx} must be a [displacement, target] pair"
            )));
        };
        let Some(x) = coords[0].as_f64().filter(|v| v.is_finite()) else {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} point {point_idx} displacement must be a finite number"
            )));
        };
        let Some(y) = coords[1].as_f64().filter(|v| v.is_finite()) else {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} point {point_idx} {stage_type} target must be a finite number"
            )));
        };

        if !(0.0..=MAX_DISPLACEMENT_MM).contains(&x) {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} point {point_idx} displacement {x} mm must be between 0 and {MAX_DISPLACEMENT_MM} mm"
            )));
        }
        if let Some(prev) = prev_x
            && (x <= prev
                || (x - prev) + STEP_EPSILON_MM < MIN_DISPLACEMENT_STEP_MM
                || (x as f32) <= (prev as f32))
        {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} piston_position points must be strictly increasing by at least {MIN_DISPLACEMENT_STEP_MM} mm (point {point_idx} has {x} mm after {prev} mm)"
            )));
        }
        prev_x = Some(x);

        if !(0.0..=y_max).contains(&y) {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} point {point_idx} {stage_type} target {y}{y_unit} must be between 0 and {y_max}{y_unit}"
            )));
        }
    }

    let mut seen_pressure_limit = false;
    let mut seen_flow_limit = false;
    let mut has_pressure_limit = false;
    let mut has_flow_limit = false;
    if let Some(limits) = stage.get("limits").and_then(Value::as_array) {
        for (limit_idx, limit) in limits.iter().enumerate() {
            let limit_type = limit
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(val) = limit
                .get("value")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                return Err(DisplacementValidationError(format!(
                    "stage {stage_idx} limit {limit_idx} value must be a finite number"
                )));
            };
            let (lim_max, unit) = match limit_type {
                "pressure" => {
                    if seen_pressure_limit {
                        return Err(DisplacementValidationError(format!(
                            "stage {stage_idx} duplicate 'pressure' limit is not allowed on a piston_position stage"
                        )));
                    }
                    seen_pressure_limit = true;
                    (MAX_DISPLACEMENT_PRESSURE, " bar")
                }
                "flow" => {
                    if seen_flow_limit {
                        return Err(DisplacementValidationError(format!(
                            "stage {stage_idx} duplicate 'flow' limit is not allowed on a piston_position stage"
                        )));
                    }
                    seen_flow_limit = true;
                    (MAX_DISPLACEMENT_FLOW, " mL/s")
                }
                _ => continue,
            };
            if !(0.0..=lim_max).contains(&val) {
                return Err(DisplacementValidationError(format!(
                    "stage {stage_idx} limit {limit_idx} {limit_type} value {val}{unit} must be between 0 and {lim_max}{unit}"
                )));
            }
            if val > 0.0 && val < MIN_EFFECTIVE_LIMIT {
                return Err(DisplacementValidationError(format!(
                    "stage {stage_idx} limit {limit_idx} {limit_type} value {val}{unit} must be 0 or at least {MIN_EFFECTIVE_LIMIT}{unit}"
                )));
            }
            if val >= MIN_EFFECTIVE_LIMIT {
                if limit_type == "pressure" {
                    has_pressure_limit = true;
                } else if limit_type == "flow" {
                    has_flow_limit = true;
                }
            }
        }
    }

    // Validate any `piston_position` exit triggers stay within usable piston travel
    // and collect the shortest explicit bounded stage-relative timeout.
    let mut saw_any_time_trigger = false;
    let mut min_stage_timeout_s: Option<f64> = None;
    if let Some(triggers) = stage.get("exit_triggers").and_then(Value::as_array) {
        for (trig_idx, trigger) in triggers.iter().enumerate() {
            let trig_type = trigger
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if trig_type == "piston_position" {
                let valid = trigger
                    .get("value")
                    .and_then(Value::as_f64)
                    .is_some_and(|v| v.is_finite() && (0.0..=MAX_DISPLACEMENT_MM).contains(&v));
                if !valid {
                    return Err(DisplacementValidationError(format!(
                        "stage {stage_idx} exit trigger {trig_idx} piston_position must be between 0 and {MAX_DISPLACEMENT_MM} mm"
                    )));
                }
            }
            if trig_type == "time" {
                saw_any_time_trigger = true;
                let is_gte = trigger.get("comparison").and_then(Value::as_str) == Some(">=");
                let is_relative = trigger.get("relative").and_then(Value::as_bool) == Some(true);
                if is_gte
                    && is_relative
                    && let Some(v) = trigger.get("value").and_then(Value::as_f64).filter(|v| {
                        v.is_finite() && *v > 0.0 && *v <= MAX_POWER_DISPLACEMENT_TIMEOUT_S
                    })
                {
                    min_stage_timeout_s = Some(match min_stage_timeout_s {
                        Some(cur) => cur.min(v),
                        None => v,
                    });
                }
            }
        }
    }

    // Require active cross-axis safety guardrails on every displacement stage:
    // - `pressure` stages need a positive `flow` limit (guards empty-basket slam);
    // - `flow` stages need a positive `pressure` limit (guards choked-puck over-pressure);
    // - open-loop `power` stages need BOTH limits.
    if (stage_type == "power" || stage_type == "flow") && !has_pressure_limit {
        return Err(DisplacementValidationError(format!(
            "stage {stage_idx} {stage_type} piston_position stage requires a positive pressure limit ({MIN_EFFECTIVE_LIMIT}..={MAX_DISPLACEMENT_PRESSURE} bar)"
        )));
    }
    if (stage_type == "power" || stage_type == "pressure") && !has_flow_limit {
        return Err(DisplacementValidationError(format!(
            "stage {stage_idx} {stage_type} piston_position stage requires a positive flow limit ({MIN_EFFECTIVE_LIMIT}..={MAX_DISPLACEMENT_FLOW} mL/s)"
        )));
    }

    // Require an explicit stage-relative `>=` timeout on every `power` stage,
    // every multi-point displacement stage, AND any single-point stage that
    // declares a `time` trigger (so an invalid explicit timeout like `999 s`
    // is rejected rather than silently falling back to 60 s). Only a
    // single-point `pressure`/`flow` stage with zero `time` triggers charges
    // `SINGLE_POINT_FALLBACK_BUDGET_S` toward the 180 s whole-profile cap.
    let requires_timeout = stage_type == "power" || points.len() > 1 || saw_any_time_trigger;
    let stage_budget_s = match min_stage_timeout_s {
        Some(t) => t,
        None if !requires_timeout => SINGLE_POINT_FALLBACK_BUDGET_S,
        None => {
            return Err(DisplacementValidationError(format!(
                "stage {stage_idx} {stage_type} piston_position stage requires a relative '>=' time exit trigger between 0 and {MAX_POWER_DISPLACEMENT_TIMEOUT_S} s"
            )));
        }
    };

    Ok(stage_budget_s)
}
