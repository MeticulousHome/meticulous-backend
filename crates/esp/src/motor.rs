//! `monitoring/motor_power_monitoring.py`: the motor's energy over a sliding
//! window, which stops a shot when the motor is stressed.
//!
//! Only the calculation lives here. The Python also persists the total, and
//! the backend keeps doing that:
//!
//! - file: `$MOTOR_ENERGY_PATH/motor_energy`, `MOTOR_ENERGY_PATH` defaulting
//!   to `/meticulous-user/syslog/energy`;
//! - at startup (module import), if the file exists: read it, and call
//!   [`EnergyCalculator::restore`] with its text and `time.time()` minus its
//!   mtime;
//! - from then on, once a second (a thread started at import): create the
//!   directory if missing and overwrite the file with
//!   [`EnergyCalculator::saved_text`] (`str(total_energy)`, no newline).

use std::collections::VecDeque;

use pyfmt::{py_float, repr_f64};

use crate::pynum::{PyNum, py_max, py_strip};

/// `INTEGRATION_WINDOW_TIME`, seconds.
pub const INTEGRATION_WINDOW_TIME: i64 = 600;
/// `CONSTANT_DISSIPATED_ENERGY`.
pub const CONSTANT_DISSIPATED_ENERGY: i64 = 0;
/// `MAX_ENERGY_ALLOWED`: `Machine.stopMotorIfHot` raises the
/// `MOTOR_STRESSED` alarm (10 minutes) at or above it, and ends a running
/// profile with `home`.
pub const MAX_ENERGY_ALLOWED: i64 = 25000;
/// `APPROX_SAMPLE_RATE`: ESP updates per second.
pub const APPROX_SAMPLE_RATE: i64 = 10;
/// The default of `MOTOR_ENERGY_PATH`.
pub const DEFAULT_MOTOR_ENERGY_PATH: &str = "/meticulous-user/syslog/energy";
/// The file name under `MOTOR_ENERGY_PATH` (`f"{name}_energy"`, name `motor`).
pub const MOTOR_ENERGY_FILE_NAME: &str = "motor_energy";

/// `energy >= MAX_ENERGY_ALLOWED`.
pub fn exceeds_max_energy(energy: f64) -> bool {
    energy >= MAX_ENERGY_ALLOWED as f64
}

/// Tier 1: Sustained low-pressure stiction-stall threshold (seconds) during
/// active extraction. Catches low-PWM / low-pressure stalls (< 1.5 bar) where
/// `EnergyCalculator` accumulates too little energy to trip `MOTOR_STRESSED`.
pub const STALL_TRIP_SECONDS: f64 = 15.0;
/// Tier 2: Sustained high-torque stall backstop (seconds) independent of
/// pressure and `is_extracting`. Catches moderate-pressure stalls (where
/// `EnergyCalculator` never reaches 25,000) and missed extraction transitions
/// while remaining longer than legitimate 20–30 s blooming/preinfusion soaks.
pub const EXTENDED_STALL_TRIP_SECONDS: f64 = 45.0;
/// Motor speed below this (mm/s) while actively driven counts as stalled.
pub const STALL_SPEED_THRESHOLD_MM_S: f64 = 0.05;
/// Tier 1 minimum positive forward PWM (%) indicating downward drive.
pub const STALL_MIN_POWER_PCT: f64 = 10.0;
/// Tier 1 minimum absolute motor current (A) indicating winding load (well
/// above the ~0.12–0.15 A quiescent current at end-stops with ±100% PWM).
pub const STALL_MIN_CURRENT_A: f64 = 0.7;
/// Tier 1 maximum chamber pressure (bar) for fast low-pressure stall tripping.
pub const STALL_MAX_PRESSURE_BAR: f64 = 1.5;
/// Tier 2 minimum positive forward PWM (%) for pressure-independent stall backstop.
pub const EXTENDED_STALL_MIN_POWER_PCT: f64 = 15.0;
/// Tier 2 minimum absolute motor current (A) for pressure-independent stall backstop.
pub const EXTENDED_STALL_MIN_CURRENT_A: f64 = 0.8;
/// Motor temperature threshold (°C) for thermistor / driver temp protection.
pub const MAX_MOTOR_TEMP_C: f64 = 85.0;
/// Debounce duration (seconds) for over-temperature trips.
pub const OVER_TEMP_TRIP_SECONDS: f64 = 2.0;
/// Hard backend over-pressure backstop (bar) above the 12 bar operating ceiling.
pub const MAX_SAFE_PRESSURE_BAR: f64 = 13.0;
/// Hysteresis release pressure (bar) that clears the persistent over-pressure
/// interlock once pressure subsides back inside the safe operating envelope.
pub const OVER_PRESSURE_RESET_BAR: f64 = 12.0;
/// Debounce duration (seconds) for over-pressure trips.
pub const OVER_PRESSURE_TRIP_SECONDS: f64 = 1.0;
/// Minimum interval (seconds) between repeated over-pressure protective-stop
/// retries while pressure remains > [`MAX_SAFE_PRESSURE_BAR`].
pub const OVER_PRESSURE_RETRY_SECONDS: f64 = 2.0;
/// Maximum allowed gap (seconds) between consecutive samples in a debounce window
/// so two isolated samples across a telemetry blackout cannot satisfy a sustained check.
pub const MAX_TELEMETRY_GAP_SECONDS: f64 = 2.0;
/// Maximum age (seconds) of the paired `ShotData` frame before pressure is treated
/// as stale/missing rather than silently reused.
pub const MAX_TELEMETRY_STALE_SECONDS: f64 = 1.5;
/// Sustained duration (seconds) of missing/NaN/stale telemetry while the motor is
/// actively driven before tripping a protective telemetry-loss fault.
pub const TELEMETRY_LOSS_TRIP_SECONDS: f64 = 2.0;

