//! `machine.py`: the ESP32 link, what the backend knows about the machine,
//! and the commands it sends.
//!
//! The Python keeps all of this in class attributes of `Machine`, written by
//! the UART thread and by request handlers at the same time. Here the state
//! sits behind one mutex that is only held while it is read or changed:
//! nothing that emits, plays a sound, saves a shot or writes to the UART runs
//! with it held. The reader thread (`reader.rs`) is the only consumer of the
//! port; writes from any thread go through the link's own lock, so the bytes
//! of one message are never interleaved with another's.

pub mod emulator;
pub mod link;
mod reader;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;

use esp::encode;
use esp::sync::{DeviceUuidEnrollment, DeviceUuidStep, TareBehaviorPlan, TareBehaviorSync};
use esp::{
    EnergyCalculator, EspInfo, EspObservability, FirmwareVersion, HeaterTimeoutInfo, MachineStatus,
    SensorData, ShotData,
};

use crate::alarms::{AlarmType, minutes_left};
use crate::app::App;
use crate::config::keys;
use crate::env::BackendMode;
use crate::images::WARNING_TRIANGLE_IMAGE;
use crate::notifications::{Notification, now_seconds, responses};
use crate::sounds::SoundEvent;

use link::{EspLink, LinkKind};

/// The ESP does not always answer the mileage read issued with its first
/// info report; it is repeated at this interval until it does.
pub const MILEAGE_RETRY_INTERVAL_SECONDS: f64 = 5.0;
/// Until the ESP answered `action,info`, it is asked again at this interval.
pub const ESP_INFO_RETRY_INTERVAL_SECONDS: f64 = 2.0;
pub const DEVICE_UUID_RETRY_DELAY: Duration = Duration::from_secs(2);
const HAWKBIT_UPDATER_RESTART_TIMEOUT: Duration = Duration::from_secs(5);
/// Seconds of stable weight while retracting before a shot counts as over.
const STABLE_TIME_THRESHOLD: f64 = 2.0;

pub use esp::encode::{ALLOWED_BACKEND_ACTIONS, ALLOWED_ESP_ACTIONS};

/// Program loaded onto the ESP32 during a specific connection/reset generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoadedProgram {
    pub generation: u64,
    pub uses_piston_position: bool,
}

/// The machine's last known state, as the rest of the backend reads it.
pub(crate) struct State {
    pub info_ready: bool,
    pub mileage: Option<i64>,
    mileage_seed: Option<i64>,
    mileage_last_request: f64,
    info_requested_at: Option<f64>,
    pub profile_ready: bool,
    old_profile_ready: bool,
    pub esp_generation: u64,
    pub loaded_program: Option<LoadedProgram>,
    pub last_data_at: Option<f64>,
    pub last_sensors_at: Option<f64>,
    pub last_active_drive_at: Option<f64>,
    /// Armed (`Some(force_stop)`) whenever a protective stop UART write fails,
    /// so retries execute on every subsequent `Sensors` frame or timeout tick
    /// independently of `MotorStressed` until a write succeeds.
    pub pending_protective_stop_force: Option<bool>,
    pub data_sensors: ShotData,
    pub sensor_sensors: Option<SensorData>,
    pub esp_info: Option<EspInfo>,
    reset_count: u32,
    pub firmware_available: Option<FirmwareVersion>,
    pub firmware_available_string: Option<String>,
    pub firmware_running: Option<FirmwareVersion>,
    start_time: f64,
    pub is_idle: bool,
    pub enable_manufacturing: bool,
    is_first_normal_boot: bool,
    stable_start_timestamp: Option<f64>,
    pub esp_restart_request: bool,
    pub observability: EspObservability,
    uuid: DeviceUuidEnrollment,
    tare: TareBehaviorSync,
    pub heater_timeout_info: Option<HeaterTimeoutInfo>,
    /// The notification the ESP's `Notify` messages update while the user
    /// has not acknowledged it (`Machine._espNotification`).
    esp_notification: Option<Notification>,
    esp_notification_shown: bool,
    // `_read_data`'s locals, kept across lines.
    old_status: String,
    time_flag: bool,
    shot_start_time: f64,
    time_passed: i64,
    profile_time: i64,
    push_to_brew: crate::shots::PushToBrewTimer,
    emulated_firmware: bool,
    previous_preheat_remaining: Option<f64>,
}

impl State {
    fn new(now_mono: f64) -> State {
        State {
            info_ready: false,
            mileage: None,
            mileage_seed: None,
            mileage_last_request: 0.0,
            info_requested_at: None,
            profile_ready: false,
            old_profile_ready: false,
            esp_generation: 0,
            loaded_program: None,
            last_data_at: None,
            last_sensors_at: None,
            last_active_drive_at: None,
            pending_protective_stop_force: None,
            data_sensors: ShotData {
                state: MachineStatus::IDLE.to_string(),
                status: Some(MachineStatus::IDLE.to_string()),
                profile: Some(MachineStatus::IDLE.to_string()),
                ..ShotData::default()
            },
            sensor_sensors: None,
            esp_info: None,
            reset_count: 0,
            firmware_available: None,
            firmware_available_string: None,
            firmware_running: None,
            start_time: now_seconds(),
            is_idle: true,
            enable_manufacturing: false,
            is_first_normal_boot: false,
            stable_start_timestamp: None,
            esp_restart_request: false,
            observability: EspObservability::new(now_mono),
            uuid: DeviceUuidEnrollment::new(),
            tare: TareBehaviorSync::new(),
            heater_timeout_info: None,
            esp_notification: None,
            esp_notification_shown: false,
            old_status: MachineStatus::IDLE.to_string(),
            time_flag: false,
            shot_start_time: 0.0,
            time_passed: 0,
            profile_time: 0,
            push_to_brew: crate::shots::PushToBrewTimer::default(),
            emulated_firmware: false,
            previous_preheat_remaining: None,
        }
    }
}

pub struct Machine {
    pub emulated: bool,
    backend: BackendMode,
    /// Serializes safety-sensitive UART command decisions, ESP generation
    /// transitions, and writes. Strict global lock order:
    /// `command_gate` -> `state` -> `safety_guard` -> `link`.
    pub(crate) command_gate: Mutex<()>,
    link: Mutex<Option<EspLink>>,
    stop_comm: AtomicBool,
    pub(crate) state: Mutex<State>,
    pub(crate) energy: Mutex<EnergyCalculator>,
    safety_guard: Mutex<esp::MotorSafetyGuard>,
    /// Bumped whenever the device UUID retry timer is cancelled, so a timer
    /// that fires late does nothing.
    uuid_timer_generation: AtomicU64,
    clock: Instant,
    /// Signalled each time a data frame from the ESP has been applied, so the
    /// status stream goes out with it instead of on a timer of its own.
    pub frames: tokio::sync::Notify,
    /// Once a test installs it, the port the writes go to instead of a link:
    /// the Python suite's `RecordingPort`.
    #[cfg(test)]
    recording_port: Mutex<Option<Vec<Vec<u8>>>>,
    /// Every `write` that would reach the port, link or not: handler tests
    /// read the bytes the ESP32 would have received (the Python suite swaps
    /// the port for a recorder).
    #[cfg(test)]
    pub(crate) uart_writes: Mutex<Vec<Vec<u8>>>,
}

impl Machine {
    pub fn new(backend: BackendMode) -> Machine {
        let clock = Instant::now();
        Machine {
            emulated: backend == BackendMode::Emulator,
            backend,
            command_gate: Mutex::new(()),
            link: Mutex::new(None),
            stop_comm: AtomicBool::new(false),
            state: Mutex::new(State::new(0.0)),
            energy: Mutex::new(EnergyCalculator::motor()),
            safety_guard: Mutex::new(esp::MotorSafetyGuard::new()),
            uuid_timer_generation: AtomicU64::new(0),
            clock,
            frames: tokio::sync::Notify::new(),
            #[cfg(test)]
            recording_port: Mutex::new(None),
            #[cfg(test)]
            uart_writes: Mutex::new(Vec::new()),
        }
    }

    /// Connect the machine to a port that records what is written to it.
    #[cfg(test)]
    pub fn record_writes(&self) {
        *self.recording_port.lock() = Some(Vec::new());
    }

    /// Every message written to the recording port, oldest first.
    #[cfg(test)]
    pub fn writes(&self) -> Vec<Vec<u8>> {
        self.recording_port.lock().clone().unwrap_or_default()
    }

    /// `Machine._pending_tare_behavior_writes`.
    #[cfg(test)]
    pub fn pending_tare_behavior_writes(&self) -> Vec<String> {
        self.state.lock().tare.pending()
    }

