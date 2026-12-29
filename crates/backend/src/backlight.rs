//! `backlight_controller.py`: fade the display's sysfs backlight to a
//! fraction of its maximum on a background thread.
//!
//! The level a client asks for (1 awake, 0.33 on the idle screen, 0 off) is
//! relative to the user's `screen_brightness` setting: the panel goes to
//! `level * perceived_to_light(screen_brightness)` of its maximum. The setting
//! stays linear in how bright the screen looks; only the light it asks of the
//! panel follows the eye's curve.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;

use crate::config::{SCREEN_BRIGHTNESS_MAX, SCREEN_BRIGHTNESS_MIN};
use crate::os_update::python_round;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interpolation {
    Linear,
    Curve,
}

pub struct BacklightController {
    brightness_file: PathBuf,
    max_brightness_file: PathBuf,
    max_brightness: Mutex<Option<i64>>,
    /// Serializes stop-join-spawn-store in `dim()` so overlapping requests
    /// (such as wake restore racing with an idle dim fade) cannot orphan an
    /// older fade thread writing concurrently to sysfs.
    dim_lock: Mutex<()>,
    adjust: Mutex<Option<(Arc<AtomicBool>, JoinHandle<()>)>>,
    /// The saved `screen_brightness` setting every level is scaled by.
    screen_brightness: Mutex<f64>,
    /// The last level a client asked for, re-applied when the setting changes.
    level: Mutex<f64>,
}

/// A JSON number or bool as Python arithmetic sees it.
fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

impl BacklightController {
    pub fn new(sysfs_dir: PathBuf) -> BacklightController {
        BacklightController {
            brightness_file: sysfs_dir.join("brightness"),
            max_brightness_file: sysfs_dir.join("max_brightness"),
            max_brightness: Mutex::new(None),
            dim_lock: Mutex::new(()),
            adjust: Mutex::new(None),
            screen_brightness: Mutex::new(SCREEN_BRIGHTNESS_MAX),
            level: Mutex::new(1.0),
        }
    }

    /// Load the saved `screen_brightness` without touching the panel (at
    /// startup, before any client asked for a level).
    pub fn load_screen_brightness(&self, value: f64) {
        *self.screen_brightness.lock() = clamp_screen_brightness(value);
    }

    /// A new `screen_brightness` was saved: the last level asked for goes to
    /// it at once, no fade (the Dial's brightness screen already shows the
    /// value it saves, from its previews).
    pub fn set_screen_brightness(self: &Arc<Self>, value: f64, leave_hardware_alone: bool) {
        self.load_screen_brightness(value);
        let level = *self.level.lock();
        self.dim(
            &Value::from(level),
            &Value::from("curve"),
            &Value::from(0),
            None,
            leave_hardware_alone,
        );
    }

    /// `BacklightController.dim`: a fade of `target_time` seconds at 75
    /// steps per second to `target_percent` of the user's brightness.
    /// `preview` stands in for the saved `screen_brightness` for this fade
    /// only (the Dial's brightness screen while the knob turns).
    /// `leave_hardware_alone` is `Machine.emulated` (and the faked hardware).
    pub fn dim(
        self: &Arc<Self>,
        target_percent: &Value,
        interpolation: &Value,
        target_time: &Value,
        preview: Option<f64>,
        leave_hardware_alone: bool,
    ) {
        let Some(mut target) = as_number(target_percent) else {
            tracing::warn!(
                "An error occurred: '<' not supported between instances of '{}' and 'int'",
                python_type(target_percent)
            );
            return;
        };
        target = target.clamp(0.0, 1.0);
        *self.level.lock() = target;
        let scale = preview.map_or_else(|| *self.screen_brightness.lock(), clamp_screen_brightness);
        tracing::info!(
            "Adjusting Brightness to {} (screen brightness {})",
            pyfmt::repr_f64(target),
            pyfmt::repr_f64(scale)
        );
        let target = target * perceived_to_light(scale);
        if leave_hardware_alone {
            return;
        }
        // Signal any active fade immediately before waiting on `dim_lock` so
        // an in-progress fade exits on its current step.
        if let Some((stop, _)) = self.adjust.lock().as_ref() {
            stop.store(true, Ordering::Relaxed);
        }
        let _dim = self.dim_lock.lock();
        self.stop_adjust_thread();
        let interpolation = match interpolation.as_str() {
            Some("linear") => Some(Interpolation::Linear),
            Some("curve") => Some(Interpolation::Curve),
            _ => None,
        };
        let target_time = as_number(target_time);
        let stop = Arc::new(AtomicBool::new(false));
        let controller = Arc::clone(self);
        let thread_stop = stop.clone();
        let spawned = std::thread::Builder::new()
            .name("backlight".into())
            .spawn(move || {
                if let Err(error) =
                    controller.adjust(target, interpolation, 75, target_time, &thread_stop)
                {
                    // The Python thread dies with the exception.
                    tracing::warn!("Backlight adjustment failed: {error}");
                }
            });
        match spawned {
            Ok(handle) => *self.adjust.lock() = Some((stop, handle)),
            Err(error) => tracing::warn!("An error occurred: {error}"),
        }
    }

