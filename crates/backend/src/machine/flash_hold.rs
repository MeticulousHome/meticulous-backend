//! Holding the automatic firmware flash until the machine rests, which the
//! Python never did: it flashed as soon as an ESPInfo showed a firmware other
//! than the file the backend carries, whatever the machine was doing.
//!
//! A flash resets the ESP32, and the firmware's boot then drives the piston
//! down to the bottom stop: the same stroke as a purge. Mid-shot it pushes
//! the rest of the water through the puck, and at "click to purge" or
//! "remove cup" it purges while the machine waits for the user to. So a held
//! flash starts only once the machine rests: idle, no preheat and, if it was
//! busy while the flash waited, for a while. Idle with the piston at the top
//! (after an abort the backend sends `home`) is rest too: the stroke then
//! purges with nobody at the machine, which the user accepted with the
//! update.
//!
//! The installer of app updates reads the hold and the flash from
//! `GET /api/v1/smoke-validation`, and greps the log for the line a flash
//! starts with ("is outdated, upgrading"): that line is written when a flash
//! really starts, never when it is put off.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use esp::MachineStatus;

use crate::app::App;

/// How long the machine has to rest after it was busy before a held flash
/// starts: the user is likely done with it by then. An app update the user
/// wants "soon" waits as long (`app_update`'s `IDLE_SETTLE`); the flash must
/// not wait longer, or that update could stop the backend as the flash starts.
pub(crate) const SETTLE: Duration = Duration::from_secs(120);
/// After a day on hold the flash no longer waits out `SETTLE`, only for the
/// machine to rest: someone who always brews within two minutes of a purge
/// would otherwise never get it.
pub(crate) const HOLD_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);
/// A firmware whose Data frames never parse cannot tell what it is doing:
/// after this long it is flashed all the same, as the Python did.
pub(crate) const UNKNOWN_LIMIT: Duration = Duration::from_secs(30);
/// How long a SIGTERM waits for a flash that is writing the ESP32: systemd
/// sends SIGKILL after 90 s.
const STOP_WAIT: Duration = Duration::from_secs(80);

/// The profile the firmware reports during its boot purge, with the status
/// "boot" (`FikaMachineManager.cpp`, BootPurge).
const BOOT_PROFILE: &str = "Bootup";
/// The machine state Data frames end with while nothing runs (UART contract,
/// `from_firmware` Data field 17: "machine state, e.g. Idle, Brewing").
const IDLE_STATE: &str = "Idle";
/// Where that machine state sits among a Data line's fields, the tag counted.
const MACHINE_STATE_FIELD: usize = 18;
/// Where the stable-weight flag ("S" or "U") sits among a Data line's
/// fields, the tag counted. Firmware from before it (March 2025) has the
/// temperature there, and no machine state: the backend reads its status
/// and profile one field off (`ShotData::from_args`).
const STABLE_WEIGHT_FIELD: usize = 4;

/// What a Data frame says the ESP32 is doing, as far as a flash cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frame {
    /// No status field (a five-field frame), or a firmware older than the
    /// stable-weight flag, whose status the backend does not read where it
    /// sends it: the firmware cannot say.
    NoStatus,
    /// The boot purge right after a reset: the piston is on its way down
    /// already, and holding through boot would never flash a firmware that
    /// crashes there.
    Booting,
    /// Nothing runs.
    Idle,
    Busy,
}

impl Frame {
    /// From a Data line and the frame parsed out of it. A user's profile can
    /// name a stage "idle" or "boot" (the status is the stage name), so the
    /// profile and the firmware's machine state decide too. Where the line
    /// carries the machine state it alone says whether the machine is idle:
    /// a calibration keeps the status "idle", and a status left at
    /// "starting..." over an idle machine is not a shot.
    pub(crate) fn of(line: &str, status: Option<&str>, profile: Option<&str>) -> Frame {
        let Some(status) = status else {
            return Frame::NoStatus;
        };
        let fields = esp::split_fields(line);
        if !matches!(fields.get(STABLE_WEIGHT_FIELD).copied(), Some("S" | "U")) {
            return Frame::NoStatus;
        }
        if status == MachineStatus::BOOT && profile == Some(BOOT_PROFILE) {
            return Frame::Booting;
        }
        let idle = match fields.get(MACHINE_STATE_FIELD).map(|s| pyfmt::unquote(s)) {
            Some(state) if !state.is_empty() => state == IDLE_STATE,
            _ => status == MachineStatus::IDLE && profile == Some(MachineStatus::IDLE),
        };
        if idle { Frame::Idle } else { Frame::Busy }
    }
}