    /// `time.monotonic()` for the observability state machine.
    pub fn monotonic(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    /// `Machine.init(sio)`: firmware on disk, serial number, manufacturing
    /// mode, the link, the greeting, and the reader thread. `Err` is what
    /// the Python raises, which ends the process.
    pub fn init(&self, app: &Arc<App>) -> Result<(), String> {
        {
            let mut state = self.state.lock();
            state.esp_restart_request = true;
            state.observability = EspObservability::new(self.monotonic());
        }
        self.restore_motor_energy(app);
        self.refresh_available_firmware(app);

        let serial = app.config.get(keys::SYSTEM, keys::MACHINE_SERIAL_NUMBER);
        if serial.is_null() || serial.as_str() == Some("") {
            let generated = generate_random_serial();
            app.config.set_and_save(
                keys::SYSTEM,
                keys::MACHINE_SERIAL_NUMBER,
                Value::String(generated),
            );
        }
        self.validate_manufacturing(app);

        if self.link.lock().is_some() {
            tracing::warn!("Machine.init was called twice!");
            return Ok(());
        }
        let mut emulator_control = None;
        let kind = match (&app.env.hooks.esp_uart, self.backend) {
            (Some(device), _) => LinkKind::Device(device.clone()),
            (None, BackendMode::Usb) => LinkKind::Usb,
            (None, BackendMode::Emulator) => {
                let (device, control) = emulator::start(app.env.emulation_speed)?;
                emulator_control = Some(control);
                LinkKind::Emulator(device)
            }
            (None, BackendMode::Fika) => LinkKind::Fika,
        };
        let mut link = EspLink::open(kind)?;
        link.emulator = emulator_control;
        let reader_port = link.reader()?;
        *self.link.lock() = Some(link);
        self.greet();

        if !self.emulated && app.env.hooks.esp_uart.is_none() {
            match som_revision() {
                Ok(som) => tracing::info!("SOM revision: {som}"),
                Err(error) => tracing::error!("Could not read the SOM revision: {error}"),
            }
        }

        let reader_app = app.clone();
        std::thread::Builder::new()
            .name("MachineSerial".into())
            .spawn(move || reader::run(reader_app, reader_port))
            .map_err(|e| e.to_string())?;

        let alive_app = app.clone();
        std::thread::Builder::new()
            .name("FlashingEsp".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(60));
                alive_app.machine.check_machine_alive(&alive_app);
            })
            .map_err(|e| e.to_string())?;

        self.start_motor_energy_saver(app);