/// Independent hardware safety conditions reported by [`MotorSafetyGuard::observe`].
///
/// Each condition is evaluated independently so `over_temperature` can never
/// mask an active `over_pressure` abort, and the persistent over-pressure
/// interlock is separated from the one-shot user notification latch.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct MotorSafetyStatus {
    /// Whether the persistent over-pressure interlock is currently active.
    pub over_pressure_active: bool,
    /// Chamber pressure when a protective stop should be issued (true on initial
    /// trip and on bounded [`OVER_PRESSURE_RETRY_SECONDS`] retries while pressure
    /// remains > [`MAX_SAFE_PRESSURE_BAR`]).
    pub over_pressure_abort: Option<f64>,
    /// True once per over-pressure excursion when the user notification should fire.
    pub over_pressure_notify: bool,
    /// Motor temperature (`motor_thermistor` or `motor_temp`) stayed >= [`MAX_MOTOR_TEMP_C`]
    /// for >= [`OVER_TEMP_TRIP_SECONDS`].
    pub over_temperature: Option<f64>,
    /// Piston remained stationary under forward drive (Tier 1 low-pressure or
    /// Tier 2 extended high-torque stall).
    pub stalled_seconds: Option<f64>,
    /// Pressure or speed telemetry was missing/NaN/stale while actively driving
    /// for >= [`TELEMETRY_LOSS_TRIP_SECONDS`].
    pub telemetry_loss_seconds: Option<f64>,
}

impl MotorSafetyStatus {
    pub fn is_empty(&self) -> bool {
        !self.over_pressure_active
            && self.over_pressure_abort.is_none()
            && !self.over_pressure_notify
            && self.over_temperature.is_none()
            && self.stalled_seconds.is_none()
            && self.telemetry_loss_seconds.is_none()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct DebounceWindow {
    since: Option<f64>,
    last_seen: Option<f64>,
}

impl DebounceWindow {
    fn reset(&mut self) {
        self.since = None;
        self.last_seen = None;
    }

    fn observe(&mut self, active: bool, now: f64, threshold_s: f64) -> Option<f64> {
        if !active {
            self.reset();
            return None;
        }
        let continuous = self
            .last_seen
            .is_some_and(|prev| now >= prev && (now - prev) <= MAX_TELEMETRY_GAP_SECONDS);
        let start = if continuous {
            match self.since {
                Some(s) if now >= s => s,
                _ => {
                    self.since = Some(now);
                    now
                }
            }
        } else {
            self.since = Some(now);
            now
        };
        self.last_seen = Some(now);
        let elapsed = now - start;
        (elapsed >= threshold_s).then_some(elapsed)
    }
}

/// Pure, debounced runtime safety monitor complementing [`EnergyCalculator`].
///
/// `EnergyCalculator` stays byte-compatible with the legacy Python formula
/// (`|pwm|/100 * |I| / max(flow, 0.005) * dt * |pressure|`). `MotorSafetyGuard`
/// adds independent, continuity-checked protection for:
/// - persistent over-pressure interlock with bounded abort retries and one-shot notification;
/// - motor thermistor / driver over-temperature;
/// - Tier 1 low-pressure stiction stalls + Tier 2 extended sustained-drive stalls;
/// - active-drive telemetry loss (stale/NaN pressure or speed).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MotorSafetyGuard {
    stall_low_p: DebounceWindow,
    stall_extended: DebounceWindow,
    over_temp: DebounceWindow,
    over_pressure: DebounceWindow,
    telemetry_loss: DebounceWindow,
    over_pressure_active: bool,
    over_pressure_notified: bool,
    last_over_pressure_abort_at: Option<f64>,
}

/// Telemetry sample fed to [`MotorSafetyGuard::observe`].
#[derive(Debug, Clone, Copy)]
pub struct MotorSafetySample {
    pub is_extracting: bool,
    pub motor_speed: f64,
    pub motor_power: f64,
    pub motor_current: f64,
    pub motor_temp: f64,
    pub motor_thermistor: f64,
    pub pressure: f64,
}

impl MotorSafetyGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Full reset (for tests or explicit re-initialization).
    pub fn reset(&mut self) {
        self.reset_session();
        self.over_pressure_active = false;
        self.over_pressure_notified = false;
    }

