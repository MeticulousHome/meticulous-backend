//! Safety validation and `$piston_position` variable preprocessing for
//! displacement-driven (`over: "piston_position"`) spring-lever profiles.
//!
//! Each negative test mutates a single property on an otherwise-valid profile
//! and asserts the exact rejection substring so no test can pass for the wrong
//! reason.

use profile::{
    MAX_DISPLACEMENT_FINAL_WEIGHT_G, MAX_DISPLACEMENT_FLOW, MAX_DISPLACEMENT_MM,
    MAX_DISPLACEMENT_POWER, MAX_DISPLACEMENT_PRESSURE, MAX_POWER_DISPLACEMENT_TIMEOUT_S,
    MAX_TOTAL_DISPLACEMENT_TIMEOUT_S, MIN_DISPLACEMENT_STEP_MM, MIN_EFFECTIVE_LIMIT,
    PreprocessError, ProfileError, ProgramSettings, ReferenceIds, prepare_for_esp32,
    process_variables, uses_piston_position_dynamics, validate_profile,
};
use serde_json::{Value, json};

fn valid_limits(stage_type: &str) -> Value {
    match stage_type {
        "power" => json!([
            {"type": "pressure", "value": 11.0},
            {"type": "flow", "value": 6.5}
        ]),
        "pressure" => json!([{"type": "flow", "value": 6.5}]),
        "flow" => json!([{"type": "pressure", "value": 9.5}]),
        _ => json!([]),
    }
}

fn spring_lever_profile(stage_type: &str, points: Value, limits: Value) -> Value {
    json!({
        "name": "Commercial Twin-Spring",
        "id": "c8f20e10-91a4-4f88-a7b2-5019e7c30101",
        "author": "Meticulous",
        "author_id": "50e75a28-2b94-400a-bc6b-f4b9e6f3709a",
        "temperature": 92,
        "final_weight": 38,
        "variables": [
            {"name": "Spring Stroke", "key": "stroke_end", "type": "piston_position", "value": 35},
            {"name": "Peak Pressure", "key": "peak_p", "type": "pressure", "value": 9.0},
            {"name": "Peak Power", "key": "peak_pwr", "type": "power", "value": 64},
            {"name": "PI Time", "key": "pi_time", "type": "time", "value": 9}
        ],
        "stages": [
            {
                "name": "Preinfusion",
                "key": "preinfusion_1",
                "type": "pressure",
                "dynamics": {
                    "points": [[0, 3.2]],
                    "over": "time",
                    "interpolation": "linear"
                },
                "exit_triggers": [
                    {"type": "time", "value": "$pi_time", "relative": true, "comparison": ">="}
                ],
                "limits": [{"type": "flow", "value": 6.0}]
            },
            {
                "name": "Spring Stroke",
                "key": "spring_2",
                "type": stage_type,
                "dynamics": {
                    "points": points,
                    "over": "piston_position",
                    "interpolation": "linear"
                },
                "exit_triggers": [
                    {"type": "time", "value": 65, "relative": true, "comparison": ">="}
                ],
                "limits": limits
            }
        ]
    })
}

fn assert_displacement_err(profile: &Value, expected_substr: &str) {
    let err = validate_profile(profile).expect_err("expected displacement validation error");
    assert!(
        matches!(err, ProfileError::Displacement(_)),
        "expected ProfileError::Displacement, got {err:?}"
    );
    assert!(
        err.to_string().contains(expected_substr),
        "expected error containing {expected_substr:?}, got {err}"
    );
}

/// Regression prevented: a spring-lever profile using a `$piston_position`
/// variable for its curve's X-axis previously failed preprocessing with
/// `VariableTypeException: ... used as time` due to Python's `stage.get(over)`
/// lookup bug in `preprocessor.rs`.
#[test]
fn piston_position_variable_resolves_as_x_coordinate() {
    let profile = spring_lever_profile(
        "pressure",
        json!([[0, "$peak_p"], ["$stroke_end", 3.6]]),
        valid_limits("pressure"),
    );
    let processed = process_variables(&profile).expect("piston_position X variable resolves");
    assert_eq!(
        processed["stages"][1]["dynamics"]["points"],
        json!([[0, 9.0], [35, 3.6]])
    );

    // Mismatched `$time` variable on an `over: "piston_position"` stage must fail.
    let bad = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], ["$pi_time", 3.6]]),
        valid_limits("pressure"),
    );
    let err = process_variables(&bad).expect_err("time variable rejected on piston_position axis");
    assert!(matches!(err, PreprocessError::VariableType(_)));
    assert_eq!(
        err.to_string(),
        "Variable pi_time of type time used as piston_position"
    );
}

