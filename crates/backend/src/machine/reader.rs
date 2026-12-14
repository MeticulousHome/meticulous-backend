//! `Machine._read_data`: every line from the ESP32, in the Python's order of
//! checks and effects.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use serialport::SerialPort;

use esp::{ButtonEvent, ClassifiedLine, EspLine, MachineStatus};

use crate::app::App;
use crate::config::keys;
use crate::notifications::{Notification, now_seconds, responses};
use crate::sounds::SoundEvent;

use super::flash_hold;
use super::link::LineReader;
use super::{
    ESP_INFO_RETRY_INTERVAL_SECONDS, MILEAGE_RETRY_INTERVAL_SECONDS, STABLE_TIME_THRESHOLD,
};

const READ_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) fn run(app: Arc<App>, port: Box<dyn SerialPort>) {
    let machine = &app.machine;
    let mut reader = LineReader::new(port);
    {
        let mut state = machine.state.lock();
        state.shot_start_time = now_seconds();
        state.start_time = now_seconds();
    }
    tracing::info!("Starting to listen for esp32 messages");
    loop {
        if machine.stop_comm.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            machine.state.lock().start_time = now_seconds();
            continue;
        }
        let valid = match reader.read_line(READ_TIMEOUT) {
            Some(bytes) if !bytes.is_empty() => match esp::decode_line(&bytes) {
                Some(text) => handle_line(&app, text),
                None => {
                    tracing::info!("decoding fails, message: {}", python_bytes_repr(&bytes));
                    // The Python's `continue` skips the timeout check below.
                    continue;
                }
            },
            _ => None,
        };
        let now = machine.monotonic();
        if let Some(message_type) = valid {
            let diagnostics = {
                let mut state = machine.state.lock();
                let firmware = message_type.1.clone();
                state
                    .observability
                    .observe_valid_message(message_type.0, now, firmware.as_deref())
            };
            machine.report_esp_diagnostics(&app, diagnostics);
            {
                let mut state = machine.state.lock();
                state.esp_restart_request = state.observability.phase.value() != "normal";
                state.reset_count = 0;
            }
            app.alarms.clear(crate::alarms::AlarmType::EspDisconnected);
            app.alarms.clear(crate::alarms::AlarmType::EspRestart);
        }
        let diagnostics = machine.state.lock().observability.check_timeouts(now);
        machine.report_esp_diagnostics(&app, diagnostics);
    }
}