        if self.state.lock().is_first_normal_boot {
            self.on_first_normal_boot(app);
        }
        Ok(())
    }

    /// `motor_energy_calculator` reads its saved total at import and saves it
    /// every second.
    fn restore_motor_energy(&self, app: &App) {
        let path = app
            .env
            .paths
            .motor_energy
            .join(esp::motor::MOTOR_ENERGY_FILE_NAME);
        let Ok(saved) = std::fs::read_to_string(&path) else {
            return;
        };
        let age = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let outcome = self.energy.lock().restore(&saved, age, self.monotonic());
        tracing::debug!("motor energy restored: {outcome:?}");
    }

    fn start_motor_energy_saver(&self, app: &Arc<App>) {
        let app = app.clone();
        let _ = std::thread::Builder::new()
            .name("save motor energy".into())
            .spawn(move || {
                tracing::info!("save_data_thread started");
                let dir = app.env.paths.motor_energy.clone();
                let path = dir.join(esp::motor::MOTOR_ENERGY_FILE_NAME);
                loop {
                    let text = app.machine.energy.lock().saved_text();
                    if let Err(error) =
                        std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, text))
                    {
                        tracing::debug!("cannot save motor energy: {error}");
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
    }

    fn on_first_normal_boot(&self, app: &Arc<App>) {
        // init() runs inside the runtime; systemd is asked over D-Bus.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let app = app.clone();
            runtime.spawn(async move {
                app.ssh.set_ssh_state(false).await;
            });
        }
        app.config
            .set_and_save(keys::USER, keys::SSH_ENABLED, Value::Bool(false));
    }

    pub fn toggle_manufacturing_mode(&self, app: &App, enabled: bool) {
        self.state.lock().enable_manufacturing = enabled;
        if enabled {
            tracing::info!("Sentry disabled: In Manufacturing mode");
        } else {
            tracing::info!("Sentry enabled: Manufacturing mode disabled");
        }
        app.reporting.set_paused(enabled);
        app.config.set_and_save(
            keys::MANUFACTURING,
            keys::LAST_BOOT_MODE,
            Value::String(if enabled { "manufacturing" } else { "normal" }.into()),
        );
    }

    /// `validate_manufacturing`: a machine without a real serial number is
    /// in manufacturing mode.
    fn validate_manufacturing(&self, app: &App) {
        if app
            .config
            .get_bool(keys::MANUFACTURING, keys::FORCE_MANUFACTURING_ENABLED)
        {
            self.toggle_manufacturing_mode(app, true);
            return;
        }
        let mut serial = app.config.get(keys::SYSTEM, keys::MACHINE_SERIAL_NUMBER);
        // Some older machines stored the serial as a number.
        if let Value::Number(n) = &serial {
            serial = Value::String(n.to_string());
            app.config
                .set_and_save(keys::SYSTEM, keys::MACHINE_SERIAL_NUMBER, serial.clone());
        }
        if let Some(serial) = serial.as_str()
            && !serial.is_empty()
            && serial != "NOT_ASSIGNED"
            && !serial.starts_with("999")
        {
            let last_mode = app
                .config
                .get_str(keys::MANUFACTURING, keys::LAST_BOOT_MODE);
            self.state.lock().is_first_normal_boot = last_mode.as_deref() == Some("manufacturing");
            return;
        }
        self.toggle_manufacturing_mode(app, true);
    }

    pub fn enable_manufacturing(&self) -> bool {
        self.state.lock().enable_manufacturing
    }

    /// `check_machine_alive`, a minute after start.
    pub fn check_machine_alive(&self, app: &App) {
        if self.state.lock().info_ready {
            tracing::info!("The ESP is alive");
        } else if app
            .config
            .get_bool(keys::USER, keys::DISALLOW_FIRMWARE_FLASHING)
        {
            tracing::warn!("The ESP never send an info, but user requested no updates!");
        } else {
            tracing::warn!("The ESP never send an info, flashing latest firmware to be sure");
            self.start_update(app);
        }
    }

    /// `refreshAvailableFirmware`.
    pub fn refresh_available_firmware(&self, app: &App) -> Option<FirmwareVersion> {
        let text = crate::esp_tool::firmware_version(&app.env.paths.firmware);
        let parsed = esp::parse_version_string(text.as_deref());
        tracing::info!(
            "Backend available firmware version: {}",
            parsed
                .as_ref()
                .map(|v| v.python_repr())
                .unwrap_or_else(|| "None".into())
        );
        let mut state = self.state.lock();
        state.firmware_available_string = text;
        state.firmware_available = parsed.clone();
        parsed
    }

    /// `_greet`: drop what the port buffered before it was opened, end any
    /// partial message the ESP holds, ask for its info.
    fn greet(&self) {
        if let Some(link) = self.link.lock().as_mut() {
            link.reset_input_buffer();
        }
        let [terminator, _info] = encode::greeting();
        self.write(&terminator);
        self.action_unchecked("info");
        self.state.lock().info_requested_at = Some(self.monotonic());
    }

    /// `Machine.write`: dropped while the ESP is being flashed.
    pub fn write(&self, bytes: &[u8]) {
        let _ = self.write_checked(bytes);
    }

    /// Like [`Machine::write`], returning `true` only when the bytes were
    /// actually accepted for transmission (not dropped due to `stop_comm`,
    /// missing link, or a serial write error).
    pub(crate) fn write_checked(&self, bytes: &[u8]) -> bool {
        if self.stop_comm.load(Ordering::Relaxed) {
            return false;
        }
        #[cfg(test)]
        {
            self.uart_writes.lock().push(bytes.to_vec());
            if let Some(writes) = self.recording_port.lock().as_mut() {
                writes.push(bytes.to_vec());
                return true;
            }
            if self.link.lock().is_none() {
                return true;
            }
        }
        let mut link_guard = self.link.lock();
        let Some(link) = link_guard.as_mut() else {
            tracing::warn!("Writing to the ESP32 failed: no link");
            return false;
        };
        if let Err(error) = link.write_all(bytes) {
            tracing::warn!("Writing to the ESP32 failed: {error}");
            return false;
        }
        true
    }

    fn connected(&self) -> bool {
        let linked = self.link.lock().is_some();
        #[cfg(test)]
        let linked = linked || self.recording_port.lock().is_some();
        !self.stop_comm.load(Ordering::Relaxed) && linked
    }

    fn action_unchecked(&self, action: &str) {
        tracing::info!("sending action,{action}");
        self.write(&encode::action(action));
    }

    /// `Machine.action`: refused while the motor rests or an active over-pressure
    /// interlock is latched; `start` verifies a compatible loaded program for the
    /// current ESP generation (reloading `last_profile` when needed).
    pub fn action(&self, app: &App, action: &str) -> bool {
        let alarm = app.alarms.end_time(AlarmType::MotorStressed);
        if matches!(action, "purge" | "start")
            && let Some(end) = alarm
        {
            let warning =
                format!("refusing action {action}, there is an alarm up (motor_stressed)");
            tracing::warn!("{warning}");
            app.reporting
                .capture_message(&warning, sentry::Level::Warning);
            app.alarms
                .notify(
                    &format!(
                        "Brewing has been disabled because of a recent high strain on the motor, let it rest for {} more minutes",
                        minutes_left(end)
                    ),
                    WARNING_TRIANGLE_IMAGE,
                );
            return false;
        }
        if matches!(action, "purge" | "start") && self.safety_guard.lock().is_over_pressure_active()
        {
            tracing::warn!("refusing action {action}, over-pressure interlock is active");
            app.alarms.notify(
                "Brewing is blocked until chamber pressure drops safely below 12 bar.",
                WARNING_TRIANGLE_IMAGE,
            );
            return false;
        }
        tracing::info!("sending action,{action}");
        if action == "start" {
            let needs_load = {
                let state = self.state.lock();
                !state.profile_ready
                    || state
                        .loaded_program
                        .is_none_or(|lp| lp.generation != state.esp_generation)
            };
            if needs_load {
                tracing::warn!(
                    "No valid profile loaded for current ESP generation, sending last loaded profile to esp32"
                );
                let Some(last) = app.profiles.last_profile() else {
                    tracing::error!("No known last profile which could be sent to the esp32");
                    return false;
                };
                let profile = last.get("profile").cloned().unwrap_or(Value::Null);
                match app.profiles.send_profile_to_esp32(app, profile) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tracing::warn!("Refusing start: sending last profile was blocked");
                        return false;
                    }
                    Err(error) => {
                        tracing::warn!(
                            "Refusing start because last profile could not be prepared: {error}"
                        );
                        return false;
                    }
                }
            }

            // Atomically verify generation, firmware compatibility, and safety
            // interlocks together with the UART `action,start` write under
            // `command_gate` so no concurrent reset, upload, or interlock can
            // interleave between verification and transmission.
            let mut incompatibility_msg: Option<String> = None;
            let sent = {
                let _gate = self.command_gate.lock();
                let (loaded_ok, uses_displacement, fw_running, fw_label) = {
                    let state = self.state.lock();
                    let loaded = match state.loaded_program {
                        Some(lp)
                            if state.profile_ready && lp.generation == state.esp_generation =>
                        {
                            (true, lp.uses_piston_position)
                        }
                        _ => (false, false),
                    };
                    let fw = state.firmware_running.clone().or_else(|| {
                        state
                            .esp_info
                            .as_ref()
                            .and_then(|info| esp::parse_version_string(Some(&info.firmware_v)))
                    });
                    let label = firmware_label_from_state(&state);
                    (loaded.0, loaded.1, fw, label)
                };
                if !loaded_ok {
                    tracing::warn!("Refusing start: loaded program invalidated before start");
                    false
                } else if uses_displacement
                    && !esp::supports_piston_position_dynamics(fw_running.as_ref())
                {
                    let message = format!(
                        "Displacement-based profiles require EspressoFirmware >= {} (running {fw_label}). Update firmware before starting this profile.",
                        esp::MIN_PISTON_POSITION_FIRMWARE
                    );
                    tracing::warn!("{message}");
                    {
                        let mut state = self.state.lock();
                        state.loaded_program = None;
                        state.profile_ready = false;
                    }
                    incompatibility_msg = Some(message);
                    false
                } else if app.alarms.end_time(AlarmType::MotorStressed).is_some()
                    || self.safety_guard.lock().is_over_pressure_active()
                {
                    tracing::warn!("Refusing start: safety interlock triggered before start");
                    false
                } else {
                    self.write_checked(&encode::action("start"))
                }
            };
            if let Some(message) = incompatibility_msg {
                app.alarms.notify(&message, WARNING_TRIANGLE_IMAGE);
            }
            return sent;
        }
        let _gate = self.command_gate.lock();
        if action == "purge"
            && (app.alarms.end_time(AlarmType::MotorStressed).is_some()
                || self.safety_guard.lock().is_over_pressure_active())
        {
            tracing::warn!("Refusing purge: safety interlock triggered before purge");
            return false;
        }
        if action == "home" || action == "purge" {
            self.state.lock().profile_ready = true;
        }
        self.write_checked(&encode::action(action))
    }

    /// Single-command protective halt for hardware safety faults (`OverPressure`,
    /// `OverTemperature`, `Stalled`, `TelemetryLoss`), avoiding duplicate `home`
    /// commands while stopping active motion cleanly.
    ///
    /// When `force_stop` is `true` (e.g. motor telemetry shows active drive or
    /// telemetry went silent during drive), never trust a stale cached `idle`
    /// status—always issue `action,stop`.
    fn protective_stop(&self, app: &App, force_stop: bool) {
        let issued = {
            let _gate = self.command_gate.lock();
            let (status, state, has_pending) = {
                let s = self.state.lock();
                (
                    s.data_sensors.status.clone().unwrap_or_default(),
                    s.data_sensors.state.clone(),
                    s.pending_protective_stop_force.is_some(),
                )
            };
            if status == MachineStatus::IDLE && !force_stop && !has_pending {
                false
            } else {
                tracing::error!(
                    "Issuing protective stop from state={state:?} status={status:?} force_stop={force_stop}"
                );
                let non_extraction_stage = [
                    "heating",
                    "Pour water and click to continue",
                    "click to start",
                    "purge",
                    "closing valve",
                    MachineStatus::IDLE,
                ];
                let cmd = if state == "brewing" && !non_extraction_stage.contains(&status.as_str())
                {
                    "home"
                } else {
                    "stop"
                };
                tracing::info!("sending action,{cmd}");
                let written = self.write_checked(&encode::action(cmd));
                let mut s = self.state.lock();
                if written {
                    s.last_active_drive_at = None;
                    s.pending_protective_stop_force = None;
                    if cmd == "home" {
                        s.profile_ready = true;
                    }
                } else {
                    let combined = s.pending_protective_stop_force.unwrap_or(false) || force_stop;
                    s.pending_protective_stop_force = Some(combined);
                    tracing::error!(
                        "Protective stop action,{cmd} write failed; keeping protective stop retry armed"
                    );
                }
                written
            }
        };
        if issued {
            app.sounds.play_event(SoundEvent::Abort);
        }
    }

    /// `end_profile`: stop a running shot the way the stage allows.
    pub fn end_profile(&self, app: &App) {
        let (status, state) = {
            let s = self.state.lock();
            (
                s.data_sensors.status.clone().unwrap_or_default(),
                s.data_sensors.state.clone(),
            )
        };
        if status == "idle" {
            return;
        }
        tracing::info!("Ending profile due to user request");
        let user_stage = [
            "heating",
            "Pour water and click to continue",
            "click to start",
            "purge",
        ];
        if state == "brewing" && !user_stage.contains(&status.as_str()) {
            self.action(app, "home");
        } else {
            self.action(app, "stop");
        }
        app.sounds.play_event(SoundEvent::Abort);
    }

    /// Invalidate firmware identity, loaded-program authorization, and transient
    /// session debounce timers whenever the ESP32 resets, boots, or starts
    /// flashing. Preserves any active physical over-pressure interlock until
    /// fresh telemetry confirms pressure <= `OVER_PRESSURE_RESET_BAR`.
    pub(crate) fn invalidate_esp_session(&self) {
        let _gate = self.command_gate.lock();
        {
            let mut state = self.state.lock();
            state.esp_generation = state.esp_generation.wrapping_add(1);
            state.esp_info = None;
            state.firmware_running = None;
            state.loaded_program = None;
            state.last_data_at = None;
            state.last_sensors_at = None;
            state.last_active_drive_at = None;
            state.pending_protective_stop_force = None;
            state.info_ready = false;
            state.profile_ready = false;
        }
        self.safety_guard.lock().reset_session();
    }

    /// `Machine.reset`.
    pub fn reset(&self) {
        let _gate = self.command_gate.lock();
        {
            let mut state = self.state.lock();
            state.esp_restart_request = true;
            let now = self.monotonic();
            state.observability.begin_expected_reset(now);
            state.esp_generation = state.esp_generation.wrapping_add(1);
            state.esp_info = None;
            state.firmware_running = None;
            state.loaded_program = None;
            state.last_data_at = None;
            state.last_sensors_at = None;
            state.last_active_drive_at = None;
            state.info_ready = false;
            state.profile_ready = false;
            state.start_time = now_seconds();
        }
        self.safety_guard.lock().reset_session();
        if let Some(link) = self.link.lock().as_mut() {
            link.reset(false);
        }
    }

    /// `send_json_with_hash`: stream a profile with the hash the firmware
    /// checks it against, then mark it loaded for the debug shot.
    ///
    /// Serialized under `command_gate` so concurrent uploads, resets, or start
    /// commands cannot reorder publication relative to UART transmission.
    /// Enforces displacement safety validation and firmware compatibility at
    /// this final UART transmission boundary.
    pub fn send_json_with_hash(&self, app: &App, profile: &Value) -> bool {
        let uses_displacement = profile::uses_piston_position_dynamics(profile);
        if uses_displacement && let Err(err) = profile::validate_displacement_stages(profile) {
            tracing::error!("Blocked unsafe piston_position profile at UART boundary: {err}");
            return false;
        }
        let upload = encode::send_json_with_hash(profile);
        let published = {
            let _gate = self.command_gate.lock();
            let (generation, fw_running, fw_label) = {
                let state = self.state.lock();
                let fw = state.firmware_running.clone().or_else(|| {
                    state
                        .esp_info
                        .as_ref()
                        .and_then(|info| esp::parse_version_string(Some(&info.firmware_v)))
                });
                (state.esp_generation, fw, firmware_label_from_state(&state))
            };
            if uses_displacement && !esp::supports_piston_position_dynamics(fw_running.as_ref()) {
                tracing::error!(
                    "Blocked piston_position profile at UART boundary: firmware {fw_label} < {}",
                    esp::MIN_PISTON_POSITION_FIRMWARE
                );
                false
            } else {
                tracing::debug!("streaming JSON to the machine");
                tracing::info!("JSON Hash: {}", upload.md5_hex);
                let started = Instant::now();
                if !self.write_checked(&upload.bytes) {
                    let mut state = self.state.lock();
                    state.profile_ready = false;
                    state.loaded_program = None;
                    false
                } else {
                    let ms = started.elapsed().as_secs_f64() * 1000.0;
                    if ms > 10.0 {
                        tracing::info!("Streaming profile to ESP32 took {} ms", ms as u64);
                    } else {
                        tracing::info!(
                            "Streaming profile to ESP32 took {} ns",
                            (ms * 1000.0) as u64
                        );
                    }
                    let mut state = self.state.lock();
                    if state.esp_generation != generation {
                        state.profile_ready = false;
                        state.loaded_program = None;
                        false
                    } else {
                        state.profile_ready = true;
                        state.loaded_program = Some(LoadedProgram {
                            generation,
                            uses_piston_position: uses_displacement,
                        });
                        true
                    }
                }
            }
        };
        if !published {
            return false;
        }
        // Python spins until the reader thread opened the debug shot; here the
        // debug shot keeps the program until it starts.
        app.debug_shots.set_node_json(profile.clone());
        true
    }

    /// `startScaleMasterCalibration`.
    pub fn start_scale_master_calibration(&self, app: &App) {
        self.action(app, "scale_master_calibration");
    }

    /// The scale calibration command with the current weight.
    pub fn calibrate(&self) {
        let weight = self.state.lock().data_sensors.weight;
        self.write(&encode::calibration(&weight));
    }

    /// `HeaterActuator.set_timeout`.
    pub fn set_heater_timeout(&self, minutes: i64) -> Result<(), String> {
        let bytes = encode::heater_timeout(minutes)
            .map_err(|_| "Timeout must be between 0 and 60 minutes".to_string())?;
        tracing::info!("Setting heater timeout on ESP32: {minutes} minutes");
        self.write(&bytes);
        Ok(())
    }

    /// `startUpdate`: flash the firmware in `UPDATE_PATH`; the error text
    /// when it failed.
    pub fn start_update(&self, app: &App) -> Option<String> {
        let (available, previous) = {
            let s = self.state.lock();
            (
                s.firmware_available_string.clone(),
                s.esp_info.as_ref().map(|i| i.firmware_v.clone()),
            )
        };
        let now = self.monotonic();
        let diagnostics = self.state.lock().observability.begin_update(
            available.as_deref(),
            previous.as_deref(),
            now,
        );
        self.report_esp_diagnostics(app, diagnostics);
        self.stop_comm.store(true, Ordering::Relaxed);
        {
            let _gate = self.command_gate.lock();
            {
                let mut state = self.state.lock();
                state.esp_restart_request = true;
                state.esp_generation = state.esp_generation.wrapping_add(1);
                state.esp_info = None;
                state.firmware_running = None;
                state.loaded_program = None;
                state.last_data_at = None;
                state.last_sensors_at = None;
                state.last_active_drive_at = None;
                state.info_ready = false;
                state.profile_ready = false;
            }
            self.safety_guard.lock().reset_session();
        }

        let result = {
            let mut link = self.link.lock();
            match link.as_mut() {
                None => Err("Cannot update firmare!".to_string()),
                Some(link) => flash(app, link),
            }
        };
        let error = match result {
            Ok(()) => {
                self.state
                    .lock()
                    .observability
                    .finish_flashing(self.monotonic());
                None
            }
            Err(error) => {
                let diagnostic = self.state.lock().observability.fail_flashing(
                    &error,
                    "flash",
                    self.monotonic(),
                );
                self.report_esp_diagnostics(app, vec![diagnostic]);
                Some(error)
            }
        };
        self.stop_comm.store(false, Ordering::Relaxed);
        {
            let mut state = self.state.lock();
            state.esp_restart_request = state.observability.phase.value() != "normal";
        }
        if let Some(error) = &error {
            app.notifications.add(Notification::with_responses(
                format!(
                    "Realtime core upgrade failed: {error}. The machine will ensure a good state on next start. If you encounter any errors please reach out to product support!"
                ),
                &[responses::OK],
            ));
        }
        error
    }

    /// `_report_esp_diagnostics`: log, send to the ESP's Sentry project,
    /// raise the matching alarm.
    pub(crate) fn report_esp_diagnostics(&self, app: &App, diagnostics: Vec<esp::EspDiagnostic>) {
        for diagnostic in diagnostics {
            let tags: Vec<(String, String)> = diagnostic
                .tags
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            tracing::warn!("{}: tags={}", diagnostic.title, python_dict_repr(&tags));
            let previous = self.state.lock().observability.previous_firmware.clone();
            let firmware = diagnostic.firmware_version(previous.as_deref());
            let context = Value::Object(diagnostic.context.clone());
            app.reporting.capture_esp_event(
                &diagnostic.title,
                crate::sentry_reporting::level_from_name(&diagnostic.level),
                Some(diagnostic.fingerprint.clone()),
                &tags,
                (!diagnostic.context.is_empty()).then_some(("esp-diagnostic", &context)),
                firmware.as_deref(),
            );
            let (alarm, force) = match diagnostic.alarm() {
                Some(esp::DiagnosticAlarm::EspRestart) => (AlarmType::EspRestart, false),
                Some(esp::DiagnosticAlarm::EspDisconnected) => (AlarmType::EspDisconnected, true),
                None => continue,
            };
            if app.alarms.end_time(alarm).is_none() {
                app.alarms.set(alarm, None, force, true);
            }
        }
    }

    /// `_handleMileageRequest`: seed the ESP's counter, once, with the shot
    /// count the history holds.
    fn handle_mileage_request(&self, app: &App) {
        let seed = self.state.lock().mileage_seed;
        let seed = match seed {
            Some(seed) => seed,
            None => match app.history.statistics() {
                Ok(stats) => {
                    let seed = stats
                        .get("totalSavedShots")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    self.state.lock().mileage_seed = Some(seed);
                    seed
                }
                Err(error) => {
                    tracing::error!("Could not compute mileage seed: {error}");
                    return;
                }
            },
        };
        if !self.connected() {
            tracing::warn!("Cannot seed mileage because the serial connection is not ready");
            return;
        }
        self.write(&encode::mileage_seed_write(seed));
        tracing::info!("Seeding ESP mileage counter with {seed} shots");
    }

    /// `requestMileage`.
    pub fn request_mileage(&self) {
        if !self.connected() {
            return;
        }
        self.write(&encode::mileage_read());
        self.state.lock().mileage_last_request = now_seconds();
    }

    /// `_handleNvsResponse`.
    fn handle_nvs_response(&self, key: &str, value: &str) {
        match esp::sync::classify_nvs_response(key, value) {
            esp::sync::NvsReply::Ignored => {}
            esp::sync::NvsReply::MileageWriteRejected(status) => {
                tracing::warn!("ESP rejected the mileage write: {status}")
            }
            esp::sync::NvsReply::MileageWriteAccepted => {
                tracing::info!("ESP accepted the mileage seed");
                self.request_mileage();
            }
            esp::sync::NvsReply::Mileage(mileage) => {
                self.state.lock().mileage = Some(mileage);
                tracing::info!("ESP reported mileage: {mileage}");
            }
            esp::sync::NvsReply::MileageUnparseable(text) => {
                tracing::warn!("Unparseable mileage from ESP: {text}")
            }
        }
    }

    /// `setSerial`.
    pub fn set_serial(
        &self,
        app: &App,
        color: &str,
        serial: &str,
        batch_number: &str,
        build_date: &str,
    ) {
        for bytes in encode::serial_writes(color, serial, batch_number, build_date) {
            self.write(&bytes);
        }
        app.notifications.add(Notification::with_responses(
            format!(
                "\nSerial number: {serial}\n\nBatch number: {batch_number}\n\nColor: {color}\n\nBuild Date: {build_date}\n            "
            ),
            &[responses::OK],
        ));
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_SERIAL_NUMBER,
            Value::String(serial.into()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_COLOR,
            Value::String(color.into()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_BATCH_NUMBER,
            Value::String(batch_number.into()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_BUILD_DATE,
            Value::String(build_date.into()),
        );
        app.config.save();
    }

    /// `syncDeviceUUID`, on every ESPInfo.
    pub(crate) fn sync_device_uuid(&self, app: &Arc<App>, uuid: &str, supported: bool) {
        let steps = self.state.lock().uuid.sync(uuid, supported, || {
            crate::device_identity::generate_device_uuid()
        });
        self.run_uuid_steps(app, steps);
    }

    /// `Machine.pending_device_uuid_assignment`.
    #[cfg(test)]
    pub(crate) fn pending_device_uuid(&self) -> Option<String> {
        self.state.lock().uuid.pending.clone()
    }

    fn handle_device_uuid_response(&self, app: &Arc<App>, response: &str) {
        let steps = self.state.lock().uuid.handle_response(response);
        self.run_uuid_steps(app, steps);
    }

    fn reset_device_uuid_enrollment(&self) {
        let steps = self.state.lock().uuid.reset();
        for step in steps {
            if step == DeviceUuidStep::CancelRetry {
                self.uuid_timer_generation.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn run_uuid_steps(&self, app: &Arc<App>, steps: Vec<DeviceUuidStep>) {
        for step in steps {
            match step {
                DeviceUuidStep::CancelRetry => {
                    self.uuid_timer_generation.fetch_add(1, Ordering::Relaxed);
                }
                DeviceUuidStep::Write(bytes) => self.write(&bytes),
                DeviceUuidStep::ScheduleRetry => {
                    let generation = self.uuid_timer_generation.load(Ordering::Relaxed);
                    let app = app.clone();
                    let _ = std::thread::Builder::new()
                        .name("DeviceUUIDRetry".into())
                        .spawn(move || {
                            std::thread::sleep(DEVICE_UUID_RETRY_DELAY);
                            let machine = &app.machine;
                            if machine.uuid_timer_generation.load(Ordering::Relaxed) == generation {
                                let steps = machine.state.lock().uuid.retry_fired();
                                machine.run_uuid_steps(&app, steps);
                            }
                        });
                }
                DeviceUuidStep::UpdateCache(uuid) => {
                    match crate::device_identity::update_device_uuid_cache(
                        &app.env.paths.device_uuid_cache,
                        &uuid,
                    ) {
                        Err(error) => {
                            tracing::error!("Failed to update OTA device UUID cache: {error}")
                        }
                        Ok(false) => {}
                        Ok(true) => {
                            tracing::info!("Updated OTA device UUID cache from ESP32");
                            if !self.emulated {
                                let host = app.host.clone();
                                let _ = std::thread::Builder::new()
                                    .name("HawkbitRestart".into())
                                    .spawn(move || restart_hawkbit_updater(&host));
                            }
                        }
                    }
                }
                DeviceUuidStep::Log(log) => {
                    let text = device_uuid_log_text(&log);
                    match log.level() {
                        "info" => tracing::info!("{text}"),
                        "warning" => tracing::warn!("{text}"),
                        _ => tracing::error!("{text}"),
                    }
                }
            }
        }
    }

    /// `setPartialRetraction`.
    pub fn set_partial_retraction(&self, value: f64) {
        let esp_value = self
            .state
            .lock()
            .esp_info
            .as_ref()
            .map(|i| i.partial_retraction);
        if esp::sync::partial_retraction_in_sync(esp_value, value) {
            return;
        }
        if !self.connected() {
            tracing::warn!(
                "Cannot sync partial_retraction to ESP32 because serial connection is not ready"
            );
            return;
        }
        self.write(&encode::partial_retraction_write(value));
        tracing::info!("Synced partial_retraction to ESP32: requested={value:.2}");
        if let Some(info) = self.state.lock().esp_info.as_mut() {
            info.partial_retraction = value;
        }
    }

    /// `setAutoPurgeAfterShot`.
    pub fn set_auto_purge_after_shot(&self, value: bool) {
        let esp_value = self
            .state
            .lock()
            .esp_info
            .as_ref()
            .map(|i| i.auto_purge_after_shot);
        if esp::sync::auto_purge_in_sync(esp_value, value) {
            return;
        }
        if !self.connected() {
            tracing::warn!(
                "Cannot sync auto_purge_after_shot to ESP32 because serial connection is not ready"
            );
            return;
        }
        self.write(&encode::auto_purge_write(value));
        tracing::info!(
            "Synced auto_purge_after_shot to ESP32: requested={}",
            if value { "True" } else { "False" }
        );
        if let Some(info) = self.state.lock().esp_info.as_mut() {
            info.auto_purge_after_shot = value;
        }
    }

    /// `setTareBehavior`.
    pub fn set_tare_behavior(&self, value: &str) {
        let connected = self.connected();
        let plan = {
            let mut state = self.state.lock();
            let current = state
                .esp_info
                .as_ref()
                .and_then(|i| i.tare_behavior.clone());
            state.tare.plan(current.as_deref(), value, connected)
        };
        match plan {
            TareBehaviorPlan::Deferred => {
                tracing::info!("Deferring tare_behavior sync until supported firmware is connected")
            }
            TareBehaviorPlan::InSync | TareBehaviorPlan::AlreadyPending => {}
            TareBehaviorPlan::NotConnected => {
                tracing::warn!(
                    "Cannot sync tare_behavior to ESP32 because serial connection is not ready"
                )
            }
            TareBehaviorPlan::Write(bytes) => {
                self.write(&bytes);
                tracing::info!("Synced tare_behavior to ESP32: requested={value}");
            }
        }
    }

    fn handle_tare_behavior_response(&self, status: &str) {
        let response = self.state.lock().tare.on_response(status);
        match response {
            esp::sync::TareBehaviorResponse::NoPendingWrite => {
                tracing::warn!("Received tare_behavior NVS response without a pending write")
            }
            esp::sync::TareBehaviorResponse::Rejected { requested, status } => tracing::error!(
                "ESP32 rejected tare_behavior NVS write: requested={requested}, status={status}"
            ),
            esp::sync::TareBehaviorResponse::Confirmed(value) => {
                if let Some(info) = self.state.lock().esp_info.as_mut() {
                    info.tare_behavior = Some(value.clone());
                }
                tracing::info!("ESP32 confirmed tare_behavior NVS write: {value}");
            }
        }
    }

    /// `stopMotorIfHot`: too much energy through the motor in the last ten
    /// minutes—or a sustained stall, over-temperature, or over-pressure detected
    /// by `MotorSafetyGuard`—stops the shot and protects the piston/motor.
    fn stop_motor_if_hot(
        &self,
        app: &App,
        shot: &ShotData,
        sensors: &SensorData,
        motor_telemetry_corrupt: bool,
    ) {
        self.evaluate_motor_safety_at_with_integrity(
            app,
            shot,
            sensors,
            self.monotonic(),
            motor_telemetry_corrupt,
        );
    }

    /// Independent supervision called on the 500 ms reader loop tick so a
    /// complete loss of `Sensors` frames during active forward drive cannot
    /// disable runtime protection.
    pub(crate) fn check_active_drive_telemetry_timeout(&self, app: &App, now: f64) {
        let (pending_force, silent_s) = {
            let state = self.state.lock();
            let silent = match (state.last_active_drive_at, state.last_sensors_at) {
                (Some(_), Some(last_sensors))
                    if now >= last_sensors
                        && (now - last_sensors) >= esp::TELEMETRY_LOSS_TRIP_SECONDS =>
                {
                    Some(now - last_sensors)
                }
                _ => None,
            };
            (state.pending_protective_stop_force, silent)
        };
        if let Some(silent_s) = silent_s {
            tracing::error!(
                "Motor telemetry silent for {silent_s:.1} s during active drive; issuing protective stop"
            );
            if app.alarms.end_time(AlarmType::MotorStressed).is_none() {
                app.alarms.notify(
                    "Brewing stopped because motor telemetry went silent during active drive.",
                    WARNING_TRIANGLE_IMAGE,
                );
                app.alarms.set(
                    AlarmType::MotorStressed,
                    Some(now_seconds() + 600.0),
                    true,
                    false,
                );
            }
            self.safety_guard.lock().reset_motor_timers();
            self.protective_stop(app, true);
        } else if let Some(force) = pending_force {
            self.protective_stop(app, force);
        }
    }

    #[cfg(test)]
    fn evaluate_motor_safety_at(&self, app: &App, shot: &ShotData, sensors: &SensorData, now: f64) {
        self.evaluate_motor_safety_at_with_integrity(app, shot, sensors, now, false);
    }

    fn evaluate_motor_safety_at_with_integrity(
        &self,
        app: &App,
        shot: &ShotData,
        sensors: &SensorData,
        now: f64,
        motor_telemetry_corrupt: bool,
    ) {
        let energy = self.energy.lock().calculate_motor_energy(
            &sensors.motor_power,
            &sensors.motor_current,
            Some((&shot.flow, &shot.pressure)),
            now,
        );
        let energy_tripped = energy.is_ok_and(esp::motor::exceeds_max_energy);

        let raw_power = sensors.motor_power.as_f64().unwrap_or(f64::NAN);
        let raw_current = sensors.motor_current.as_f64().unwrap_or(f64::NAN);
        let raw_driving = raw_power.is_finite()
            && raw_power >= esp::EXTENDED_STALL_MIN_POWER_PCT
            && raw_current.is_finite()
            && raw_current.abs() >= esp::EXTENDED_STALL_MIN_CURRENT_A;

        // Serialize interlock observation under `command_gate` (strict lock
        // order: `command_gate -> state -> safety_guard`) so an over-pressure
        // latch transition cannot race between `action("start"/"purge")`
        // interlock verification and UART transmission.
        let (actively_driving, guard) = {
            let _gate = self.command_gate.lock();
            let (actively_driving, pressure_unavailable) = {
                let mut state = self.state.lock();
                let was_active = state.last_active_drive_at.is_some()
                    || shot.is_extracting
                    || state.data_sensors.status.as_deref() != Some(MachineStatus::IDLE);
                // If raw UART motor fields contained `NaN`/`Inf` (clamped to `0.0`
                // by `safe_float` for Socket.IO parity), preserve active-drive
                // supervision while the machine is active instead of letting `0.0`
                // disable telemetry-loss detection.
                let driving = raw_driving || (motor_telemetry_corrupt && was_active);
                state.last_sensors_at = Some(now);
                state.last_active_drive_at = driving.then_some(now);
                let stale = match state.last_data_at {
                    None => true,
                    Some(at) => now < at || (now - at) > esp::MAX_TELEMETRY_STALE_SECONDS,
                };
                (driving, stale)
            };
            let pressure = if pressure_unavailable {
                f64::NAN
            } else {
                shot.pressure.as_f64().unwrap_or(f64::NAN)
            };
            let (motor_power, motor_current, motor_speed) = if motor_telemetry_corrupt {
                let pwr = if actively_driving {
                    esp::EXTENDED_STALL_MIN_POWER_PCT
                } else {
                    raw_power
                };
                let cur = if actively_driving {
                    esp::EXTENDED_STALL_MIN_CURRENT_A
                } else {
                    raw_current
                };
                (pwr, cur, f64::NAN)
            } else {
                (
                    raw_power,
                    raw_current,
                    sensors.motor_speed.as_f64().unwrap_or(f64::NAN),
                )
            };
            let status = self.safety_guard.lock().observe(
                esp::MotorSafetySample {
                    is_extracting: shot.is_extracting,
                    motor_speed,
                    motor_power,
                    motor_current,
                    motor_temp: sensors.motor_temp.as_f64().unwrap_or(f64::NAN),
                    motor_thermistor: sensors.motor_thermistor.as_f64().unwrap_or(f64::NAN),
                    pressure,
                },
                now,
            );
            (actively_driving, status)
        };

        let mut aborted_shot = false;

        // 0. Retry any previously failed protective-stop UART write immediately
        //    on incoming sensor traffic, independently of `MotorStressed`
        //    notification suppression, until a write actually succeeds.
        //    Copy out of `state` before entering the `if let` so the mutex guard
        //    is dropped before `protective_stop` acquires `command_gate -> state`.
        let pending_force = self.state.lock().pending_protective_stop_force;
        if let Some(force) = pending_force {
            self.protective_stop(app, force);
            aborted_shot = self.state.lock().pending_protective_stop_force.is_none();
        }

        // 1. Over-pressure: persistent interlock (`is_over_pressure_active`) blocks
        //    `start`/`purge`, one-shot notification informs the user, and bounded
        //    2 s retries ensure protective stop executes if still active.
        if guard.over_pressure_notify {
            app.alarms.notify(
                "Brewing stopped because pressure exceeded the safe 13 bar limit.",
                WARNING_TRIANGLE_IMAGE,
            );
        }
        if let Some(pressure_bar) = guard.over_pressure_abort {
            tracing::error!("MotorSafetyGuard over-pressure abort at {pressure_bar:.2} bar");
            let idle =
                self.state.lock().data_sensors.status.as_deref() == Some(MachineStatus::IDLE);
            if !idle || actively_driving {
                self.protective_stop(app, actively_driving);
                aborted_shot = true;
            }
        }

        // 2. Active-drive telemetry loss: missing/stale pressure or motor speed
        //    during active forward drive halts safely (never trusting stale `idle`).
        if let Some(loss_s) = guard.telemetry_loss_seconds
            && app.alarms.end_time(AlarmType::MotorStressed).is_none()
        {
            tracing::error!(
                "MotorSafetyGuard active-drive telemetry loss for {loss_s:.1} s; stopping shot"
            );
            app.alarms.notify(
                "Brewing stopped because pressure or motor telemetry was lost during active drive.",
                WARNING_TRIANGLE_IMAGE,
            );
            app.alarms.set(
                AlarmType::MotorStressed,
                Some(now_seconds() + 600.0),
                true,
                false,
            );
            self.safety_guard.lock().reset_motor_timers();
            if !aborted_shot {
                self.protective_stop(app, true);
                aborted_shot = true;
            }
        }

        // 3. Motor thermal / stall / legacy energy protection.
        let guard_motor_fault = guard.over_temperature.is_some() || guard.stalled_seconds.is_some();
        let needs_motor_cooldown = energy_tripped || guard_motor_fault;
        if needs_motor_cooldown && app.alarms.end_time(AlarmType::MotorStressed).is_none() {
            if let Some(temp_c) = guard.over_temperature {
                tracing::error!("MotorSafetyGuard over-temperature trip at {temp_c:.1} C");
            }
            if let Some(duration_s) = guard.stalled_seconds {
                tracing::error!("MotorSafetyGuard stalled motor trip after {duration_s:.1} s");
            }
            app.alarms.set(
                AlarmType::MotorStressed,
                Some(now_seconds() + 600.0),
                true,
                false,
            );
            self.safety_guard.lock().reset_motor_timers();
            if !aborted_shot {
                let idle =
                    self.state.lock().data_sensors.status.as_deref() == Some(MachineStatus::IDLE);
                if guard_motor_fault {
                    if !idle || actively_driving {
                        self.protective_stop(app, actively_driving);
                    }
                } else if !idle {
                    // PARITY: legacy EnergyCalculator trip runs end_profile + home.
                    self.end_profile(app);
                    self.action(app, "home");
                }
            }
        }
    }

    // Read accessors for handlers and other services.

    pub fn is_idle(&self) -> bool {
        self.state.lock().is_idle
    }

    pub fn profile_ready(&self) -> bool {
        self.state.lock().profile_ready
    }

    pub fn data_sensors(&self) -> ShotData {
        self.state.lock().data_sensors.clone()
    }

    pub fn sensor_sensors(&self) -> Option<SensorData> {
        self.state.lock().sensor_sensors.clone()
    }

    pub fn esp_info(&self) -> Option<EspInfo> {
        self.state.lock().esp_info.clone()
    }

    pub fn firmware_running(&self) -> Option<FirmwareVersion> {
        let state = self.state.lock();
        state.firmware_running.clone().or_else(|| {
            state
                .esp_info
                .as_ref()
                .and_then(|info| esp::parse_version_string(Some(&info.firmware_v)))
        })
    }

    /// Full human-readable running firmware version string (preserving
    /// pre-release/build suffixes such as `0.3.0-rc1`).
    pub fn firmware_running_label(&self) -> String {
        let state = self.state.lock();
        firmware_label_from_state(&state)
    }

    pub fn is_over_pressure_active(&self) -> bool {
        self.safety_guard.lock().is_over_pressure_active()
    }

    pub fn info_ready(&self) -> bool {
        self.state.lock().info_ready
    }

    pub fn mileage(&self) -> Option<i64> {
        self.state.lock().mileage
    }
}

/// `serial.flasher.flash`: the board's bootloader reset, the flash, a reset
/// back into the firmware, the baud rate restored.
fn flash(app: &App, link: &mut EspLink) -> Result<(), String> {
    if app.env.hooks.esp_uart.is_some() {
        return Err("firmware updates are not available in the boot harness".into());
    }
    if link.kind != LinkKind::Fika && link.kind != LinkKind::Usb {
        tracing::info!("Emulated ESP32 cannot be updated");
        return Ok(());
    }
    link.reset(true);
    let result = match link.flash_port() {
        Ok(port) => crate::esp_tool::flash(port, &app.env.paths.firmware)
            .1
            .map_err(|e| e.to_string()),
        Err(error) => Err(format!("SerialException: {error}")),
    };
    // esptool cannot reset the Fika board, so it is always reset by hand.
    link.reset(false);
    link.set_baud_rate(link::BAUDRATE);
    result
}

/// `generate_random_serial`: `999` and five digits.
fn generate_random_serial() -> String {
    let digits: String = (0..5)
        .map(|_| char::from(b'0' + rand::random_range(0u8..10)))
        .collect();
    format!("999{digits}")
}

/// `get_somrev`: the SOM revision register.
fn som_revision() -> Result<String, String> {
    let output = std::process::Command::new("i2cget")
        .args(["-f", "-y", "0x0", "0x52", "0x1e"])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("i2cget exited with {}", output.status));
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let value = i64::from_str_radix(raw.trim_start_matches("0x"), 16).map_err(|e| e.to_string())?;
    Ok(format!("{}.{}", ((value & 0xE0) >> 5) + 1, value & 0x1F))
}

/// `_restartHawkbitUpdater`: queue a restart of the updater so it reads the
/// new device UUID, without waiting for it; a failure is logged, never
/// raised.
pub(crate) fn restart_hawkbit_updater(host: &crate::host::Host) {
    let argv = [
        "systemctl",
        "--no-block",
        "restart",
        "rauc-hawkbit-updater.service",
    ];
    match host.run_with_timeout(&argv, HAWKBIT_UPDATER_RESTART_TIMEOUT) {
        Err(error) => tracing::error!(
            "Could not restart rauc-hawkbit-updater after updating device UUID cache: {error}"
        ),
        Ok(output) if !output.success() => {
            let stderr = Value::String(String::from_utf8_lossy(&output.stderr).into_owned());
            tracing::warn!(
                "Could not restart rauc-hawkbit-updater after updating device UUID cache: exit={} stderr={}",
                output.returncode(),
                crate::metconfig::py_repr(&stderr)
            );
        }
        Ok(_) => {}
    }
}

fn device_uuid_log_text(log: &esp::sync::DeviceUuidLog) -> String {
    use esp::sync::{DeviceUuidLog as L, DeviceUuidResponse as R};
    const MAX: u32 = esp::sync::DEVICE_UUID_MAX_ASSIGNMENT_ATTEMPTS;
    match log {
        L::ReportedInvalid(uuid) => format!("ESP32 reported an invalid device UUID: {:?}", uuid),
        L::AssignmentsExhausted => format!(
            "ESP32 device UUID assignment exhausted {MAX} attempts; the OTA identity cache will remain unchanged until ESPInfo confirms a valid UUID"
        ),
        L::Accepted(R::Success) => {
            "ESP32 device UUID assignment response: SUCCESS; awaiting ESPInfo confirmation".into()
        }
        L::Accepted(_) => "ESP32 device UUID assignment response: ALREADY_ASSIGNED; awaiting ESPInfo confirmation of the stored UUID".into(),
        L::WriteFailedNothingPending => "ESP32 device UUID assignment response: ERROR_WRITE_FAILED, but no same-boot assignment is pending; no retry scheduled".into(),
        L::WriteFailedExhausted => format!(
            "ESP32 device UUID assignment response: ERROR_WRITE_FAILED; exhausted {MAX} attempts and the OTA identity cache remains unchanged"
        ),
        L::WriteFailedRetryPending => {
            "ESP32 device UUID assignment response: ERROR_WRITE_FAILED; a bounded retry is already scheduled".into()
        }
        L::WriteFailedScheduling { attempt } => format!(
            "ESP32 device UUID assignment response: ERROR_WRITE_FAILED; scheduling attempt {attempt} of {MAX} in {:.1} seconds",
            DEVICE_UUID_RETRY_DELAY.as_secs_f64()
        ),
        L::Rejected(response) => format!(
            "ESP32 device UUID assignment response: {response}; the OTA identity cache remains unchanged"
        ),
        L::Unrecognized(response) => format!(
            "ESP32 device UUID assignment response: {response}; unrecognized response and no retry scheduled"
        ),
    }
}

fn firmware_label_from_state(state: &State) -> String {
    if let Some(info) = state.esp_info.as_ref()
        && !info.firmware_v.is_empty()
    {
        return info.firmware_v.clone();
    }
    match state.firmware_running.as_ref() {
        Some(v) => match &v.extra_commits {
            esp::ExtraCommits::Default => v.release.to_string(),
            esp::ExtraCommits::Text(extra) => {
                if v.sha.is_empty() {
                    format!("{}-{extra}", v.release)
                } else {
                    format!("{}-{extra}-{}", v.release, v.sha)
                }
            }
        },
        None => "unknown".to_string(),
    }
}

/// `str(dict)` of string pairs, for log lines that print Python dicts.
fn python_dict_repr(pairs: &[(String, String)]) -> String {
    let entries: Vec<String> = pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}: {}",
                crate::metconfig::py_repr(&Value::String(k.clone())),
                crate::metconfig::py_repr(&Value::String(v.clone()))
            )
        })
        .collect();
    format!("{{{}}}", entries.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use esp::{MachineState, PyNum};
    use serde_json::json;

    fn brewing_shot(is_extracting: bool, pressure: f64, flow: f64) -> ShotData {
        ShotData {
            pressure: PyNum::Float(pressure),
            flow: PyNum::Float(flow),
            status: Some("Spring Stroke".to_string()),
            state: MachineState::BREWING.to_string(),
            is_extracting,
            ..ShotData::default()
        }
    }

    fn motor_sensors(
        power: f64,
        current: f64,
        speed: f64,
        temp: f64,
        thermistor: f64,
    ) -> SensorData {
        SensorData {
            motor_power: PyNum::Float(power),
            motor_current: PyNum::Float(current),
            motor_speed: PyNum::Float(speed),
            motor_temp: PyNum::Float(temp),
            motor_thermistor: PyNum::Float(thermistor),
            ..SensorData::default()
        }
    }

    /// Regression prevented: over-pressure (> 13 bar) must trip even when
    /// `is_extracting` is false and `MotorStressed` is already set, establish a
    /// persistent interlock blocking `start` and `purge` until pressure <= 12 bar,
    /// issue exactly one protective stop on initial trip, and retry on the 2 s
    /// cadence if pressure remains > 13 bar.
    #[test]
    fn over_pressure_interlock_blocks_start_and_retries_bounded_protective_stop() {
        let (_dir, app) = crate::testing::app();
        app.machine.state.lock().data_sensors = brewing_shot(false, 13.6, 0.5);
        app.alarms.set(
            AlarmType::MotorStressed,
            Some(now_seconds() + 600.0),
            false,
            false,
        );

        let shot = brewing_shot(false, 13.6, 0.5);
        let sensors = motor_sensors(45.0, 3.0, 0.4, 40.0, 90.0);

        // Start debounce at t=10.0 with fresh ShotData; trip at t=11.0 with single `action,home`.
        app.machine.state.lock().last_data_at = Some(10.0);
        app.machine
            .evaluate_motor_safety_at(&app, &shot, &sensors, 10.0);
        assert!(app.machine.uart_writes.lock().is_empty());

        app.machine.state.lock().last_data_at = Some(11.0);
        app.machine
            .evaluate_motor_safety_at(&app, &shot, &sensors, 11.0);
        assert_eq!(
            *app.machine.uart_writes.lock(),
            vec![encode::action("home")]
        );
        assert!(app.machine.is_over_pressure_active());

        // Clear MotorStressed AND simulate ESP reset: the physical over-pressure
        // interlock MUST survive ESP reset and still block `start` and `purge`!
        app.alarms.clear(AlarmType::MotorStressed);
        app.machine.reset();
        assert!(app.machine.is_over_pressure_active());
        assert!(!app.machine.action(&app, "start"));
        assert!(!app.machine.action(&app, "purge"));
        assert_eq!(app.machine.uart_writes.lock().len(), 1);

        // Fresh high-pressure frame after reset immediately retries protective stop
        // on the 2 s cadence (restore brewing state to confirm retry).
        {
            let mut s = app.machine.state.lock();
            s.data_sensors = brewing_shot(false, 13.6, 0.5);
            s.last_data_at = Some(13.0);
        }
        app.machine
            .evaluate_motor_safety_at(&app, &shot, &sensors, 13.0);
        assert_eq!(
            *app.machine.uart_writes.lock(),
            vec![encode::action("home"), encode::action("home")]
        );

        // Dropping pressure <= 12.0 bar on fresh telemetry clears the interlock.
        let safe_shot = brewing_shot(false, esp::OVER_PRESSURE_RESET_BAR, 0.5);
        app.machine.state.lock().last_data_at = Some(14.0);
        app.machine
            .evaluate_motor_safety_at(&app, &safe_shot, &sensors, 14.0);
        assert!(!app.machine.is_over_pressure_active());
    }

    /// Regression prevented: sustained zero-pressure stiction stall, motor
    /// thermistor overheat, missing/stale telemetry (even when cached status is
    /// `idle`), and silent `Sensors` frames during active drive must each raise
    /// `MotorStressed` and issue exactly ONE protective stop command.
    #[test]
    fn stall_over_temp_and_telemetry_loss_issue_single_protective_stop() {
        let (_dir, app) = crate::testing::app();
        app.machine.state.lock().data_sensors = brewing_shot(true, 0.0, 0.0);
        let stalled_shot = brewing_shot(true, 0.0, 0.0);
        let stalled_sensors = motor_sensors(14.9, 1.0, 0.0, 38.0, 0.0);

        for s in 0..15 {
            let now = 100.0 + s as f64;
            app.machine.state.lock().last_data_at = Some(now);
            app.machine
                .evaluate_motor_safety_at(&app, &stalled_shot, &stalled_sensors, now);
            assert!(app.alarms.end_time(AlarmType::MotorStressed).is_none());
        }
        let trip_t = 100.0 + esp::STALL_TRIP_SECONDS;
        app.machine.state.lock().last_data_at = Some(trip_t);
        app.machine
            .evaluate_motor_safety_at(&app, &stalled_shot, &stalled_sensors, trip_t);
        assert!(app.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert_eq!(
            *app.machine.uart_writes.lock(),
            vec![encode::action("home")]
        );

        // Over-temperature path raises `MotorStressed` after 2 s with single `home`.
        let (_dir2, app2) = crate::testing::app();
        app2.machine.state.lock().data_sensors = brewing_shot(true, 8.0, 1.5);
        let normal_shot = brewing_shot(true, 8.0, 1.5);
        let hot_sensors = motor_sensors(55.0, 4.0, 0.6, 40.0, esp::MAX_MOTOR_TEMP_C + 2.0);

        for s in 0..2 {
            let now = 50.0 + s as f64;
            app2.machine.state.lock().last_data_at = Some(now);
            app2.machine
                .evaluate_motor_safety_at(&app2, &normal_shot, &hot_sensors, now);
            assert!(app2.alarms.end_time(AlarmType::MotorStressed).is_none());
        }
        let hot_t = 50.0 + esp::OVER_TEMP_TRIP_SECONDS;
        app2.machine.state.lock().last_data_at = Some(hot_t);
        app2.machine
            .evaluate_motor_safety_at(&app2, &normal_shot, &hot_sensors, hot_t);
        assert!(app2.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert_eq!(
            *app2.machine.uart_writes.lock(),
            vec![encode::action("home")]
        );

        // Absent `last_data_at == None` during active drive (even when cached status
        // is `idle`) must NEVER assume 0 bar safe and must issue `action,stop`.
        let (_dir3, app3) = crate::testing::app();
        let drive_sensors = motor_sensors(45.0, 2.5, 0.5, 38.0, 0.0);
        for s in 0..2 {
            app3.machine.evaluate_motor_safety_at(
                &app3,
                &normal_shot,
                &drive_sensors,
                20.0 + s as f64,
            );
            assert!(app3.alarms.end_time(AlarmType::MotorStressed).is_none());
        }
        app3.machine.evaluate_motor_safety_at(
            &app3,
            &normal_shot,
            &drive_sensors,
            20.0 + esp::TELEMETRY_LOSS_TRIP_SECONDS,
        );
        assert!(app3.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert_eq!(
            *app3.machine.uart_writes.lock(),
            vec![encode::action("stop")]
        );

        // Complete silence of `Sensors` frames during active drive triggers the
        // independent reader-loop timeout; if the first write fails (`stop_comm`),
        // `last_active_drive_at` stays armed so the next tick retries cleanly.
        let (_dir4, app4) = crate::testing::app();
        app4.machine.state.lock().last_data_at = Some(30.0);
        app4.machine
            .evaluate_motor_safety_at(&app4, &normal_shot, &drive_sensors, 30.0);
        assert!(app4.machine.uart_writes.lock().is_empty());
        app4.machine.stop_comm.store(true, Ordering::Relaxed);
        app4.machine
            .check_active_drive_telemetry_timeout(&app4, 30.0 + esp::TELEMETRY_LOSS_TRIP_SECONDS);
        assert!(app4.machine.uart_writes.lock().is_empty());
        assert!(app4.machine.state.lock().last_active_drive_at.is_some());
        app4.machine.stop_comm.store(false, Ordering::Relaxed);
        app4.machine
            .check_active_drive_telemetry_timeout(&app4, 30.5 + esp::TELEMETRY_LOSS_TRIP_SECONDS);
        assert!(app4.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert_eq!(
            *app4.machine.uart_writes.lock(),
            vec![encode::action("stop")]
        );
        assert!(app4.machine.state.lock().last_active_drive_at.is_none());

        // Non-finite raw motor fields (clamped to `0.0` by `safe_float`) while
        // brewing must still trigger telemetry-loss protective stop.
        let (_dir5, app5) = crate::testing::app();
        app5.machine.state.lock().data_sensors = brewing_shot(true, 8.0, 1.5);
        let zeroed_corrupt_sensors = motor_sensors(0.0, 0.0, 0.0, 38.0, 0.0);
        for s in 0..2 {
            let now = 70.0 + s as f64;
            app5.machine.state.lock().last_data_at = Some(now);
            app5.machine.evaluate_motor_safety_at_with_integrity(
                &app5,
                &normal_shot,
                &zeroed_corrupt_sensors,
                now,
                true,
            );
            assert!(app5.alarms.end_time(AlarmType::MotorStressed).is_none());
        }
        let corrupt_t = 70.0 + esp::TELEMETRY_LOSS_TRIP_SECONDS;
        app5.machine.state.lock().last_data_at = Some(corrupt_t);
        app5.machine.evaluate_motor_safety_at_with_integrity(
            &app5,
            &normal_shot,
            &zeroed_corrupt_sensors,
            corrupt_t,
            true,
        );
        assert!(app5.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert_eq!(
            *app5.machine.uart_writes.lock(),
            vec![encode::action("home")]
        );

        // Failed initial protective-stop write (`stop_comm == true`) under
        // continuous `Sensors` traffic (where `MotorStressed` is already set
        // and `last_sensors_at` keeps refreshing) must still retry on the very
        // next frame once UART is available and clear `pending_protective_stop_force`.
        let (_dir6, app6) = crate::testing::app();
        app6.machine.state.lock().data_sensors = brewing_shot(true, 8.0, 1.5);
        for s in 0..2 {
            let now = 80.0 + s as f64;
            app6.machine.state.lock().last_data_at = Some(now);
            app6.machine
                .evaluate_motor_safety_at(&app6, &normal_shot, &hot_sensors, now);
        }
        // Fail the initial over-temperature protective stop write.
        app6.machine.stop_comm.store(true, Ordering::Relaxed);
        let trip6 = 80.0 + esp::OVER_TEMP_TRIP_SECONDS;
        app6.machine.state.lock().last_data_at = Some(trip6);
        app6.machine
            .evaluate_motor_safety_at(&app6, &normal_shot, &hot_sensors, trip6);
        assert!(app6.alarms.end_time(AlarmType::MotorStressed).is_some());
        assert!(app6.machine.uart_writes.lock().is_empty());
        assert!(
            app6.machine
                .state
                .lock()
                .pending_protective_stop_force
                .is_some()
        );
        // Restore UART under continuous `Sensors` traffic: next frame retries immediately.
        app6.machine.stop_comm.store(false, Ordering::Relaxed);
        app6.machine.state.lock().last_data_at = Some(trip6 + 0.1);
        app6.machine
            .evaluate_motor_safety_at(&app6, &normal_shot, &hot_sensors, trip6 + 0.1);
        assert_eq!(
            *app6.machine.uart_writes.lock(),
            vec![encode::action("home")]
        );
        assert!(
            app6.machine
                .state
                .lock()
                .pending_protective_stop_force
                .is_none()
        );
    }

    /// Regression prevented: `action("start")` must require a compatible loaded
    /// program for the current ESP generation—refusing stale `profile_ready` after
    /// `home`/reset/firmware downgrade, refusing ANY failed cached-profile recovery
    /// (including `Ok(None)` or variable errors), and enforcing the UART boundary
    /// gate inside `send_json_with_hash`.
    #[test]
    fn start_enforces_generation_compatibility_and_uart_boundary_gate() {
        let (_dir, app) = crate::testing::app();
        std::fs::create_dir_all(&app.env.paths.profiles).expect("mkdir profiles");
        std::fs::create_dir_all(&app.env.paths.images).expect("mkdir images");

        let displacement_profile = json!({
            "name": "Spring Lever",
            "id": "c8f20e10-91a4-4f88-a7b2-5019e7c30202",
            "author": "Meticulous",
            "author_id": "50e75a28-2b94-400a-bc6b-f4b9e6f3709a",
            "temperature": 92,
            "final_weight": 38,
            "display": {},
            "stages": [{
                "name": "Spring",
                "key": "spring_1",
                "type": "pressure",
                "dynamics": {
                    "points": [[0, 9.0], [35, 3.6]],
                    "over": "piston_position",
                    "interpolation": "linear"
                },
                "exit_triggers": [{"type": "time", "value": 60, "relative": true, "comparison": ">="}],
                "limits": [{"type": "flow", "value": 6.5}]
            }]
        });

        // Old firmware + stale `profile_ready` (from `home`) must NOT bypass the gate.
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.2.24"));
        app.config.set(
            keys::PROFILES,
            keys::PROFILE_LAST,
            json!({"load_time": 1.0, "profile": displacement_profile}),
        );
        assert!(app.machine.action(&app, "home"));
        app.machine.uart_writes.lock().clear();
        assert!(!app.machine.action(&app, "start"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Direct UART boundary blocks displacement upload on old firmware too.
        assert!(!app.machine.send_json_with_hash(&app, &displacement_profile));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Load on 0.3.0 succeeds; then firmware downgrade without reset still blocks `start`.
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.3.0"));
        assert!(app.machine.send_json_with_hash(&app, &displacement_profile));
        app.machine.uart_writes.lock().clear();
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.2.24"));
        assert!(!app.machine.action(&app, "start"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // `reset()` clears firmware & increments generation, locking `start` again.
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.3.0"));
        app.machine.reset();
        assert!(app.machine.firmware_running().is_none());
        assert!(!app.machine.action(&app, "start"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Cached `last_profile` with a non-validation error (missing `display`) refuses `start`.
        let mut missing_display = displacement_profile.clone();
        missing_display
            .as_object_mut()
            .expect("obj")
            .remove("display");
        app.machine.state.lock().firmware_running = esp::parse_version_string(Some("0.3.0"));
        app.config.set(
            keys::PROFILES,
            keys::PROFILE_LAST,
            json!({"load_time": 1.0, "profile": missing_display}),
        );
        assert!(!app.machine.action(&app, "start"));
        assert!(app.machine.uart_writes.lock().is_empty());

        // Even on 0.3.0, an unsafe inverted cached `last_profile` refuses `start`.
        let mut inverted = displacement_profile;
        inverted["stages"][0]["dynamics"]["points"] = json!([[40, 9.0], [5, 3.6]]);
        app.config.set(
            keys::PROFILES,
            keys::PROFILE_LAST,
            json!({"load_time": 1.0, "profile": inverted}),
        );
        assert!(!app.machine.action(&app, "start"));
        assert!(app.machine.uart_writes.lock().is_empty());
    }
}