    /// Reset transient session debounce timers on ESP reboot, reset, or flash
    /// while **preserving** any active physical over-pressure interlock until
    /// fresh telemetry confirms `pressure <= OVER_PRESSURE_RESET_BAR`.
    pub fn reset_session(&mut self) {
        self.stall_low_p.reset();
        self.stall_extended.reset();
        self.over_temp.reset();
        self.over_pressure.reset();
        self.telemetry_loss.reset();
        self.last_over_pressure_abort_at = None;
    }

    /// Clear only the motor-cooldown timers (`stall` and `over_temp`) after raising
    /// `MotorStressed`, preserving the persistent over-pressure interlock and
    /// notification state.
    pub fn reset_motor_timers(&mut self) {
        self.stall_low_p.reset();
        self.stall_extended.reset();
        self.over_temp.reset();
    }

    /// Whether the persistent over-pressure interlock is currently latched.
    /// `Machine::action("start")` and `Machine::action("purge")` must be refused
    /// while this is `true`.
    pub fn is_over_pressure_active(&self) -> bool {
        self.over_pressure_active
    }

    /// Observe one 10 Hz sensor/shot frame at monotonic time `now` (seconds).
    /// Evaluates over-pressure, over-temperature, stalls, and telemetry loss independently.
    pub fn observe(&mut self, sample: MotorSafetySample, now: f64) -> MotorSafetyStatus {
        let mut status = MotorSafetyStatus {
            over_pressure_active: self.over_pressure_active,
            ..MotorSafetyStatus::default()
        };
        if !now.is_finite() {
            return status;
        }

        // 1. Sustained over-pressure backstop (checked in ALL states, never gated on
        // `is_extracting` and never masked by over-temperature). Separates:
        // - `over_pressure_active` (persistent interlock until pressure <= 12 bar),
        // - `over_pressure_notified` (one-shot user notification per excursion),
        // - `over_pressure_abort` (initial abort + bounded 2 s retry while > 13 bar).
        let over_pressure_high =
            sample.pressure.is_finite() && sample.pressure > MAX_SAFE_PRESSURE_BAR;
        if sample.pressure.is_finite() && sample.pressure <= OVER_PRESSURE_RESET_BAR {
            self.over_pressure_active = false;
            self.over_pressure_notified = false;
            self.last_over_pressure_abort_at = None;
            self.over_pressure.reset();
        } else if !self.over_pressure_active {
            if self
                .over_pressure
                .observe(over_pressure_high, now, OVER_PRESSURE_TRIP_SECONDS)
                .is_some()
            {
                self.over_pressure_active = true;
                self.over_pressure.reset();
                if !self.over_pressure_notified {
                    self.over_pressure_notified = true;
                    status.over_pressure_notify = true;
                }
                self.last_over_pressure_abort_at = Some(now);
                status.over_pressure_abort = Some(sample.pressure);
            }
        } else if over_pressure_high {
            let retry_due = self
                .last_over_pressure_abort_at
                .is_none_or(|prev| now < prev || (now - prev) >= OVER_PRESSURE_RETRY_SECONDS);
            if retry_due {
                self.last_over_pressure_abort_at = Some(now);
                status.over_pressure_abort = Some(sample.pressure);
            }
        }
        status.over_pressure_active = self.over_pressure_active;

        // 2. Motor over-temperature (checked in all states, not just extracting).
        // `motor_thermistor` is 0.0 on older hardware without a populated sensor.
        let thermistor = (sample.motor_thermistor.is_finite() && sample.motor_thermistor > 0.0)
            .then_some(sample.motor_thermistor);
        let driver_temp = sample.motor_temp.is_finite().then_some(sample.motor_temp);
        let peak_temp = match (thermistor, driver_temp) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let over_temp_active = peak_temp.is_some_and(|t| t >= MAX_MOTOR_TEMP_C);
        if self
            .over_temp
            .observe(over_temp_active, now, OVER_TEMP_TRIP_SECONDS)
            .is_some()
        {
            status.over_temperature = peak_temp;
        }

        // 3. Two-tier motor stall watchdog:
        // - Tier 1 (15 s): active extraction, forward PWM >= 10%, |I| >= 0.7 A,
        //   |P| < 1.5 bar, |speed| < 0.05 mm/s (closes EnergyCalculator blind spot).
        // - Tier 2 (45 s): ANY state (even if `is_extracting` missed or pressure >= 1.5 bar),
        //   forward PWM >= 15%, |I| >= 0.8 A, |speed| < 0.05 mm/s (catches indefinite
        //   moderate-pressure stalls without false-tripping 20–30 s bloom soaks).
        let stationary =
            sample.motor_speed.is_finite() && sample.motor_speed.abs() < STALL_SPEED_THRESHOLD_MM_S;
        let low_p_stalled = sample.is_extracting
            && stationary
            && sample.motor_power.is_finite()
            && sample.motor_power >= STALL_MIN_POWER_PCT
            && sample.motor_current.is_finite()
            && sample.motor_current.abs() >= STALL_MIN_CURRENT_A
            && sample.pressure.is_finite()
            && sample.pressure.abs() < STALL_MAX_PRESSURE_BAR;
        let extended_stalled = stationary
            && sample.motor_power.is_finite()
            && sample.motor_power >= EXTENDED_STALL_MIN_POWER_PCT
            && sample.motor_current.is_finite()
            && sample.motor_current.abs() >= EXTENDED_STALL_MIN_CURRENT_A;

        let t1 = self
            .stall_low_p
            .observe(low_p_stalled, now, STALL_TRIP_SECONDS);
        let t2 = self
            .stall_extended
            .observe(extended_stalled, now, EXTENDED_STALL_TRIP_SECONDS);
        status.stalled_seconds = t1.or(t2);

        // 4. Active-drive telemetry loss: forward motor load with missing/NaN/stale
        // pressure or speed for >= 3.0 s cannot be assumed safe.
        let actively_driving = sample.motor_power.is_finite()
            && sample.motor_power >= EXTENDED_STALL_MIN_POWER_PCT
            && sample.motor_current.is_finite()
            && sample.motor_current.abs() >= EXTENDED_STALL_MIN_CURRENT_A;
        let missing_critical_telemetry =
            !sample.pressure.is_finite() || !sample.motor_speed.is_finite();
        status.telemetry_loss_seconds = self.telemetry_loss.observe(
            actively_driving && missing_critical_telemetry,
            now,
            TELEMETRY_LOSS_TRIP_SECONDS,
        );

        status
    }
}