/// One decoded line. Returns the valid message type (and the firmware
/// version an ESPInfo carried) when the line counts as valid traffic.
fn handle_line(app: &Arc<App>, data_str: &str) -> Option<(&'static str, Option<String>)> {
    let machine = &app.machine;
    if app
        .config
        .get_bool(keys::LOGGING, keys::LOGGING_SENSOR_MESSAGES)
    {
        tracing::info!("{}", pyfmt::strip_crlf(data_str));
    }
    let now = machine.monotonic();
    let classified = ClassifiedLine::new(data_str);
    let is_boot_banner = classified.boot_banner;
    if is_boot_banner {
        let diagnostics = machine
            .state
            .lock()
            .observability
            .observe_raw_line(data_str, now);
        machine.report_esp_diagnostics(app, diagnostics);
    }

    let mut is_valid_message = true;
    if is_boot_banner {
        {
            let mut state = machine.state.lock();
            state.reset_count += 1;
            state.start_time = now_seconds();
            state.esp_info = None;
            state.tare.clear();
            state.info_requested_at = None;
            state.info_ready = false;
            state.profile_ready = false;
            // What it reported before the reset says nothing now. The ESPInfo
            // asked for again decides on a flash anew; it comes during boot.
            state.activity = flash_hold::Activity::default();
            state.flash_hold = None;
        }
        machine.reset_device_uuid_enrollment();
        is_valid_message = false;
    }

    let (reset_count, update_in_progress) = {
        let state = machine.state.lock();
        (state.reset_count, state.observability.update_in_progress())
    };
    if reset_count >= 3 && !update_in_progress {
        tracing::warn!("The ESP seems to be resetting, sending update now");
        machine.start_update(app);
        machine.state.lock().reset_count = 0;
    }

    let ask_info = {
        let state = machine.state.lock();
        state.info_ready
            && state.esp_info.is_none()
            && state
                .info_requested_at
                .is_none_or(|at| machine.monotonic() - at >= ESP_INFO_RETRY_INTERVAL_SECONDS)
    };
    if ask_info {
        tracing::info!("Machine has not provided us with a firmware version yet. Requesting now");
        machine.action(app, "info");
        machine.state.lock().info_requested_at = Some(machine.monotonic());
    }

    let mut valid_message_type: Option<&'static str> = None;
    let mut button = None;
    let mut sensor = None;
    let mut data = None;
    let mut info = None;
    let mut notify = None;
    let mut boot_reason = None;

    match classified.line {
        EspLine::Event(event) => {
            button = event;
            valid_message_type = Some("Event");
        }
        EspLine::Data(parsed) => {
            data = parsed;
            valid_message_type = Some("Data");
        }
        EspLine::Sensors(parsed) => {
            sensor = parsed;
            valid_message_type = Some("Sensors");
        }
        EspLine::EspInfo(parsed) => {
            info = parsed;
            valid_message_type = Some("ESPInfo");
        }
        EspLine::EspBoot { reason, code } => {
            boot_reason = Some((reason, code));
            valid_message_type = Some("ESPBoot");
        }
        EspLine::DeviceUuidResponse(response) => {
            machine.handle_device_uuid_response(app, &response);
            valid_message_type = Some("DeviceUUIDResponse");
        }
        EspLine::TareBehaviorNvsResponse(status) => {
            machine.handle_tare_behavior_response(&status);
            valid_message_type = Some("NVSResponse");
        }
        EspLine::Notify(parsed) => {
            notify = Some(parsed);
            valid_message_type = Some("Notify");
        }
        EspLine::HeaterTimeoutInfo(result) => {
            valid_message_type = Some("HeaterTimeoutInfo");
            match result {
                Ok(heater) => {
                    let remaining = heater.preheat_remaining;
                    let previous = {
                        let mut state = machine.state.lock();
                        state.heater_timeout_info = Some(heater);
                        state.set_preheating(remaining > 0.0);
                        state.previous_preheat_remaining.replace(remaining)
                    };
                    app.sio
                        .emit("heater_status", &heater.to_sio_heater_status());
                    if remaining == 0.0 && previous != Some(0.0) {
                        tracing::info!("Heater_status: off");
                    }
                }
                Err(error) => tracing::error!("Error processing HeaterTimeoutInfo: {error}"),
            }
        }
        EspLine::Log(result) => {
            valid_message_type = Some("Log");
            match result {
                Ok(log) => handle_esp_log(app, log),
                Err(error) => tracing::error!("Error processing ESP log ({error})"),
            }
        }
        EspLine::MileageRequest => {
            machine.handle_mileage_request(app);
            valid_message_type = Some("MileageRequest");
        }
        EspLine::NvsResponse { key, value } => {
            machine.handle_nvs_response(&key, &value);
            valid_message_type = Some("NVSResponse");
        }
        EspLine::NvsError(text) => {
            tracing::warn!("ESP nvs_response error: {text}");
            valid_message_type = Some("NVSResponse");
        }
        EspLine::Unknown => {
            tracing::info!("{}", pyfmt::strip_crlf(data_str));
            is_valid_message = false;
        }
        EspLine::Uncaught(error) => {
            // Deliberate fix: Python raises here and the exception ends the
            // UART thread for good. The line is dropped instead.
            tracing::error!("Dropped a malformed ESP32 line: {error}");
            is_valid_message = false;
        }
    }

    if (!is_valid_message || valid_message_type.is_none()) && !is_boot_banner {
        let diagnostics = machine
            .state
            .lock()
            .observability
            .observe_raw_line(data_str, now);
        machine.report_esp_diagnostics(app, diagnostics);
    }
    if let Some((reason, code)) = &boot_reason {
        let diagnostics = machine
            .state
            .lock()
            .observability
            .observe_boot_reason(reason, code, now);
        machine.report_esp_diagnostics(app, diagnostics);
    }

    let mileage_due = {
        let state = machine.state.lock();
        state.info_ready
            && state.mileage.is_none()
            && now_seconds() - state.mileage_last_request >= MILEAGE_RETRY_INTERVAL_SECONDS
    };
    if mileage_due {
        machine.request_mileage();
    }

    let old_ready = machine.state.lock().info_ready;

    if let Some(data) = data {
        let frame =
            flash_hold::Frame::of(data_str, data.status.as_deref(), data.profile.as_deref());
        handle_shot_data(app, data);
        machine.state.lock().activity.frame = Some(frame);
    }
    if let Some(sensor) = sensor {
        let (shot, time_flag) = {
            let mut state = machine.state.lock();
            state.sensor_sensors = Some(sensor.clone());
            (state.data_sensors.clone(), state.time_flag)
        };
        machine.stop_motor_if_hot(app, &shot, &sensor);
        app.debug_shots.handle_sensor_data(&sensor);
        app.debug_shots.handle_shot_data(app, &shot);
        if time_flag {
            app.shots.handle_sensor_data(&sensor);
            app.shots.handle_shot_data(app, &shot);
        }
    }
    let info_firmware = info.as_ref().map(|i| i.firmware_v.clone());
    let mut hold_began = false;
    if let Some(info) = info {
        hold_began = handle_esp_info(app, info);
    }
    if let Some(button) = button {
        if button.event != ButtonEvent::EncoderClockwise
            && button.event != ButtonEvent::EncoderCounterclockwise
        {
            tracing::debug!("Button Event recieved: {button:?}");
        }
        app.sio.emit("button", &button.to_sio());
    }
    let (now_ready, idle) = {
        let state = machine.state.lock();
        (
            state.info_ready,
            state.data_sensors.status.as_deref() == Some(MachineStatus::IDLE),
        )
    };
    if !old_ready
        && now_ready
        && app.config.get_bool(keys::USER, keys::MACHINE_HEAT_ON_BOOT)
        && idle
    {
        tracing::info!("Tell the machine to preheat");
        tracing::warn!("NOT IMPLEMENTED YET");
    }
    if let Some(notify) = notify {
        handle_notify(app, notify);
    }
    run_held_flash(app, hold_began);

    match valid_message_type {
        Some(kind) if is_valid_message => Some((kind, info_firmware)),
        _ => None,
    }
}