/// Regression prevented: valid pressure-, flow-, and power-over-displacement
/// spring lever profiles must pass validation, report `uses_piston_position_dynamics`,
/// and serialize their resolved runtime fields cleanly for the ESP32.
#[test]
fn valid_power_pressure_and_flow_spring_lever_profiles_pass_validation() {
    let pressure_spring = spring_lever_profile(
        "pressure",
        json!([[0, "$peak_p"], [11, 7.2], [23, 5.2], ["$stroke_end", 3.6]]),
        valid_limits("pressure"),
    );
    assert!(uses_piston_position_dynamics(&pressure_spring));
    assert_eq!(validate_profile(&pressure_spring), Ok(()));

    let mut refs = ReferenceIds::default();
    let esp_payload = prepare_for_esp32(&pressure_spring, &ProgramSettings::default(), &mut refs)
        .expect("pressure spring prepares for ESP32");
    assert_eq!(
        esp_payload["stages"][1]["dynamics"]["points"][3],
        json!([35, 3.6])
    );

    let power_spring = spring_lever_profile(
        "power",
        json!([[0, "$peak_pwr"], [15, 48], [35, 30]]),
        valid_limits("power"),
    );
    assert!(uses_piston_position_dynamics(&power_spring));
    assert_eq!(validate_profile(&power_spring), Ok(()));

    let flow_spring =
        spring_lever_profile("flow", json!([[0, 4.0], [30, 2.0]]), valid_limits("flow"));
    assert_eq!(validate_profile(&flow_spring), Ok(()));

    // Ordinary time-based profile must not be flagged as displacement-driven.
    let mut time_only = pressure_spring;
    time_only["stages"][1]["dynamics"]["over"] = json!("time");
    assert!(!uses_piston_position_dynamics(&time_only));
}

/// Regression prevented: raw ESP32 `motor_position` is inverted (lower at top,
/// higher at bottom), duplicate X (`dx == 0`) divides by zero, and sub-0.01 mm
/// steps can collapse to identical `f32` values on the ESP32.
#[test]
fn inverted_duplicate_and_sub_precision_displacement_points_are_rejected() {
    let inverted =
        spring_lever_profile("power", json!([[70, 80], [10, 30]]), valid_limits("power"));
    assert_displacement_err(&inverted, "strictly increasing");

    let duplicate_x = spring_lever_profile(
        "pressure",
        json!([[10, 9.0], [10, 3.0]]),
        valid_limits("pressure"),
    );
    assert_displacement_err(&duplicate_x, "strictly increasing");

    let exact_min_step = spring_lever_profile(
        "pressure",
        json!([[35.0, 9.0], [35.01, 8.5]]),
        valid_limits("pressure"),
    );
    assert_eq!(validate_profile(&exact_min_step), Ok(()));

    let tiny_step = spring_lever_profile(
        "pressure",
        json!([[35.0, 9.0], [35.0 + MIN_DISPLACEMENT_STEP_MM / 10.0, 3.0]]),
        valid_limits("pressure"),
    );
    assert_displacement_err(&tiny_step, "strictly increasing");
}

/// Regression prevented: displacement X-coordinates outside `0..=MAX_DISPLACEMENT_MM`
/// (`73 mm`)—literal or `$variable`-resolved—must be rejected on an otherwise-valid
/// profile with the exact displacement-range error.
#[test]
fn out_of_range_displacement_x_is_rejected() {
    let negative_x = spring_lever_profile(
        "pressure",
        json!([[-1, 9.0], [20, 4.0]]),
        valid_limits("pressure"),
    );
    assert_displacement_err(&negative_x, "displacement -1 mm must be between 0");

    let beyond_limit = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [MAX_DISPLACEMENT_MM + 0.5, 3.0]]),
        valid_limits("pressure"),
    );
    assert_displacement_err(&beyond_limit, "must be between 0 and 73 mm");

    // Bound also enforced after resolving `$stroke_end`.
    let mut bad_var = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], ["$stroke_end", 3.0]]),
        valid_limits("pressure"),
    );
    bad_var["variables"][0]["value"] = json!(MAX_DISPLACEMENT_MM + 1.0);
    assert_displacement_err(&bad_var, "displacement 74 mm must be between 0");
}