    fn stop_adjust_thread(&self) {
        if let Some((stop, handle)) = self.adjust.lock().take() {
            stop.store(true, Ordering::Relaxed);
            let _ = handle.join();
        }
    }

    /// Wait for the running fade to end.
    #[cfg(test)]
    pub fn wait(&self) {
        if let Some((_, handle)) = self.adjust.lock().take() {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub fn is_adjusting(&self) -> bool {
        self.adjust.lock().is_some()
    }

    #[cfg(test)]
    pub fn screen_brightness(&self) -> f64 {
        *self.screen_brightness.lock()
    }

    fn current_raw_brightness(&self) -> Result<i64, String> {
        read_int(&self.brightness_file)
    }

    fn max_raw_brightness(&self) -> Result<i64, String> {
        let mut cached = self.max_brightness.lock();
        if let Some(max) = *cached {
            return Ok(max);
        }
        let max = read_int(&self.max_brightness_file)?;
        if max != 0 {
            *cached = Some(max);
        }
        Ok(max)
    }

    fn set_raw_brightness(&self, value: i64) -> Result<(), String> {
        let value = value.max(0).min(self.max_raw_brightness()?);
        std::fs::write(&self.brightness_file, value.to_string()).map_err(|e| e.to_string())
    }

    /// `adjust_brightness_thread`.
    fn adjust(
        &self,
        target_percent: f64,
        interpolation: Option<Interpolation>,
        steps_per_second: u32,
        target_time: Option<f64>,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        let current = self.current_raw_brightness()? as f64;
        let mut target = python_round(self.max_raw_brightness()? as f64 * target_percent);
        // A lit level never rounds to off: a dim screen_brightness on the idle
        // screen (0.33 of it) would otherwise turn the panel off.
        if target_percent > 0.0 {
            target = target.max(1);
        }
        let interpolation =
            interpolation.ok_or("Interpolation must be 'linear' or 'curve'".to_string())?;
        let target_time = target_time.ok_or("unsupported operand type(s) for *".to_string())?;
        // int(): truncation toward zero.
        let steps = (f64::from(steps_per_second) * target_time).trunc() as i64;
        let start = Instant::now();
        let time_per_step = Duration::from_secs_f64(1.0 / f64::from(steps_per_second));
        if interpolation == Interpolation::Linear && steps == 0 {
            return Err("division by zero".into());
        }
        for i in 0..steps.max(0) {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let value = match interpolation {
                Interpolation::Linear => {
                    current + (target as f64 - current) / steps as f64 * i as f64
                }
                Interpolation::Curve => {
                    let t = i as f64 / steps as f64;
                    current + (target as f64 - current) * (t * t)
                }
            };
            let written = Instant::now();
            self.set_raw_brightness(value.trunc() as i64)?;
            if let Some(rest) = time_per_step.checked_sub(written.elapsed()) {
                std::thread::sleep(rest);
            }
        }
        if !stop.load(Ordering::Relaxed) {
            self.set_raw_brightness(target)?;
        }
        tracing::info!(
            "screen dimmed to {}%, took {}",
            self.current_raw_brightness()?,
            pyfmt::repr_f64(start.elapsed().as_secs_f64())
        );
        Ok(())
    }
}

/// The power that maps the linear setting to light (see `perceived_to_light`).
/// Lower than the 2.2 display gamma on purpose: on the panel's 100 steps it
/// leaves more distinct levels at the dim end (1 to 25 % of the setting spans
/// 11 of them).
const PERCEPTUAL_EXPONENT: f64 = 1.6;

/// The share of the panel's light for a `screen_brightness`. The eye sees
/// light roughly logarithmically, so the linear setting maps to light on a
/// power curve, `screen_brightness ^ 1.6`: darker than linear in the middle
/// (50 % gives a third of the light), all of it at the top. Without it the top
/// half of the setting looks almost the same and the screen only gets visibly
/// darker in the last few percent. The bottom of the setting asks for less
/// than the panel's lowest step; `adjust` keeps a lit level at that step.
fn perceived_to_light(screen_brightness: f64) -> f64 {
    clamp_screen_brightness(screen_brightness).powf(PERCEPTUAL_EXPONENT)
}

fn clamp_screen_brightness(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(SCREEN_BRIGHTNESS_MIN, SCREEN_BRIGHTNESS_MAX)
    } else {
        SCREEN_BRIGHTNESS_MAX
    }
}

fn read_int(path: &std::path::Path) -> Result<i64, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    pyfmt::py_int(text.trim()).ok_or_else(|| format!("invalid literal for int(): {text:?}"))
}

fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Bool(_) => "bool",
        Value::Number(_) => "float",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The setting maps to light on the 1.6 power curve: all of it at the
    /// top, less than linear below, and every step brighter than the last.
    /// Without the curve 50% would be half the light, which looks nearly as
    /// bright as 100%. Expected values: 0.5^1.6 = 0.3299, 0.25^1.6 = 0.1088,
    /// 0.01^1.6 = 0.00063.
    #[test]
    fn perceived_to_light_is_a_power_curve() {
        assert!((perceived_to_light(SCREEN_BRIGHTNESS_MAX) - 1.0).abs() < 1e-12);
        assert!((perceived_to_light(0.5) - 0.3299).abs() < 1e-4);
        assert!((perceived_to_light(0.25) - 0.1088).abs() < 1e-4);
        assert!((perceived_to_light(SCREEN_BRIGHTNESS_MIN) - 0.00063).abs() < 1e-5);
        let steps: Vec<f64> = (1..=100)
            .map(|p| perceived_to_light(f64::from(p) / 100.0))
            .collect();
        for pair in steps.windows(2) {
            assert!(pair[1] > pair[0]);
            assert!(pair[1] <= 1.0);
        }
        for (p, light) in (1..=99).zip(&steps) {
            assert!(*light < f64::from(p) / 100.0);
        }
    }

    /// Out of range or not a number is clamped as the setting is.
    #[test]
    fn perceived_to_light_clamps_like_the_setting() {
        assert_eq!(
            perceived_to_light(0.0),
            perceived_to_light(SCREEN_BRIGHTNESS_MIN)
        );
        assert_eq!(perceived_to_light(2.0), 1.0);
        assert_eq!(perceived_to_light(f64::NAN), 1.0);
    }

    /// Protects wake brightness restoration: concurrent `dim()` calls (e.g., an
    /// idle fade to 0.03 overlapping a wake restore to 1.0) must serialize
    /// stop-join-spawn so no orphaned fade thread can overwrite the final panel
    /// brightness after the last request completes.
    #[test]
    fn concurrent_dim_calls_never_orphan_a_fade_thread() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("max_brightness"), "100").expect("max");
        std::fs::write(dir.path().join("brightness"), "50").expect("cur");
        let controller = Arc::new(BacklightController::new(dir.path().to_path_buf()));

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut threads = Vec::new();
        for idx in 0..4 {
            let c = Arc::clone(&controller);
            let b = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                b.wait();
                let target = if idx % 2 == 0 { 0.05 } else { 0.9 };
                c.dim(
                    &Value::from(target),
                    &Value::from("curve"),
                    &Value::from(0.08),
                    None,
                    false,
                );
            }));
        }
        for t in threads {
            t.join().expect("join caller");
        }

        // Issue a definitive wake restore to 100% after the concurrent burst.
        controller.dim(
            &Value::from(1.0),
            &Value::from("curve"),
            &Value::from(0.05),
            None,
            false,
        );
        controller.wait();
        // Give any hypothetically orphaned earlier fade thread time to race.
        std::thread::sleep(Duration::from_millis(100));
        let final_brightness = read_int(&dir.path().join("brightness")).expect("final");
        assert_eq!(final_brightness, 100);
    }
}