/// What the ESP32 reported since the backend started or the ESP32 last
/// booted. `State`'s defaults (status "idle") are not a report.
#[derive(Debug, Clone, Default)]
pub(crate) struct Activity {
    /// The last Data frame.
    pub frame: Option<Frame>,
    /// The last HeaterTimeoutInfo had preheat time left. A flash would end
    /// the preheat: the ESP32 keeps it in memory only.
    pub preheating: bool,
}

/// An automatic flash put off until the machine rests.
#[derive(Debug, Clone)]
pub(crate) struct Hold {
    pub since: Instant,
    /// The machine did not rest at some point while the flash waited, so it
    /// has to rest `SETTLE` first.
    pub settle: bool,
    /// Since when the machine rests without a break.
    pub resting_since: Option<Instant>,
}

impl Hold {
    pub(crate) fn new(now: Instant) -> Hold {
        Hold {
            since: now,
            settle: false,
            resting_since: None,
        }
    }
}

/// Whether the held flash may start now. Keeps the hold's account of rest.
pub(crate) fn due(activity: &Activity, hold: &mut Hold, now: Instant) -> bool {
    let unknown = |hold: &Hold| now.saturating_duration_since(hold.since) >= UNKNOWN_LIMIT;
    match activity.frame {
        None => return unknown(hold),
        Some(Frame::NoStatus | Frame::Booting) => return true,
        Some(Frame::Busy) => return busy(hold),
        Some(Frame::Idle) if activity.preheating => return busy(hold),
        Some(Frame::Idle) => {}
    }
    let resting_since = *hold.resting_since.get_or_insert(now);
    !hold.settle
        || now.saturating_duration_since(hold.since) >= HOLD_LIMIT
        || now.saturating_duration_since(resting_since) >= SETTLE
}

fn busy(hold: &mut Hold) -> bool {
    hold.settle = true;
    hold.resting_since = None;
    false
}

static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);

/// SIGTERM came, though `Machine::stop_flashing` may not have run yet.
pub(crate) fn term_requested() -> bool {
    TERM_REQUESTED.load(Ordering::SeqCst)
}

extern "C" fn on_sigterm(_signal: nix::libc::c_int) {
    TERM_REQUESTED.store(true, Ordering::SeqCst);
}