/// `calculate_motor_energy` raised `TypeError` on a `"NaN"` string or
/// `None` in a field it does arithmetic with. In Python the exception leaves
/// `Machine.stopMotorIfHot` and ends the serial reader thread; a `Data` line
/// with `nan` flow followed by a `Sensors` line is enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("TypeError: {field} is not a number")]
pub struct NotANumber {
    pub field: &'static str,
}

/// What [`EnergyCalculator::restore`] made of the saved file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// Restored, with the energy dissipated while the machine was off taken
    /// away.
    Restored,
    /// The file's time lies in the future: restored without that
    /// compensation (logged as a warning).
    RestoredFromTheFuture,
    /// The window is not a whole number of seconds, so Python's `range()`
    /// raised after the total was restored: no history (warning).
    RestoredWithoutHistory,
    /// The text is not a float: nothing restored (warning).
    Unreadable,
}

/// `EnergyCalculator`.
#[derive(Debug, Clone, PartialEq)]
pub struct EnergyCalculator {
    window_seconds: f64,
    /// `(energy, monotonic timestamp)`, oldest first.
    history: VecDeque<(f64, f64)>,
    total_energy: f64,
}

impl EnergyCalculator {
    /// `EnergyCalculator(integration_window_seconds, name)` without its file
    /// and thread. A window that is not positive becomes 1 second.
    pub fn new(integration_window_seconds: f64) -> Self {
        EnergyCalculator {
            window_seconds: if integration_window_seconds > 0.0 {
                integration_window_seconds
            } else {
                1.0
            },
            history: VecDeque::new(),
            total_energy: 0.0,
        }
    }