/// Regression prevented: negative motor power, power > 100%, pressure > 12 bar,
/// flow > 12 mL/s, empty point lists, sub-quantization tiny limits, and
/// out-of-range limits must each fail with their specific validation error.
#[test]
fn out_of_range_targets_and_limits_are_rejected() {
    let empty_pts = spring_lever_profile("power", json!([]), valid_limits("power"));
    assert_displacement_err(&empty_pts, "at least one point");

    let negative_power =
        spring_lever_profile("power", json!([[0, -20], [20, 40]]), valid_limits("power"));
    assert_displacement_err(&negative_power, "power target -20% must be between 0");

    let over_power = spring_lever_profile(
        "power",
        json!([[0, MAX_DISPLACEMENT_POWER + 5.0], [20, 40]]),
        valid_limits("power"),
    );
    assert_displacement_err(&over_power, "power target 105% must be between 0");

    let over_pressure = spring_lever_profile(
        "pressure",
        json!([[0, MAX_DISPLACEMENT_PRESSURE + 1.0], [20, 4.0]]),
        valid_limits("pressure"),
    );
    assert_displacement_err(&over_pressure, "pressure target 13 bar must be between 0");

    let over_flow = spring_lever_profile(
        "flow",
        json!([[0, MAX_DISPLACEMENT_FLOW + 1.0], [20, 2.0]]),
        valid_limits("flow"),
    );
    assert_displacement_err(&over_flow, "flow target 13 mL/s must be between 0");

    let bad_p_limit = spring_lever_profile(
        "power",
        json!([[0, 65], [30, 35]]),
        json!([
            {"type": "pressure", "value": MAX_DISPLACEMENT_PRESSURE + 2.0},
            {"type": "flow", "value": 6.5}
        ]),
    );
    assert_displacement_err(&bad_p_limit, "pressure value 14 bar must be between 0");

    let tiny_p_limit = spring_lever_profile(
        "power",
        json!([[0, 65], [30, 35]]),
        json!([
            {"type": "pressure", "value": MIN_EFFECTIVE_LIMIT / 10.0},
            {"type": "flow", "value": 6.5}
        ]),
    );
    assert_displacement_err(&tiny_p_limit, "must be 0 or at least");

    let bad_f_limit = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        json!([{"type": "flow", "value": -1.0}]),
    );
    assert_displacement_err(&bad_f_limit, "flow value -1 mL/s must be between 0");
}

/// Regression prevented: displacement stages without required cross-axis limits,
/// explicit relative `>=` time exit triggers, total program timeout cap, or
/// linear/none interpolation can over-pressurize, slam, overshoot, or stall forever.
#[test]
fn limits_interpolation_timeout_and_total_budget_are_enforced() {
    // Power missing pressure limit.
    let no_p_limit = spring_lever_profile(
        "power",
        json!([[0, 65], [30, 35]]),
        json!([{"type": "flow", "value": 6.5}]),
    );
    assert_displacement_err(&no_p_limit, "requires a positive pressure limit");

    // Power missing flow limit.
    let no_f_limit = spring_lever_profile(
        "power",
        json!([[0, 65], [30, 35]]),
        json!([{"type": "pressure", "value": 11.0}]),
    );
    assert_displacement_err(&no_f_limit, "requires a positive flow limit");

    // Pressure missing flow limit; flow missing pressure limit.
    let pressure_no_flow =
        spring_lever_profile("pressure", json!([[0, 9.0], [30, 4.0]]), json!([]));
    assert_displacement_err(&pressure_no_flow, "requires a positive flow limit");

    let flow_no_pressure = spring_lever_profile("flow", json!([[0, 4.0], [30, 2.0]]), json!([]));
    assert_displacement_err(&flow_no_pressure, "requires a positive pressure limit");

    // Duplicate limit with trailing `value: 0` cannot bypass safety limits.
    let dup_zero_limit = spring_lever_profile(
        "power",
        json!([[0, 65], [30, 35]]),
        json!([
            {"type": "pressure", "value": 10.0},
            {"type": "pressure", "value": 0.0},
            {"type": "flow", "value": 6.5}
        ]),
    );
    assert_displacement_err(&dup_zero_limit, "duplicate 'pressure' limit");

    // `"curve"` interpolation rejected on both power and pressure displacement stages.
    for st in ["power", "pressure"] {
        let mut curved =
            spring_lever_profile(st, json!([[0, 8], [10, 6], [20, 4]]), valid_limits(st));
        curved["stages"][1]["dynamics"]["interpolation"] = json!("curve");
        assert_displacement_err(&curved, "must use 'linear' or 'none' interpolation");
    }

    // Power and multi-point pressure stages require explicit relative `>=` time trigger <= 120 s.
    let mut no_timeout =
        spring_lever_profile("power", json!([[0, 65], [30, 35]]), valid_limits("power"));
    no_timeout["stages"][1]["exit_triggers"] = json!([]);
    assert_displacement_err(&no_timeout, "requires a relative '>=' time exit trigger");

    let mut abs_timeout = no_timeout.clone();
    abs_timeout["stages"][1]["exit_triggers"] =
        json!([{"type": "time", "value": 60, "relative": false, "comparison": ">="}]);
    assert_displacement_err(&abs_timeout, "requires a relative '>=' time exit trigger");

    let mut huge_timeout = no_timeout.clone();
    huge_timeout["stages"][1]["exit_triggers"] = json!([
        {"type": "time", "value": MAX_POWER_DISPLACEMENT_TIMEOUT_S + 10.0, "relative": true, "comparison": ">="}
    ]);
    assert_displacement_err(&huge_timeout, "requires a relative '>=' time exit trigger");

    let mut pressure_no_timeout = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        valid_limits("pressure"),
    );
    pressure_no_timeout["stages"][1]["exit_triggers"] = json!([]);
    assert_displacement_err(
        &pressure_no_timeout,
        "requires a relative '>=' time exit trigger",
    );

    // Cumulative timeout across multiple displacement stages exceeds 180 s budget.
    let per_stage_s = (MAX_TOTAL_DISPLACEMENT_TIMEOUT_S / 2.0) + 10.0;
    let mut chained =
        spring_lever_profile("power", json!([[0, 65], [20, 45]]), valid_limits("power"));
    chained["stages"][1]["exit_triggers"] =
        json!([{"type": "time", "value": per_stage_s, "relative": true, "comparison": ">="}]);
    let mut stage2 = chained["stages"][1].clone();
    stage2["key"] = json!("spring_3");
    stage2["name"] = json!("Spring Tail");
    chained["stages"]
        .as_array_mut()
        .expect("stages")
        .push(stage2);
    assert_displacement_err(&chained, "total piston_position stage timeout");

    // Chaining single-point pressure stages without timeouts also cannot bypass 180 s budget.
    let mut single_chain =
        spring_lever_profile("pressure", json!([[0, 9.0]]), valid_limits("pressure"));
    single_chain["stages"][1]["exit_triggers"] = json!([]);
    let extra = single_chain["stages"][1].clone();
    for idx in 2..=4 {
        let mut s = extra.clone();
        s["key"] = json!(format!("spring_single_{idx}"));
        s["name"] = json!(format!("Spring Single {idx}"));
        single_chain["stages"]
            .as_array_mut()
            .expect("stages")
            .push(s);
    }
    assert_displacement_err(&single_chain, "total piston_position stage timeout");

    // A single-point stage with an explicit invalid timeout (999 s) must be
    // rejected rather than silently falling back to the 60 s budget.
    let mut single_huge_timeout =
        spring_lever_profile("pressure", json!([[0, 9.0]]), valid_limits("pressure"));
    single_huge_timeout["stages"][1]["exit_triggers"] =
        json!([{"type": "time", "value": 999, "relative": true, "comparison": ">="}]);
    assert_displacement_err(
        &single_huge_timeout,
        "requires a relative '>=' time exit trigger",
    );
}