/// Keep `systemctl stop` (an app update, the nightly restart, a shutdown)
/// from killing the backend while it writes the ESP32's firmware: a flash cut
/// short leaves the ESP32 without one. From SIGTERM on no flash starts, one
/// that is writing gets up to `STOP_WAIT` to end, and then the backend dies
/// of SIGTERM as it did before it caught the signal.
// Deliberate fix: the Python caught no SIGTERM, so a stop during a flash cut
// it short. A stop now takes up to `STOP_WAIT` while a flash writes, and
// none starts after SIGTERM, which the Python, dead by then, never ran either.
pub(crate) fn finish_flash_on_sigterm(app: &Arc<App>) {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    // The watcher first: a handler nothing watches would leave SIGTERM
    // without effect, and systemd would SIGKILL the backend on every stop.
    let app = Arc::downgrade(app);
    let watcher = std::thread::Builder::new()
        .name("SigtermWait".into())
        .spawn(move || {
            while !term_requested() {
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Some(app) = app.upgrade()
                && !app.machine.stop_flashing(STOP_WAIT)
            {
                tracing::error!(
                    "Stopping in the middle of a firmware flash: it did not end in time"
                );
            }
            let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
            #[allow(unsafe_code)]
            // SAFETY: puts back the default action, which ends the process.
            let restored = unsafe { sigaction(Signal::SIGTERM, &default) };
            if restored.is_ok() {
                let _ = nix::sys::signal::raise(Signal::SIGTERM);
            }
            std::process::exit(143);
        });
    if let Err(error) = watcher {
        tracing::error!("Cannot watch for SIGTERM, a stop may cut a firmware flash short: {error}");
        return;
    }
    let handler = SigAction::new(
        SigHandler::Handler(on_sigterm),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    #[allow(unsafe_code)]
    // SAFETY: the handler only stores to an atomic, which is
    // async-signal-safe, and replaces no handler anything else installed.
    let installed = unsafe { sigaction(Signal::SIGTERM, &handler) };
    if let Err(error) = installed {
        tracing::error!("Cannot catch SIGTERM, a stop may cut a firmware flash short: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Data line as the firmware sends it, with field 17 when given.
    fn line(status: &str, profile: &str, machine_state: Option<&str>) -> String {
        let mut line = format!(
            "Data,0.00,0.00,0.00,S,21.93,{status},{profile},none,0.00,none,0.00,false,0.00,none,0.00,none,0.00"
        );
        if let Some(state) = machine_state {
            line.push(',');
            line.push_str(state);
        }
        line.push('\n');
        line
    }

    fn frame(status: Option<&str>, profile: &str, machine_state: Option<&str>) -> Frame {
        Frame::of(
            &line(status.unwrap_or(""), profile, machine_state),
            status,
            Some(profile),
        )
    }

    /// A profile stage named "idle" or "boot", or one without a name, must
    /// not pass for a machine at rest or in its boot purge: the flash would
    /// reset the ESP32 mid-shot and push the rest of the water through the
    /// puck. Values: the status is the stage name (`EspressoProfileEngine`),
    /// the boot purge reports "boot" with the profile "Bootup", Idle sets
    /// status and profile "idle" (`FikaMachineManager.cpp`), and field 17 is
    /// the machine state (UART contract). Catches: keying on the status alone.
    #[test]
    fn a_frame_is_judged_by_status_profile_and_machine_state() {
        assert_eq!(frame(Some("idle"), "idle", Some("Idle")), Frame::Idle);
        assert_eq!(
            frame(Some("idle"), "idle", None),
            Frame::Idle,
            "a line cut short before field 17"
        );
        assert_eq!(
            frame(Some("idle"), "My Espresso", Some("Brewing")),
            Frame::Busy
        );
        assert_eq!(frame(Some("idle"), "My Espresso", None), Frame::Busy);
        assert_eq!(
            frame(Some("boot"), "Bootup", Some("Unknown")),
            Frame::Booting
        );
        assert_eq!(
            frame(Some("boot"), "My Espresso", Some("Brewing")),
            Frame::Busy
        );
        assert_eq!(frame(Some(""), "My Espresso", Some("Brewing")), Frame::Busy);
        assert_eq!(frame(None, "idle", None), Frame::NoStatus);
        assert_eq!(
            frame(Some("idle"), "idle", Some("MasterCalibration")),
            Frame::Busy,
            "a scale calibration keeps the status idle"
        );
        assert_eq!(
            frame(Some("starting..."), "Init Profile", Some("Idle")),
            Frame::Idle,
            "a status left at starting... over an idle machine"
        );
        assert_eq!(
            frame(Some("click to purge"), "My Espresso", Some("Brewing")),
            Frame::Busy
        );
    }

    /// Firmware from before the stable-weight flag (0.2.x in 2023-2024, 0.3.x
    /// until March 2025) sends no machine state, and the backend reads its
    /// status and profile one field off: its idle frames read as the status
    /// "idle" (its profile name) and the profile "none", its boot frames as
    /// "Bootup" and "none". Judged by those, a machine with such an ESP32
    /// never rests or boots, and the flash it needs most would never start.
    /// It is flashed at once, as before the hold. Values: the Data lines of
    /// `FikaUart.cpp` before the flag (`Data,p,f,w,T,status,profile,...`),
    /// parsed by the reader's `ShotData::from_args`. Catches: holding a
    /// firmware the hold cannot judge.
    #[test]
    fn a_firmware_older_than_the_stable_weight_flag_is_not_held() {
        for line in [
            "Data,0.00,0.00,0.00,92.10,idle,idle,none,0.00,none,0.00,false,0.00\n",
            "Data,0.00,0.00,0.00,92.10,boot,Bootup,none,0.00,none,0.00,false,0.00\n",
            "Data,0.00,0.00,0.00,92.10,click to purge,My Espresso,none,0.00,none,0.00,false,0.00,none,0.00,none,0.00,Brewing\n",
            "Data,0.00,0.00,0.00,92.10,idle,idle\n",
        ] {
            let fields = esp::split_fields(line);
            let shot = esp::ShotData::from_args(&fields[1..])
                .expect("long enough")
                .expect("a frame");
            assert_eq!(
                Frame::of(line, shot.status.as_deref(), shot.profile.as_deref()),
                Frame::NoStatus,
                "{line}"
            );
        }
    }

    fn resting() -> Activity {
        Activity {
            frame: Some(Frame::Idle),
            preheating: false,
        }
    }

    /// A preheat keeps the status "idle", and the reset of a flash would end
    /// it: the user means to brew soon. Values: the preheat time left in
    /// HeaterTimeoutInfo (`Activity::preheating`). Catches: flashing on the
    /// idle frame alone.
    #[test]
    fn a_held_flash_waits_out_a_preheat() {
        let now = Instant::now();
        let mut hold = Hold::new(now);
        let preheat = Activity {
            preheating: true,
            ..resting()
        };
        assert!(!due(&preheat, &mut hold, now));
        assert!(hold.settle, "it was not at rest, so it settles first");
        assert!(!due(
            &resting(),
            &mut hold,
            now + SETTLE - Duration::from_secs(1)
        ));
        assert!(due(&resting(), &mut hold, now + SETTLE * 2));
    }

    /// A machine that rests when the flash is first held flashes at once
    /// (a backend restarted while idle flashes as it always did); one that
    /// was busy waits `SETTLE` of unbroken rest, counted anew after every
    /// busy frame, unless the hold is a day old. Catches: a settle that does
    /// not restart, or a hold that never ends for someone who brews right
    /// after each purge.
    #[test]
    fn the_settle_restarts_after_every_busy_frame_and_ends_after_a_day() {
        let start = Instant::now();
        let mut hold = Hold::new(start);
        assert!(due(&resting(), &mut Hold::new(start), start), "never busy");

        let busy = Activity {
            frame: Some(Frame::Busy),
            ..resting()
        };
        assert!(!due(&busy, &mut hold, start));
        let rest_at = start + Duration::from_secs(10);
        assert!(!due(&resting(), &mut hold, rest_at));
        assert!(!due(&busy, &mut hold, rest_at + Duration::from_secs(100)));
        let again = rest_at + Duration::from_secs(110);
        assert!(!due(&resting(), &mut hold, again));
        assert!(!due(
            &resting(),
            &mut hold,
            again + SETTLE - Duration::from_secs(1)
        ));
        assert!(due(&resting(), &mut hold, again + SETTLE));

        let mut old = Hold::new(start);
        assert!(!due(&busy, &mut old, start + HOLD_LIMIT));
        assert!(due(&resting(), &mut old, start + HOLD_LIMIT));
    }

    /// Before the first Data frame nothing is known, and the defaults say
    /// "idle": a backend restarted at "click to purge" must wait for it. A firmware whose frames never parse is
    /// flashed after `UNKNOWN_LIMIT`, and one that cannot report its status,
    /// or that just reset, at once. Catches: trusting `State`'s defaults, or
    /// never flashing a firmware that cannot report.
    #[test]
    fn unknown_activity_waits_a_moment_and_unreportable_activity_does_not() {
        let start = Instant::now();
        let nothing = Activity::default();
        let mut hold = Hold::new(start);
        assert!(!due(&nothing, &mut hold, start));
        assert!(due(&nothing, &mut hold, start + UNKNOWN_LIMIT));
        for frame in [Frame::NoStatus, Frame::Booting] {
            let activity = Activity {
                frame: Some(frame),
                preheating: true,
            };
            assert!(due(&activity, &mut Hold::new(start), start), "{frame:?}");
        }
    }
}