    /// The calculator the backend uses (`motor_energy_calculator`).
    pub fn motor() -> Self {
        EnergyCalculator::new(INTEGRATION_WINDOW_TIME as f64)
    }

    pub fn total_energy(&self) -> f64 {
        self.total_energy
    }

    pub fn window_seconds(&self) -> f64 {
        self.window_seconds
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// What the save thread writes: `str(total_energy)`.
    pub fn saved_text(&self) -> String {
        repr_f64(self.total_energy)
    }

    /// The constructor's restore from the saved file: `saved` is the file's
    /// text, `seconds_since_saved` is `time.time()` minus its mtime. The
    /// machine is assumed to have dissipated `MAX_ENERGY_ALLOWED` per window
    /// while off, and the remaining energy is spread over a synthetic window
    /// of samples ending at `now`.
    pub fn restore(&mut self, saved: &str, seconds_since_saved: f64, now: f64) -> RestoreOutcome {
        let Some(total) = py_float(py_strip(saved)) else {
            return RestoreOutcome::Unreadable;
        };
        self.total_energy = total;
        let slope = (0 - MAX_ENERGY_ALLOWED) as f64 / self.window_seconds;
        let mut outcome = RestoreOutcome::Restored;
        if seconds_since_saved > 0.0 {
            self.total_energy = py_max(self.total_energy + seconds_since_saved * slope, 0.0);
        } else {
            outcome = RestoreOutcome::RestoredFromTheFuture;
        }
        if self.window_seconds.fract() != 0.0 {
            return RestoreOutcome::RestoredWithoutHistory;
        }
        let number_of_samples = self.window_seconds as i64 * APPROX_SAMPLE_RATE;
        let energy_per_sample = self.total_energy / number_of_samples.max(1) as f64;
        for sample_idx in 0..number_of_samples {
            self.history.push_front((
                energy_per_sample,
                now - (sample_idx as f64 / APPROX_SAMPLE_RATE as f64),
            ));
        }
        outcome
    }

    /// `calculate_motor_energy(sensors, shot)`: integrates the motor's power
    /// (scaled by pressure over flow) since the previous sample and drops
    /// what left the window. `shot` is `(flow, pressure)` of
    /// `Machine.data_sensors`, `None` when there is no shot data.
    pub fn calculate_motor_energy(
        &mut self,
        motor_power: &PyNum,
        motor_current: &PyNum,
        shot: Option<(&PyNum, &PyNum)>,
        now: f64,
    ) -> Result<f64, NotANumber> {
        let flow = match shot {
            Some((flow, _)) => flow.as_f64().ok_or(NotANumber { field: "flow" })?,
            None => 0.0,
        };
        let flow = py_max(flow, 0.005);
        let motor_power = motor_power.as_f64().ok_or(NotANumber {
            field: "motor_power",
        })?;
        let motor_current = motor_current.as_f64().ok_or(NotANumber {
            field: "motor_current",
        })?;
        let power = (motor_power / 100.0).abs() * motor_current.abs() / flow;
        let Some(&(_, last_timestamp)) = self.history.back() else {
            self.history.push_back((0.0, now));
            return Ok(0.0);
        };

        let mut d_t = now - last_timestamp;
        if d_t < 0.0 {
            d_t = 0.0;
        }

        let added_energy = match shot {
            Some((_, pressure)) => {
                let pressure = pressure.as_f64().ok_or(NotANumber { field: "pressure" })?;
                power * d_t * pressure.abs()
            }
            None => power * d_t,
        };
        self.history.push_back((added_energy, now));

        self.total_energy += added_energy;
        let dissipated = CONSTANT_DISSIPATED_ENERGY as f64;
        if self.total_energy - dissipated >= 0.0 {
            self.total_energy -= dissipated;
        }

        let mut energy_to_remove = 0.0;
        while let Some(&(energy, timestamp)) = self.history.front() {
            let expired = now - timestamp > self.window_seconds;
            if !expired {
                break;
            }
            energy_to_remove += energy;
            self.history.pop_front();
        }
        self.total_energy -= energy_to_remove;
        Ok(self.total_energy)
    }

    /// `restart`: empty history and total, default window.
    pub fn restart(&mut self) {
        self.history.clear();
        self.total_energy = 0.0;
        self.window_seconds = INTEGRATION_WINDOW_TIME as f64;
    }

    /// `set_window_time`: drops, one by one, what the new window no longer
    /// covers, measured from the newest sample.
    pub fn set_window_time(&mut self, new_window_time: f64) {
        self.window_seconds = new_window_time;
        let Some(&(_, now)) = self.history.back() else {
            return;
        };
        while let Some(&(energy, timestamp)) = self.history.front() {
            let expired = now - timestamp > self.window_seconds;
            if !expired {
                break;
            }
            self.total_energy -= energy;
            self.history.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_sample_only_starts_the_history() {
        let mut calc = EnergyCalculator::motor();
        let one = PyNum::Float(1.0);
        assert_eq!(calc.calculate_motor_energy(&one, &one, None, 5.0), Ok(0.0));
        assert_eq!(calc.history_len(), 1);
        // power = |100 / 100| * |2| / max(0, 0.005), over 1 s, times |pressure|.
        let energy = calc
            .calculate_motor_energy(
                &PyNum::Float(100.0),
                &PyNum::Float(2.0),
                Some((&PyNum::Int(0), &PyNum::Float(-2.0))),
                6.0,
            )
            .expect("numbers");
        assert_eq!(energy, 1.0 * 2.0 / 0.005 * 1.0 * 2.0);
        assert!(exceeds_max_energy(25000.0));
        assert!(!exceeds_max_energy(24999.9));
    }

    #[test]
    fn nan_string_flow_is_a_type_error() {
        let mut calc = EnergyCalculator::motor();
        let one = PyNum::Float(1.0);
        assert_eq!(
            calc.calculate_motor_energy(&one, &one, Some((&PyNum::NanString, &one)), 1.0),
            Err(NotANumber { field: "flow" })
        );
        // The pressure is only used once there is a previous sample.
        assert!(
            calc.calculate_motor_energy(&one, &one, Some((&one, &PyNum::NanString)), 1.0)
                .is_ok()
        );
        assert_eq!(
            calc.calculate_motor_energy(&one, &one, Some((&one, &PyNum::NanString)), 2.0),
            Err(NotANumber { field: "pressure" })
        );
    }

    fn base_sample() -> MotorSafetySample {
        MotorSafetySample {
            is_extracting: true,
            motor_speed: 0.7,
            motor_power: 60.0,
            motor_current: 4.5,
            motor_temp: 38.0,
            motor_thermistor: 0.0,
            pressure: 8.8,
        }
    }

    /// Regression prevented: low-PWM stiction stalls (14.9% @ 0 bar), moderate-
    /// pressure stalls (15% @ 0.8 bar where EnergyCalculator never hits 25,000),
    /// and extended 45 s stalls (even with missed `is_extracting`) must trip, while
    /// normal slow shots, end-stop ±100% PWM at ~0.15 A, negative retraction, and
    /// legitimate 25–30 s pressurized bloom/preinfusion soaks must NEVER false-trip.
    #[test]
    fn motor_safety_guard_catches_stalls_without_false_trips() {
        let mut guard = MotorSafetyGuard::new();
        // Normal slow spring extraction never trips.
        for i in 0..200 {
            let s = base_sample();
            assert!(guard.observe(s, i as f64 * 0.1).is_empty());
        }

        // End-stop frame (emulated.shot.json: ±100% PWM, ~0.15 A current, 0 mm/s)
        // must never trip even if held for 60 s.
        let end_stop = MotorSafetySample {
            motor_speed: 0.0,
            motor_power: 100.0,
            motor_current: 0.15,
            pressure: 0.0,
            ..base_sample()
        };
        for i in 0..600 {
            assert!(guard.observe(end_stop, 20.0 + i as f64 * 0.1).is_empty());
        }

        // Retracting at negative PWM (-100%, 1.2 A, 0 mm/s) must never trip.
        let retract_stop = MotorSafetySample {
            motor_speed: 0.0,
            motor_power: -100.0,
            motor_current: -1.2,
            pressure: 0.0,
            ..base_sample()
        };
        for i in 0..600 {
            assert!(
                guard
                    .observe(retract_stop, 90.0 + i as f64 * 0.1)
                    .is_empty()
            );
        }

        // Legitimate 30 s pressurized bloom/preinfusion soak (2.5 bar, 25% PWM,
        // 2.0 A, 0.0 mm/s) must never false-trip (pressure >= 1.5 bar, < 45 s).
        let bloom_soak = MotorSafetySample {
            motor_speed: 0.0,
            motor_power: 25.0,
            motor_current: 2.0,
            pressure: 2.5,
            ..base_sample()
        };
        for i in 0..300 {
            assert!(guard.observe(bloom_soak, 160.0 + i as f64 * 0.1).is_empty());
        }

        // Tier 1: low-PWM stiction stall (14.9% PWM, 1.0 A, 0.0 bar) AND moderate-
        // pressure stall (15% PWM, 0.8 A, 0.8 bar) both trip at 15 s (continuous 1 Hz).
        guard.reset();
        let low_pwm_stall = MotorSafetySample {
            motor_speed: 0.0,
            motor_power: 14.9,
            motor_current: 1.0,
            pressure: 0.0,
            ..base_sample()
        };
        for s in 0..15 {
            assert!(guard.observe(low_pwm_stall, 200.0 + s as f64).is_empty());
        }
        assert_eq!(
            guard.observe(low_pwm_stall, 215.0).stalled_seconds,
            Some(STALL_TRIP_SECONDS)
        );

        guard.reset();
        let mod_p_stall = MotorSafetySample {
            motor_speed: 0.0,
            motor_power: 15.0,
            motor_current: 0.8,
            pressure: 0.8,
            ..base_sample()
        };
        for s in 0..15 {
            assert!(guard.observe(mod_p_stall, 300.0 + s as f64).is_empty());
        }
        assert_eq!(
            guard.observe(mod_p_stall, 315.0).stalled_seconds,
            Some(STALL_TRIP_SECONDS)
        );

        // Tier 2: sustained high-torque stall at 2.5 bar even when `is_extracting == false`
        // (missed closing-valve transition) trips at 45 s.
        guard.reset();
        let missed_extract_stall = MotorSafetySample {
            is_extracting: false,
            motor_speed: 0.0,
            motor_power: 20.0,
            motor_current: 1.5,
            pressure: 2.5,
            ..base_sample()
        };
        for s in 0..45 {
            assert!(
                guard
                    .observe(missed_extract_stall, 400.0 + s as f64)
                    .is_empty()
            );
        }
        assert_eq!(
            guard.observe(missed_extract_stall, 445.0).stalled_seconds,
            Some(EXTENDED_STALL_TRIP_SECONDS)
        );

        // Telemetry gap > MAX_TELEMETRY_GAP_SECONDS resets debounce so two isolated
        // samples cannot falsely satisfy a 15 s sustained duration.
        guard.reset();
        assert!(guard.observe(low_pwm_stall, 500.0).is_empty());
        assert!(guard.observe(low_pwm_stall, 516.0).is_empty());

        // Non-monotonic timestamp resets cleanly instead of sticking.
        guard.reset();
        assert!(guard.observe(low_pwm_stall, 600.0).is_empty());
        assert!(guard.observe(low_pwm_stall, 590.0).is_empty());
        for s in 1..15 {
            assert!(guard.observe(low_pwm_stall, 590.0 + s as f64).is_empty());
        }
        assert_eq!(
            guard.observe(low_pwm_stall, 605.0).stalled_seconds,
            Some(STALL_TRIP_SECONDS)
        );
    }

    /// Regression prevented: over-pressure must establish a persistent interlock
    /// separate from the one-shot notification latch, retry protective stop every
    /// `OVER_PRESSURE_RETRY_SECONDS` while pressure stays > 13 bar, never be masked
    /// by over-temperature, and active-drive NaN/stale telemetry must fault after
    /// `TELEMETRY_LOSS_TRIP_SECONDS`.
    #[test]
    fn motor_safety_guard_over_pressure_interlock_over_temp_and_telemetry_loss() {
        let mut guard = MotorSafetyGuard::new();

        // Single spike above 85 C resets when temp drops back.
        let hot = MotorSafetySample {
            motor_thermistor: MAX_MOTOR_TEMP_C + 2.0,
            ..base_sample()
        };
        assert!(guard.observe(hot, 10.0).is_empty());
        assert!(guard.observe(base_sample(), 11.0).is_empty());

        // Sustained >= 2.0 s trips OverTemperature (even when idle).
        let hot_idle = MotorSafetySample {
            is_extracting: false,
            motor_thermistor: MAX_MOTOR_TEMP_C + 1.0,
            ..base_sample()
        };
        assert!(guard.observe(hot_idle, 20.0).is_empty());
        assert!(guard.observe(hot_idle, 21.0).is_empty());
        assert_eq!(
            guard.observe(hot_idle, 22.0).over_temperature,
            Some(MAX_MOTOR_TEMP_C + 1.0)
        );

        // Simultaneous OverTemperature + OverPressure (even when `!is_extracting`)
        // reports BOTH: persistent interlock, one-shot notify, and initial abort.
        let hot_and_over_p = MotorSafetySample {
            is_extracting: false,
            motor_thermistor: MAX_MOTOR_TEMP_C + 3.0,
            pressure: MAX_SAFE_PRESSURE_BAR + 0.5,
            ..base_sample()
        };
        let s1 = guard.observe(hot_and_over_p, 23.0);
        assert_eq!(s1.over_temperature, Some(MAX_MOTOR_TEMP_C + 3.0));
        assert!(!s1.over_pressure_active);
        assert_eq!(s1.over_pressure_abort, None);

        let s2 = guard.observe(hot_and_over_p, 24.0);
        assert_eq!(s2.over_temperature, Some(MAX_MOTOR_TEMP_C + 3.0));
        assert!(s2.over_pressure_active);
        assert!(s2.over_pressure_notify);
        assert_eq!(s2.over_pressure_abort, Some(MAX_SAFE_PRESSURE_BAR + 0.5));
        assert!(guard.is_over_pressure_active());

        // Next second (25.0): interlock stays active, NO duplicate notification,
        // NO retry yet (< OVER_PRESSURE_RETRY_SECONDS).
        let s3 = guard.observe(hot_and_over_p, 25.0);
        assert!(s3.over_pressure_active);
        assert!(!s3.over_pressure_notify);
        assert_eq!(s3.over_pressure_abort, None);

        // At +2.0 s (26.0): bounded abort retry fires WITHOUT re-notifying.
        let s4 = guard.observe(hot_and_over_p, 26.0);
        assert!(s4.over_pressure_active);
        assert!(!s4.over_pressure_notify);
        assert_eq!(s4.over_pressure_abort, Some(MAX_SAFE_PRESSURE_BAR + 0.5));

        // Session reset (ESP reboot/reset) preserves the physical over-pressure
        // interlock until fresh telemetry confirms pressure <= 12.0 bar.
        guard.reset_session();
        assert!(guard.is_over_pressure_active());

        // Pressure falling to 12.5 bar keeps interlock latched; <= 12.0 bar clears it.
        let mid_p = MotorSafetySample {
            pressure: 12.5,
            ..base_sample()
        };
        assert!(guard.observe(mid_p, 27.0).over_pressure_active);
        let safe = MotorSafetySample {
            pressure: OVER_PRESSURE_RESET_BAR,
            ..base_sample()
        };
        assert!(guard.observe(safe, 28.0).is_empty());
        assert!(!guard.is_over_pressure_active());

        // Idle NaN readings never panic or false-trip.
        guard.reset();
        let idle_nan = MotorSafetySample {
            is_extracting: false,
            motor_speed: f64::NAN,
            motor_power: 0.0,
            motor_current: 0.0,
            motor_temp: f64::NAN,
            motor_thermistor: f64::NAN,
            pressure: f64::NAN,
        };
        for s in 0..10 {
            assert!(guard.observe(idle_nan, 40.0 + s as f64).is_empty());
        }

        // Active forward drive with NaN/stale pressure faults after TELEMETRY_LOSS_TRIP_SECONDS.
        let drive_nan = MotorSafetySample {
            is_extracting: true,
            motor_power: 45.0,
            motor_current: 2.5,
            motor_speed: 0.4,
            pressure: f64::NAN,
            ..base_sample()
        };
        assert!(guard.observe(drive_nan, 60.0).is_empty());
        assert!(guard.observe(drive_nan, 61.0).is_empty());
        assert_eq!(
            guard.observe(drive_nan, 62.0).telemetry_loss_seconds,
            Some(TELEMETRY_LOSS_TRIP_SECONDS)
        );
    }
}