/// What the data block does besides changing the state, in the order the
/// Python does it. Collected under the state lock, run after it is released.
enum Effect {
    ShotStart(i64),
    ShotStop,
    Sound(SoundEvent),
    RequestMileage,
    DebugStart,
    DebugStop,
}

/// The `if data is not None` block: shot start and end, sounds, debug shots,
/// the timing every status carries.
fn handle_shot_data(app: &Arc<App>, data: esp::ShotData) {
    let machine = &app.machine;
    let status = data.status.clone().unwrap_or_default();
    let is_idle = status == MachineStatus::IDLE;
    let is_purge = status == MachineStatus::PURGE;
    let is_retracting = status == MachineStatus::RETRACTING;
    let is_preparing = status == MachineStatus::CLOSING_VALVE;
    let is_heating = status == MachineStatus::HEATING;
    let is_starting = status == MachineStatus::STARTING;

    let mut effects = Vec::new();
    let (time_flag, retracting_extraction) = {
        let mut state = machine.state.lock();
        if !is_idle {
            state.idle_since = None;
        } else if state.idle_since.is_none() {
            state.idle_since = Some(Instant::now());
        }
        state.is_idle = is_idle;
        let old_status = state.old_status.clone();
        let was_preparing = old_status == MachineStatus::CLOSING_VALVE;
        if old_status == MachineStatus::IDLE && !is_idle {
            state.push_to_brew.reset();
        }
        state.push_to_brew.observe(&status, machine.monotonic());

        if was_preparing && status != old_status {
            state.time_flag = true;
            state.shot_start_time = now_seconds();
            tracing::info!("shot start_time: {:.1}", state.shot_start_time);
            effects.push(Effect::ShotStart(state.push_to_brew.duration_ms));
            effects.push(Effect::Sound(SoundEvent::BrewingStart));
        } else if state.time_flag {
            if is_idle || is_purge {
                state.time_flag = false;
            }
            // After retracting the shot is always over.
            if old_status == MachineStatus::RETRACTING && !is_retracting {
                state.time_flag = false;
                effects.push(Effect::ShotStop);
            }
            // While retracting, the shot ends once the weight held still.
            if is_retracting {
                match state.stable_start_timestamp {
                    Some(start) => {
                        state.time_flag = now_seconds() - start < STABLE_TIME_THRESHOLD;
                        if !data.stable_weight {
                            state.stable_start_timestamp = None;
                        }
                    }
                    None => {
                        if data.stable_weight {
                            state.stable_start_timestamp = Some(now_seconds());
                        }
                    }
                }
            }
            if !state.time_flag {
                let now = now_seconds();
                match state.stable_start_timestamp.take() {
                    Some(start) => tracing::info!(
                        "shot ended at {} with a stable weight time of: {}s",
                        pyfmt::repr_f64(now),
                        pyfmt::repr_f64(now - start)
                    ),
                    None => tracing::info!("shot ended with weight unstable"),
                }
                effects.push(Effect::Sound(SoundEvent::BrewingEnd));
                effects.push(Effect::ShotStop);
                // The ESP counted this shot: re-read its counter.
                effects.push(Effect::RequestMileage);
            }
        }

        if is_idle && old_status != MachineStatus::IDLE {
            state.profile_ready = false;
        }
        if old_status == MachineStatus::IDLE
            && !is_idle
            && (is_heating || is_preparing || is_retracting || is_starting)
        {
            state.time_passed = 0;
            state.profile_time = 0;
        }
        if state.profile_ready && !state.old_profile_ready {
            effects.push(Effect::DebugStart);
        }
        if !state.profile_ready && state.old_profile_ready {
            effects.push(Effect::DebugStop);
        }
        state.old_profile_ready = state.profile_ready;
        if is_idle && old_status != MachineStatus::IDLE {
            effects.push(Effect::Sound(SoundEvent::Idle));
        }
        if is_heating && old_status != MachineStatus::HEATING {
            state.time_passed = 0;
            state.profile_time = 0;
            effects.push(Effect::Sound(SoundEvent::HeatingStart));
        }
        if old_status == MachineStatus::HEATING && !is_heating {
            effects.push(Effect::Sound(SoundEvent::HeatingEnd));
        }
        if state.time_flag {
            state.time_passed = ((now_seconds() - state.shot_start_time) * 1000.0) as i64;
            state.profile_time = state.time_passed;
        }
        (state.time_flag, state.time_flag && is_retracting)
    };

    for effect in effects {
        match effect {
            Effect::ShotStart(push_to_brew_ms) => app.shots.start(push_to_brew_ms),
            Effect::ShotStop => app.shots.stop(app),
            Effect::Sound(sound) => {
                app.sounds.play_event(sound);
            }
            Effect::RequestMileage => machine.request_mileage(),
            Effect::DebugStart => app.debug_shots.start(app),
            Effect::DebugStop => app.debug_shots.stop(app),
        }
    }

    let (time_passed, mut profile_time) = {
        let state = machine.state.lock();
        (state.time_passed, state.profile_time)
    };
    if retracting_extraction {
        profile_time = app.shots.handle_extraction_end(time_passed);
    }
    let new_status = {
        let mut state = machine.state.lock();
        state.profile_time = profile_time;
        state.data_sensors = data.clone_with_time_and_state(time_passed, time_flag, profile_time);
        state.old_status = state.data_sensors.status.clone().unwrap_or_default();
        state.info_ready = true;
        state.old_status.clone()
    };
    machine.frames.notify_one();
    app.smoke.observe_status(&new_status, time_flag);
}