/// Regression prevented: reserved ESP32/backend status names (`idle`, `purge`,
/// etc.), duplicate variable keys, out-of-range `final_weight`, out-of-range
/// `piston_position` exit triggers, and malformed points must all be rejected.
#[test]
fn reserved_stage_names_duplicate_vars_and_exit_triggers_are_rejected() {
    let mut reserved_name = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        valid_limits("pressure"),
    );
    reserved_name["stages"][1]["name"] = json!("idle");
    assert_displacement_err(&reserved_name, "reserved machine control state");

    let mut dup_var = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        valid_limits("pressure"),
    );
    dup_var["variables"]
        .as_array_mut()
        .expect("vars")
        .push(json!({
            "name": "Duplicate Stroke",
            "key": "stroke_end",
            "type": "piston_position",
            "value": 20
        }));
    assert_displacement_err(&dup_var, "duplicate variable key");

    let mut bad_weight = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        valid_limits("pressure"),
    );
    bad_weight["final_weight"] = json!(MAX_DISPLACEMENT_FINAL_WEIGHT_G + 50.0);
    assert_displacement_err(&bad_weight, "final_weight must be between 0");

    let mut bad_piston_exit = spring_lever_profile(
        "pressure",
        json!([[0, 9.0], [30, 4.0]]),
        valid_limits("pressure"),
    );
    bad_piston_exit["stages"][1]["exit_triggers"] = json!([
        {"type": "time", "value": 60, "relative": true, "comparison": ">="},
        {"type": "piston_position", "value": MAX_DISPLACEMENT_MM + 5.0, "relative": false, "comparison": ">="}
    ]);
    assert_displacement_err(&bad_piston_exit, "exit trigger 1 piston_position");

    // Calling `validate_displacement_stages` directly rejects malformed points.
    let malformed = json!({
        "stages": [{
            "type": "pressure",
            "dynamics": {"over": "piston_position", "points": ["not-a-point"]},
            "limits": [{"type": "flow", "value": 6.0}]
        }]
    });
    assert!(profile::validate_displacement_stages(&malformed).is_err());
}