/// The `if info is not None` block. True when it put off a flash.
fn handle_esp_info(app: &Arc<App>, info: esp::EspInfo) -> bool {
    let machine = &app.machine;
    let running = esp::parse_version_string(Some(&info.firmware_v));
    {
        let mut state = machine.state.lock();
        state.esp_info = Some(info.clone());
        state.info_ready = true;
    }
    machine.request_mileage();
    machine.state.lock().firmware_running = running.clone();

    let retraction = app
        .config
        .get_f64(keys::USER, keys::PROFILE_PARTIAL_RETRACTION)
        .unwrap_or(crate::config::PARTIAL_RETRACTION_DEFAULT);
    machine.set_partial_retraction(retraction);
    machine.set_auto_purge_after_shot(app.config.get_bool(keys::USER, keys::PROFILE_AUTO_PURGE));
    let tare = match app.config.get(keys::USER, keys::PROFILE_TARE_BEHAVIOR) {
        Value::String(s) => s,
        other => crate::metconfig::py_repr(&other),
    };
    machine.set_tare_behavior(&tare);
    machine.sync_device_uuid(app, &info.device_uuid, info.device_uuid_supported);

    let assigned = |v: &str| !v.is_empty() && v != "NOT_ASSIGNED";
    if assigned(&info.serial_number)
        && assigned(&info.color)
        && assigned(&info.batch_number)
        && assigned(&info.build_date)
    {
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_SERIAL_NUMBER,
            Value::String(info.serial_number.clone()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_COLOR,
            Value::String(info.color.clone()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_BATCH_NUMBER,
            Value::String(info.batch_number.clone()),
        );
        app.config.set(
            keys::SYSTEM,
            keys::MACHINE_BUILD_DATE,
            Value::String(info.build_date.clone()),
        );
        app.config.save();
    }

    // Enable / disable manufacturing mode based on the ESP's answer.
    let serial_assigned = !app
        .config
        .get(keys::SYSTEM, keys::MACHINE_SERIAL_NUMBER)
        .is_null();
    if machine.enable_manufacturing() != serial_assigned
        && !app
            .config
            .get_bool(keys::MANUFACTURING, keys::FORCE_MANUFACTURING_ENABLED)
    {
        machine.toggle_manufacturing_mode(app, false);
    }

    let (emulated_firmware, available) = {
        let state = machine.state.lock();
        (state.emulated_firmware, state.firmware_available.clone())
    };
    if !emulated_firmware {
        tracing::info!(
            "ESPInfo running firmware version:   {} on pinout version {} Machine_color: {} Serial_number: {} Batch_number: {} Build_date: {}",
            running
                .as_ref()
                .map(|v| v.python_repr())
                .unwrap_or_else(|| "None".into()),
            info.esp_pinout,
            info.color,
            info.serial_number,
            info.batch_number,
            info.build_date
        );
        tracing::info!(
            "Backend available firmware version: {}",
            available
                .as_ref()
                .map(|v| v.python_repr())
                .unwrap_or_else(|| "None".into())
        );
        machine.state.lock().emulated_firmware = machine.emulated;
    }
    let update_in_progress = machine.state.lock().observability.update_in_progress();
    if !esp::should_start_firmware_update(
        available.as_ref(),
        running.as_ref(),
        update_in_progress,
        app.config
            .get_bool(keys::USER, keys::DISALLOW_FIRMWARE_FLASHING),
    ) {
        return false;
    }
    // Deliberate change: the Python flashed here at once, whatever the
    // machine was doing. The flash waits until the machine rests
    // (`flash_hold`); `run_held_flash` starts it, on this line already when
    // the ESP32 just booted.
    let mut state = machine.state.lock();
    if state.flash_hold.is_some() {
        return false;
    }
    state.flash_hold = Some(flash_hold::Hold::new(Instant::now()));
    true
}

/// Start the held flash once the machine rests (`flash_hold::due`).
/// `hold_began`: the flash was put off on this line, which says so in the
/// log unless the flash starts all the same.
fn run_held_flash(app: &Arc<App>, hold_began: bool) {
    let machine = &app.machine;
    let (due, running, status) = {
        let mut guard = machine.state.lock();
        let state = &mut *guard;
        let Some(hold) = state.flash_hold.as_mut() else {
            return;
        };
        let due = flash_hold::due(&state.activity, hold, Instant::now());
        let status = match state.activity.frame {
            Some(_) => state.data_sensors.status.clone(),
            None => None,
        };
        (due, state.firmware_running.clone(), status)
    };
    if due {
        machine.start_held_update(app);
        return;
    }
    if hold_began {
        let status = status.as_deref().unwrap_or("not reported yet");
        match &running {
            Some(running) => tracing::info!(
                "Firmware {}-{} will be upgraded once the machine rests (status: {status})",
                running.release,
                running.extra_commits
            ),
            None => tracing::info!(
                "Firmware of unknown version will be upgraded once the machine rests (status: {status})"
            ),
        }
    }
}

/// The `case ["Log", *log_data]` branch.
fn handle_esp_log(app: &Arc<App>, log: esp::EspLog) {
    match log.level.as_str() {
        "debug" => tracing::debug!(target: "meticulous_backend::machine", "{}", log.full_message),
        "info" => tracing::info!(target: "meticulous_backend::machine", "{}", log.full_message),
        "warning" => tracing::warn!(target: "meticulous_backend::machine", "{}", log.full_message),
        // Logged at ERROR, which also reports it to the backend's project.
        "error" => {
            tracing::error!(target: "meticulous_backend::machine", "ESP error: {}", log.message)
        }
        _ => {}
    }
    for item in &log.malformed_items {
        tracing::warn!("Error parsing ESP log item: {item}");
    }
    app.smoke.observe_esp_log(&log.message);
    if log.send_to_sentry {
        let firmware = {
            let state = app.machine.state.lock();
            match (&state.esp_info, &state.firmware_running) {
                (Some(info), Some(_)) => {
                    Some(info.firmware_v.trim().to_string()).filter(|v| !v.is_empty())
                }
                _ => None,
            }
        };
        let context = log.items.as_ref().map(|items| {
            Value::Object(
                items
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            )
        });
        app.reporting.capture_esp_event(
            &log.message,
            crate::sentry_reporting::level_from_name(&log.level),
            None,
            &[],
            context.as_ref().map(|c| ("esp-data", c)),
            firmware.as_deref(),
        );
    }
}

/// The `if notify is not None` block.
fn handle_notify(app: &Arc<App>, notify: esp::MachineNotify) {
    let response_options: Vec<&str> = if notify.notification_type == "acaia_msg" {
        vec![]
    } else {
        vec![responses::OK]
    };
    let notification = {
        let mut state = app.machine.state.lock();
        let acknowledged = match &state.esp_notification {
            None => false,
            Some(current) => app
                .notifications
                .is_acknowledged(&current.id)
                .unwrap_or(state.esp_notification_shown),
        };
        let notification = match state.esp_notification.take() {
            Some(mut current) if !acknowledged => {
                current.message = notify.message.clone();
                current.responses = response_options.iter().map(|r| r.to_string()).collect();
                current
            }
            _ => Notification::with_responses(notify.message.clone(), &response_options),
        };
        state.esp_notification = Some(notification.clone());
        state.esp_notification_shown = true;
        notification
    };
    tracing::info!("New Notification from ESP: {}", notification.message);
    app.notifications.add(notification);
}

/// Python's `repr(bytes)` for the "decoding fails" log line.
fn python_bytes_repr(bytes: &[u8]) -> String {
    let mut out = String::from("b'");
    for &b in bytes {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::app;

    /// A data frame as the firmware sends it, with `status` in its place.
    fn data(status: &str) -> String {
        format!(
            "Data,0.00,0.00,0.00,S,21.93,{status},idle,none,0.00,none,0.00,false,0.00,none,0.00,none,0.00,Idle\n"
        )
    }

    /// A staged app update starts only after the machine has rested a
    /// while (`app_update`'s settle), so it must not count a silent ESP as
    /// idle, and every busy status must start the count anew from the next
    /// idle one. Statuses are the firmware's (`MachineStatus::IDLE`,
    /// `HEATING`).
    #[tokio::test]
    async fn idle_time_counts_from_the_last_busy_status() {
        let (_dir, app) = app();
        assert_eq!(app.machine.idle_for(), None, "no status yet");

        handle_line(&app, &data(MachineStatus::IDLE));
        assert!(app.machine.idle_for().is_some());
        let first = app.machine.state.lock().idle_since;
        handle_line(&app, &data(MachineStatus::IDLE));
        assert_eq!(
            app.machine.state.lock().idle_since,
            first,
            "still the same stretch"
        );

        handle_line(&app, &data(MachineStatus::HEATING));
        assert_eq!(app.machine.idle_for(), None);
        let busy_until = Instant::now();
        handle_line(&app, &data(MachineStatus::IDLE));
        let since = app.machine.state.lock().idle_since.expect("idle again");
        assert!(
            since >= busy_until,
            "counted from the end of the busy status"
        );
    }

    /// A preheat keeps the status idle, but the user is about to brew: a
    /// staged app update must not start during one (`Machine::preheating`),
    /// nor right after it ends, so its end starts the idle stretch anew.
    /// Values: the UART contract's HeaterTimeoutInfo puts
    /// `preheat_remaining` third. Catches: an update that starts the moment
    /// a preheat ends because the machine was idle before it began.
    #[tokio::test]
    async fn the_end_of_a_preheat_starts_the_idle_stretch_anew() {
        let (_dir, app) = app();
        handle_line(&app, &data(MachineStatus::IDLE));
        let first = app.machine.state.lock().idle_since;
        assert!(!app.machine.preheating());

        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,300.0,600.0\n");
        assert!(app.machine.preheating());
        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,290.0,600.0\n");
        assert_eq!(
            app.machine.state.lock().idle_since,
            first,
            "a preheat alone is no busy status"
        );

        let preheated_until = Instant::now();
        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,0.0,600.0\n");
        assert!(!app.machine.preheating());
        let since = app.machine.state.lock().idle_since.expect("still idle");
        assert!(
            since >= preheated_until,
            "counted from the end of the preheat"
        );
        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,0.0,600.0\n");
        assert_eq!(app.machine.state.lock().idle_since, Some(since));
    }

    /// A Data frame with the profile and the firmware's machine state
    /// (field 17) as well.
    fn frame(status: &str, profile: &str, machine_state: &str) -> String {
        format!(
            "Data,0.00,0.00,0.00,S,21.93,{status},{profile},none,0.00,none,0.00,false,0.00,none,0.00,none,0.00,{machine_state}\n"
        )
    }

    /// The firmware's frames while it waits for the purge click after a
    /// shot, with the piston at the top (`EspressoProfileEngine.cpp`).
    fn click_to_purge() -> String {
        frame("click%20to%20purge", "My%20Espresso", "Brewing")
    }

    fn resting() -> String {
        frame(MachineStatus::IDLE, MachineStatus::IDLE, "Idle")
    }

    /// A Sensors line as the firmware sends it (`FikaUart::send_data_sensors`,
    /// the UART contract's Sensors: 25 values and a trailing comma), with
    /// the piston at `mm` from the top (field 9, `motor_position`).
    fn sensors(mm: f64) -> String {
        let values: Vec<String> = (0..25)
            .map(|index| match index {
                9 => format!("{mm:.2}"),
                20 => "true".to_string(),
                _ => "1.00".to_string(),
            })
            .collect();
        format!("Sensors,{},\n", values.join(","))
    }

    /// Where Home leaves the piston (`FikaMachineManager.cpp`), as the purge
    /// prompt does.
    const TOP: f64 = 0.0;
    const OUTDATED_INFO: &str = "ESPInfo,1.0.0,1,24.0\n";

    /// The firmware file the backend carries is newer than the ESP32's.
    fn newer_firmware_on_disk(app: &App) {
        let mut state = app.machine.state.lock();
        state.firmware_available = esp::parse_version_string(Some("2.0.0"));
        state.firmware_available_string = Some("2.0.0".into());
    }

    /// Flashes started: the test app has no link, so each one fails at once
    /// with this notification (`Machine::update_firmware`).
    fn flashes(app: &App) -> usize {
        app.notifications
            .all()
            .iter()
            .filter(|n| n.message.starts_with("Realtime core upgrade failed"))
            .count()
    }

    fn lines(app: &Arc<App>, lines: &[&str]) {
        for line in lines {
            handle_line(app, line);
        }
    }

    /// The machine rested `SETTLE` already.
    fn settled(app: &App) {
        let mut state = app.machine.state.lock();
        let hold = state.flash_hold.as_mut().expect("a held flash");
        hold.resting_since = Some(Instant::now() - flash_hold::SETTLE);
    }

    fn logged(logs: &crate::bug_report::test_support::LogCapture) -> Vec<String> {
        let mut all = logs.messages(tracing::Level::INFO, "machine::reader");
        all.extend(logs.messages(tracing::Level::INFO, "machine"));
        all
    }

    /// A backend that finds the machine at "click to purge" (restarted by an
    /// app update, or after a crash) must not flash: the reset's boot purge
    /// would purge while the machine waits for the user to. The flash starts
    /// once the machine rested idle for `flash_hold::SETTLE`, and once only. The log says "outdated,
    /// upgrading" only then: the app-update installer and its bench checks
    /// read that line as the start of a flash. Values: the firmware's
    /// statuses, the failure notification of `Machine::update_firmware`.
    /// Catches: flashing on the ESPInfo as the Python did, flashing at the
    /// first idle frame after a purge, or announcing a flash that waits.
    #[tokio::test]
    async fn a_flash_waits_at_click_to_purge_until_the_machine_rested() {
        let (_dir, app) = app();
        let logs = crate::bug_report::test_support::capture_logs();
        newer_firmware_on_disk(&app);
        lines(&app, &[&click_to_purge(), &sensors(TOP), OUTDATED_INFO]);
        assert_eq!(flashes(&app), 0);
        assert!(app.machine.firmware_flash_held());
        let said = logged(&logs);
        assert!(
            said.iter().any(|m| m.starts_with("Firmware 1.0.0-")
                && m.ends_with(
                    " will be upgraded once the machine rests (status: click to purge)"
                )),
            "{said:?}"
        );
        assert!(
            !said.iter().any(|m| m.contains("outdated, upgrading")),
            "{said:?}"
        );

        lines(&app, &[&frame("purge", "Purge", "Purge")]);
        lines(&app, &[&resting()]);
        assert_eq!(
            flashes(&app),
            0,
            "the machine was busy: it rests a while first"
        );
        settled(&app);
        lines(&app, &[&resting()]);
        assert_eq!(flashes(&app), 1);
        assert!(!app.machine.firmware_flash_held());
        assert!(
            logged(&logs)
                .iter()
                .any(|m| m.starts_with("Firmware 1.0.0-") && m.ends_with(" is outdated, upgrading")),
            "the start of the flash is announced"
        );
        lines(&app, &[&resting(), &resting()]);
        assert_eq!(flashes(&app), 1, "once");
    }

    /// At start the backend asks for the ESPInfo before any Data frame, and
    /// its defaults say "idle": the flash waits for the first frame. A
    /// machine found resting flashes at once, as it always did. Values:
    /// `State::new`'s status "idle". Catches: trusting the defaults.
    #[tokio::test]
    async fn at_start_the_flash_waits_for_what_the_machine_reports() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        handle_line(&app, OUTDATED_INFO);
        assert_eq!(flashes(&app), 0, "nothing reported yet");
        handle_line(&app, &resting());
        assert_eq!(flashes(&app), 1, "found resting: at once");
    }

    /// An abort at "click to purge" ends with `home`: the machine is idle
    /// with the piston at the top, and waits for nobody. The flash runs there
    /// once the machine rested, though its boot purge brings the piston down:
    /// the user accepted the update and is not at the machine. Values: Home
    /// moves the piston up, reports "home" with the profile "Home" and then
    /// goes Idle (`FikaMachineManager.cpp`); the purge prompt runs inside
    /// the Brewing state, so its frames end with "Brewing". Catches: holding
    /// until the piston is down, which never comes for someone who always
    /// aborts.
    #[tokio::test]
    async fn after_an_abort_the_flash_runs_with_the_piston_at_the_top() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(&app, &[&click_to_purge(), &sensors(TOP), OUTDATED_INFO]);
        lines(&app, &[&frame("home", "Home", "Home"), &sensors(TOP)]);
        lines(&app, &[&resting(), &sensors(TOP)]);
        assert_eq!(flashes(&app), 0, "it rests a while first");
        settled(&app);
        lines(&app, &[&resting(), &sensors(TOP)]);
        assert_eq!(flashes(&app), 1);
    }

    /// A profile stage named "idle" is the status mid-shot; the profile and
    /// the machine state tell it apart, so the flash keeps waiting. A
    /// preheat (status "idle") ends with a reset, so it waits too. Values:
    /// the status is the stage name (`EspressoProfileEngine`); the UART
    /// contract's HeaterTimeoutInfo puts `preheat_remaining` third. Catches:
    /// keying on the status.
    #[tokio::test]
    async fn a_stage_named_idle_or_a_preheat_does_not_count_as_rest() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(
            &app,
            &[&frame("idle", "My%20Espresso", "Brewing"), OUTDATED_INFO],
        );
        lines(&app, &[&frame("idle", "My%20Espresso", "Brewing")]);
        assert_eq!(flashes(&app), 0);
        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,300.0,600.0\n");
        lines(&app, &[&resting()]);
        settled(&app);
        lines(&app, &[&resting()]);
        assert_eq!(flashes(&app), 0, "preheating");
        handle_line(&app, "HeaterTimeoutInfo,0.0,0.0,0.0,600.0\n");
        lines(&app, &[&resting()]);
        settled(&app);
        lines(&app, &[&resting()]);
        assert_eq!(flashes(&app), 1);
    }

    /// A running version that does not parse used to be flashed at once,
    /// mid-shot included; it waits like any other. Values: "notaversion" is
    /// no `release[-commits]` (`esp::parse_version_string`), so
    /// `should_start_firmware_update` flashes it. Catches: the old
    /// unknown-version shortcut.
    #[tokio::test]
    async fn a_firmware_of_unknown_version_waits_too() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(
            &app,
            &[
                &click_to_purge(),
                &sensors(TOP),
                "ESPInfo,notaversion,1,24.0\n",
            ],
        );
        assert_eq!(flashes(&app), 0);
        assert!(app.machine.firmware_flash_held());
    }

    /// Right after a reset the ESP32 is in its boot purge, driving the
    /// piston down anyway, and the backend asks for its info then: the
    /// flash starts at once, as it did (a firmware that crashes during boot
    /// must still get flashed). A reset also drops a held flash, and a
    /// firmware that sends no status is flashed at once. Values: "boot" and
    /// "Bootup" (`FikaMachineManager.cpp`), the ROM banner the reader knows.
    /// Catches: holding through boot, or keeping a hold across a reset.
    #[tokio::test]
    async fn after_a_reset_or_without_a_status_the_flash_does_not_wait() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(&app, &[&click_to_purge(), &sensors(TOP), OUTDATED_INFO]);
        assert!(app.machine.firmware_flash_held());
        handle_line(
            &app,
            "rst:0x1 (POWERON_RESET),boot:0x8 (SPI_FAST_FLASH_BOOT)\n",
        );
        assert!(!app.machine.firmware_flash_held(), "the reset drops it");
        lines(&app, &[&frame("boot", "Bootup", "Unknown"), OUTDATED_INFO]);
        assert_eq!(flashes(&app), 1);

        let (_dir, app) = crate::testing::app();
        newer_firmware_on_disk(&app);
        lines(&app, &["Data,0.00,0.00,0.00,S,21.93\n", OUTDATED_INFO]);
        assert_eq!(flashes(&app), 1, "a firmware that cannot report");
    }

    /// Another flash (an upload, a recovery) ends the hold: no second flash
    /// follows at rest. A user who switches flashing off meanwhile gets
    /// none. Values: `disallow_firmware_flashing`, the user setting
    /// `should_start_firmware_update` reads. Catches: a hold that outlives
    /// the flash or the setting.
    #[tokio::test]
    async fn a_held_flash_gives_way_to_another_flash_and_to_the_setting() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(&app, &[&click_to_purge(), &sensors(TOP), OUTDATED_INFO]);
        app.machine.start_update(&app);
        assert_eq!(flashes(&app), 1);
        assert!(!app.machine.firmware_flash_held());
        lines(&app, &[&resting()]);
        assert_eq!(flashes(&app), 1);

        let (_dir, app) = crate::testing::app();
        newer_firmware_on_disk(&app);
        lines(&app, &[&click_to_purge(), &sensors(TOP), OUTDATED_INFO]);
        app.config.set(
            keys::USER,
            keys::DISALLOW_FIRMWARE_FLASHING,
            serde_json::Value::Bool(true),
        );
        lines(&app, &[&resting()]);
        settled(&app);
        lines(&app, &[&resting()]);
        assert_eq!(flashes(&app), 0);
        assert!(!app.machine.firmware_flash_held());
    }

    /// What SIGTERM runs (`flash_hold::finish_flash_on_sigterm`, whose exit
    /// the boot harness checks): a flash that writes the ESP32 is waited
    /// for, and none starts after it, since a flash cut short leaves the
    /// ESP32 without a firmware. Values: the refusal text of
    /// `Machine::update_firmware`. Catches: a `stop_flashing` that does not
    /// wait, or a flash that starts after it.
    #[tokio::test]
    async fn a_stop_waits_for_a_flash_and_starts_none() {
        let (_dir, app) = app();
        app.machine
            .stop_comm
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let machine = app.clone();
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            machine
                .machine
                .stop_comm
                .store(false, std::sync::atomic::Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(app.machine.stop_flashing(Duration::from_secs(5)));
        assert!(started.elapsed() >= Duration::from_millis(300));
        ends.join().expect("ends");

        newer_firmware_on_disk(&app);
        lines(&app, &[&resting(), OUTDATED_INFO]);
        assert_eq!(
            app.machine.start_update(&app).as_deref(),
            Some("the backend is stopping")
        );
        assert_eq!(flashes(&app), 0);
    }

    /// An ESP32 on firmware older than the stable-weight flag (before March
    /// 2025, on a machine that skipped updates) sends Data lines the backend
    /// reads one field off: they never look idle or booting. Its flash must
    /// not wait for a rest it cannot report: it starts at once, as before the
    /// hold. Values: the Data line of `FikaUart.cpp` before the flag
    /// (`Data,p,f,w,T,status,profile,...`). Catches: holding a firmware
    /// whose frames the hold cannot judge, which would never be flashed.
    #[tokio::test]
    async fn a_firmware_older_than_the_stable_weight_flag_is_flashed_at_once() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        lines(
            &app,
            &[
                "Data,0.00,0.00,0.00,92.10,idle,idle,none,0.00,none,0.00,false,0.00\n",
                "ESPInfo,0.3.0,1,24.0\n",
            ],
        );
        assert_eq!(flashes(&app), 1);
    }

    /// One flash at a time: an upload while the automatic flash writes
    /// waits for it, and does not start with the port in use. Values: the
    /// failure notification each flash ends with here. Catches: running two
    /// flashes on one port at once, as the Python did.
    #[tokio::test]
    async fn a_second_flash_waits_for_the_first() {
        let (_dir, app) = app();
        newer_firmware_on_disk(&app);
        let first = app.machine.flash_lock.lock();
        let second = {
            let app = app.clone();
            std::thread::spawn(move || app.machine.start_update(&app))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(flashes(&app), 0, "the first still writes");
        assert!(!app.machine.flashing_firmware());
        drop(first);
        second.join().expect("the second flash");
        assert_eq!(flashes(&app), 1);
    }
}
