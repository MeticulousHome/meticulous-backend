//! App updates that install themselves once the machine rests. The image's
//! installer (`meticulous-app-update`) stages a release of the apps and
//! records what it is doing in a status file; this service starts the
//! installer's apply step for a staged release once the machine has rested
//! a while (idle and no preheat, for `IDLE_SETTLE`) and no platform update
//! waits for its reboot. The installer's run checks again and may defer: the
//! release is then tried again later, and the installer's 03:00 run still
//! tries. The Python backend has no counterpart.
//!
//! Nothing is shown on the Dial, whatever starts the install (this service,
//! 03:00, the boot): no prompt, no notice, no result, so no sound plays and
//! nothing waits on the screen. Any pending notification would also keep a
//! restarted Dial from reaching its home screen, and the installer waits for
//! that screen before it accepts an update. How an install ended reaches
//! hawkBit through the installer's attributes.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::host::{CommandOutput, Host};
use crate::notifications::now_seconds;

/// The unit of the machine image that applies what is staged, with the
/// trigger `idle`: this service starts it once the machine rests, and
/// `POST /update/app/apply` at once.
pub const APPLY_UNIT: &str = "meticulous-app-update@idle.service";
/// How long a staged update that waits (for the machine to rest, for a
/// scheduled reboot to go, for its next try) waits before the next look.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// The calls that only queue work in systemd or ask it something.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a start waits for the run it started to end, to learn whether
/// the installer deferred it. The unit itself may run longer; the run is
/// then still followed through the status and `systemctl is-active`.
const RUN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long the machine must have rested (idle, no preheat) before a staged
/// update starts: a second drink right after the first is not cut off.
const IDLE_SETTLE: Duration = Duration::from_secs(120);
/// The wait before a staged update is tried again after a try that left it
/// staged; it doubles with each try up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(15 * 60);
/// Starts systemd refused before this process stops trying a transaction;
/// 03:00 still tries.
const START_FAILURES_MAX: u32 = 3;
/// A `blocked` this much older than the start of a run is still that run's:
/// the installer's clock and this one are read at different moments.
const BLOCK_TOLERANCE_SECONDS: f64 = 2.0;
/// The installer's `blocked.reason` when it cannot write its journal. Trying
/// again soon does not clear that, so only 03:00 tries again.
const JOURNAL_UNWRITABLE: &str = "journal_unwritable";

mod state {
    pub const NONE: &str = "none";
    pub const STAGED: &str = "staged";
}

/// The installer's status file as read: `None` when it is missing, unreadable
/// or not a JSON object, which all mean "nothing staged". Only the fields
/// this service needs are read, so a newer installer can add or leave out
/// the others.
struct Status {
    object: Option<Map<String, Value>>,
}

impl Status {
    fn read(path: &Path) -> Status {
        let object = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(object)) => Some(object),
                Ok(_) => {
                    tracing::warn!("{} is not a JSON object", path.display());
                    None
                }
                Err(error) => {
                    tracing::warn!("Cannot parse {}: {error}", path.display());
                    None
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!("Cannot read {}: {error}", path.display());
                None
            }
        };
        Status { object }
    }

    fn state(&self) -> &str {
        self.object
            .as_ref()
            .and_then(|object| object.get("state"))
            .and_then(Value::as_str)
            .unwrap_or(state::NONE)
    }

    /// The id of the transaction waiting for a trigger, if that is what the
    /// status shows.
    fn staged(&self) -> Option<String> {
        if self.state() != state::STAGED {
            return None;
        }
        let tx = self.object.as_ref()?.get("transaction")?.as_object()?;
        let id = tx.get("id")?.as_str()?;
        (!id.is_empty()).then(|| id.to_string())
    }

    /// What the installer's last run found in its way, and when (seconds
    /// since the epoch).
    fn blocked(&self) -> Option<(String, f64)> {
        let blocked = self.object.as_ref()?.get("blocked")?.as_object()?;
        let reason = blocked.get("reason")?.as_str()?.to_string();
        Some((reason, blocked.get("at")?.as_f64()?))
    }
}

/// Why an apply was not started.
#[derive(Debug, Clone, PartialEq)]
pub enum ApplyError {
    NotStaged,
    Busy,
    RebootScheduled,
    /// systemd did not take the start job.
    Systemctl(String),
}

impl ApplyError {
    /// A conflict with the machine's state, or a failure of the host.
    pub fn status_code(&self) -> u16 {
        match self {
            ApplyError::Systemctl(_) => 500,
            _ => 409,
        }
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::NotStaged => f.write_str("no update is staged"),
            ApplyError::Busy => f.write_str("machine is busy"),
            ApplyError::RebootScheduled => {
                f.write_str("a platform update is waiting for its reboot")
            }
            ApplyError::Systemctl(error) => f.write_str(error),
        }
    }
}

/// What the wait for a rested machine asks for, done off `evaluate`.
#[derive(Debug, Clone, PartialEq)]
enum Work {
    /// Start the apply unit for this staged transaction and wait for its run.
    Apply(String),
    /// A run outlived `RUN_TIMEOUT`: see whether it has ended.
    Check(String),
}

/// How the apply unit's run, waited for, ended.
enum Run {
    Ended,
    Failed(String),
    TimedOut,
}

/// The apply run of a transaction this process started and has not seen
/// end.
struct InFlight {
    transaction: String,
    /// The run outlived `RUN_TIMEOUT`: nobody waits for it any more.
    timed_out: bool,
}

/// When a staged transaction is tried again after a try that left it
/// staged.
struct Retry {
    transaction: String,
    /// `None`: as soon as the machine rests.
    next_at: Option<Instant>,
    spacing: Duration,
    start_failures: u32,
    given_up: bool,
}

/// The waits before a start, shorter in tests.
#[derive(Debug, Clone, Copy)]
struct Timing {
    idle_settle: Duration,
    retry_first: Duration,
    retry_max: Duration,
}

/// Whether the machine rests (`Machine::is_idle`, no preheat) and for how
/// long (`Machine::idle_for`).
type IdleProbe = Arc<dyn Fn() -> (bool, Option<Duration>) + Send + Sync>;

struct State {
    queue: VecDeque<Work>,
    /// A staged transaction waits for the machine to rest, for a scheduled
    /// reboot to go or for its next try.
    waiting: bool,
    /// The machine's rest, once the machine exists.
    idle: Option<IdleProbe>,
    in_flight: Option<InFlight>,
    retry: Option<Retry>,
    timing: Timing,
}

impl State {
    /// The next try of a staged transaction comes later, a little later
    /// each time.
    fn back_off(&mut self, transaction: &str, failed_start: bool, give_up: bool) {
        let timing = self.timing;
        if self
            .retry
            .as_ref()
            .is_some_and(|retry| retry.transaction != transaction)
        {
            self.retry = None;
        }
        let retry = self.retry.get_or_insert_with(|| Retry {
            transaction: transaction.to_string(),
            next_at: None,
            spacing: Duration::ZERO,
            start_failures: 0,
            given_up: false,
        });
        retry.spacing = if retry.spacing.is_zero() {
            timing.retry_first
        } else {
            (retry.spacing * 2).min(timing.retry_max)
        };
        retry.next_at = Some(Instant::now() + retry.spacing);
        if failed_start {
            retry.start_failures += 1;
        }
        if give_up || retry.start_failures >= START_FAILURES_MAX {
            retry.given_up = true;
            tracing::warn!(
                "App update {transaction} is no longer tried while the machine rests, it installs at 03:00"
            );
        }
    }
}

pub struct AppUpdate {
    status_file: PathBuf,
    scheduled_shutdown: PathBuf,
    host: Arc<Host>,
    state: Mutex<State>,
    /// One evaluation at a time: D-Bus events, the poll and the start of the
    /// backend can all ask for one.
    evaluating: Mutex<()>,
    /// One piece of queued work at a time.
    working: Mutex<()>,
}

impl AppUpdate {
    pub fn new(
        status_file: PathBuf,
        scheduled_shutdown: PathBuf,
        host: Arc<Host>,
    ) -> Arc<AppUpdate> {
        Arc::new(AppUpdate {
            status_file,
            scheduled_shutdown,
            host,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                waiting: false,
                idle: None,
                in_flight: None,
                retry: None,
                timing: Timing {
                    idle_settle: IDLE_SETTLE,
                    retry_first: RETRY_FIRST,
                    retry_max: RETRY_MAX,
                },
            }),
            evaluating: Mutex::new(()),
            working: Mutex::new(()),
        })
    }

    /// Let the service ask the machine whether it rests. Until then it
    /// counts as busy: nothing is started.
    pub fn attach(&self, app: &Arc<App>) {
        let app = Arc::downgrade(app);
        self.state.lock().idle = Some(Arc::new(move || match app.upgrade() {
            Some(app) => {
                // A preheat keeps the status idle, but the user is about to
                // brew.
                let rests = app.machine.is_idle() && !app.machine.preheating();
                (rests, app.machine.idle_for().filter(|_| rests))
            }
            None => (false, None),
        }));
    }

    /// At backend start: look at what the installer left, then keep looking
    /// while a staged update waits.
    pub fn init(self: &Arc<Self>, app: &Arc<App>) {
        self.attach(app);
        self.start_polling(POLL_INTERVAL);
    }

    fn start_polling(self: &Arc<Self>, every: Duration) {
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut first = true;
            loop {
                let Some(service) = Weak::upgrade(&service) else {
                    return;
                };
                let look = move || {
                    if first {
                        service.evaluate();
                    } else {
                        service.poll();
                    }
                };
                // Reading the status file stays off the runtime.
                if tokio::task::spawn_blocking(look).await.is_err() {
                    tracing::error!("App update evaluation panicked");
                }
                first = false;
                tokio::time::sleep(every).await;
            }
        });
    }

    /// Evaluate again only while a staged update waits.
    pub fn poll(self: &Arc<Self>) {
        if self.state.lock().waiting {
            self.evaluate();
        }
    }

    /// The installer reported something, or RAUC ended a run: what kept a
    /// staged update from installing may have gone, so it does not wait for
    /// its next try.
    pub fn on_event(self: &Arc<Self>) {
        if let Some(retry) = self.state.lock().retry.as_mut() {
            retry.next_at = None;
        }
        self.evaluate();
    }

    fn rest(&self) -> (bool, Option<Duration>) {
        let probe = self.state.lock().idle.clone();
        probe.map_or((false, None), |idle| idle())
    }

    fn machine_rests(&self) -> bool {
        self.rest().0
    }

    /// A platform update that waits for its reboot: the installer does not
    /// apply app updates until then, so nothing is started.
    fn reboot_scheduled(&self) -> bool {
        self.scheduled_shutdown.exists()
    }

    /// Read the status again and start what is staged once the machine
    /// rests. It only queues work, never runs it: the work may take minutes.
    pub fn evaluate(self: &Arc<Self>) {
        let _one_at_a_time = self.evaluating.lock();
        let staged = Status::read(&self.status_file).staged();
        {
            // What this process knows about a transaction that is no longer
            // staged (installed, refused, replaced) goes with it.
            let mut state = self.state.lock();
            let gone = |transaction: &String| staged.as_ref() != Some(transaction);
            if state
                .in_flight
                .as_ref()
                .is_some_and(|run| run.timed_out && gone(&run.transaction))
            {
                state.in_flight = None;
            }
            if state
                .retry
                .as_ref()
                .is_some_and(|retry| gone(&retry.transaction))
            {
                state.retry = None;
            }
        }

        let mut waiting = false;
        if let Some(transaction) = &staged {
            waiting |= self.start_when_rested(transaction);
            waiting |= self.check_late_run(transaction);
        }
        self.state.lock().waiting = waiting;
    }

    /// Queue the start of the staged transaction once the machine has
    /// rested for `IDLE_SETTLE`, no reboot is scheduled and the wait after
    /// the last try is over. Whether to keep looking.
    fn start_when_rested(self: &Arc<Self>, transaction: &str) -> bool {
        let reboot = self.reboot_scheduled();
        let (_, rested) = self.rest();
        {
            let mut state = self.state.lock();
            if state.in_flight.is_some() {
                return true;
            }
            let retry = state
                .retry
                .as_ref()
                .filter(|retry| retry.transaction == transaction);
            if retry.is_some_and(|retry| retry.given_up) {
                return false;
            }
            let due = retry
                .and_then(|retry| retry.next_at)
                .is_none_or(|at| Instant::now() >= at);
            let settled = rested.is_some_and(|rested| rested >= state.timing.idle_settle);
            if reboot || !due || !settled {
                return true;
            }
            state.in_flight = Some(InFlight {
                transaction: transaction.to_string(),
                timed_out: false,
            });
            state.queue.push_back(Work::Apply(transaction.to_string()));
        }
        tracing::info!("App update {transaction} is staged and the machine rests, installing it");
        self.spawn_work();
        true
    }

    /// A run that outlived `RUN_TIMEOUT` keeps the transaction from
    /// starting again until systemd says it ended. Whether to keep looking.
    fn check_late_run(self: &Arc<Self>, transaction: &str) -> bool {
        {
            let mut state = self.state.lock();
            let late = state
                .in_flight
                .as_ref()
                .is_some_and(|run| run.timed_out && run.transaction == transaction);
            if !late {
                return false;
            }
            let check = Work::Check(transaction.to_string());
            if state.queue.contains(&check) {
                return true;
            }
            state.queue.push_back(check);
        }
        self.spawn_work();
        true
    }

    /// Run the queue on a thread of its own.
    fn spawn_work(self: &Arc<Self>) {
        let service = self.clone();
        let run = move || service.run_queued();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(run)),
            Err(_) => {
                if let Err(error) = std::thread::Builder::new()
                    .name("AppUpdate".into())
                    .spawn(run)
                {
                    tracing::error!("Cannot handle the app update work: {error}");
                }
            }
        }
    }

    fn next_work(&self) -> Option<Work> {
        self.state.lock().queue.pop_front()
    }

    /// Do the queued work. Safe to call at any time: it returns once the
    /// queue is empty and nothing is being worked on.
    pub fn run_queued(self: &Arc<Self>) {
        let _one_at_a_time = self.working.lock();
        while let Some(work) = self.next_work() {
            match work {
                Work::Apply(transaction) => self.install(&transaction),
                Work::Check(transaction) => {
                    if !self.unit_running() {
                        let mut state = self.state.lock();
                        if state
                            .in_flight
                            .as_ref()
                            .is_some_and(|run| run.transaction == transaction)
                        {
                            tracing::info!("The late run of app update {transaction} ended");
                            state.in_flight = None;
                        }
                    }
                }
            }
        }
    }

    /// Start the apply unit for a staged transaction and wait for its run.
    /// A run that left it staged is tried again later, a little later each
    /// time.
    fn install(self: &Arc<Self>, transaction: &str) {
        self.state.lock().in_flight = Some(InFlight {
            transaction: transaction.to_string(),
            timed_out: false,
        });
        let started_at = now_seconds();
        let run = self.checked(Some(transaction)).map(|_| self.run_unit());
        match &run {
            Err(error) => tracing::info!("App update {transaction} was not started: {error}"),
            Ok(Run::Failed(error)) => tracing::warn!("App update {transaction}: {error}"),
            Ok(Run::Ended | Run::TimedOut) => {}
        }
        let status = Status::read(&self.status_file);
        // Installed, refused or replaced: the installer reports how it ended
        // to hawkBit, and there is no next try.
        let staged = status.staged().as_deref() == Some(transaction);
        let mut give_up = false;
        if staged {
            // The reason the run that just ended left it staged, if it was
            // this run that wrote it.
            let deferred = status
                .blocked()
                .filter(|(_, at)| *at >= started_at - BLOCK_TOLERANCE_SECONDS)
                .map(|(reason, _)| reason);
            match &deferred {
                Some(reason) => {
                    tracing::info!("App update {transaction} still has to wait: {reason}");
                }
                None if matches!(run, Ok(Run::Ended)) => {
                    tracing::info!(
                        "App update {transaction} is still staged, another run is at work"
                    );
                }
                None => {}
            }
            give_up = deferred.as_deref() == Some(JOURNAL_UNWRITABLE);
        }
        // The run ends here and the next try is set under the same lock: a
        // look in between would find no run and a try that is due, and start
        // the update again at once.
        let mut state = self.state.lock();
        if !matches!(run, Ok(Run::TimedOut)) {
            state.in_flight = None;
        } else if let Some(in_flight) = state.in_flight.as_mut() {
            in_flight.timed_out = true;
        }
        if staged {
            state.back_off(transaction, matches!(run, Ok(Run::Failed(_))), give_up);
        }
    }

    /// Whether the staged transaction can be applied now, and its id.
    fn ready(&self, status: &Status) -> Result<String, ApplyError> {
        let Some(transaction) = status.staged() else {
            return Err(ApplyError::NotStaged);
        };
        if !self.machine_rests() {
            return Err(ApplyError::Busy);
        }
        if self.reboot_scheduled() {
            return Err(ApplyError::RebootScheduled);
        }
        Ok(transaction)
    }

    /// `GET /update/app`: the installer's status as it wrote it, plus whether
    /// an apply would be started now.
    pub fn snapshot(&self) -> Value {
        let status = Status::read(&self.status_file);
        let can_apply = self.ready(&status).is_ok();
        let mut object = status.object.unwrap_or_else(|| {
            let mut none = Map::new();
            none.insert("schema".into(), json!(1));
            none.insert("state".into(), json!(state::NONE));
            none.insert("transaction".into(), Value::Null);
            none.insert("blocked".into(), Value::Null);
            none
        });
        object.insert("can_apply".into(), Value::Bool(can_apply));
        Value::Object(object)
    }

    /// `POST /update/app/apply`: start the installer's apply step for what is
    /// staged, now, without the rest the service waits for on its own; the
    /// id of that transaction. What the installer last found in its way is
    /// not a reason to refuse: its run decides. Nothing waits for the run
    /// and nothing is shown: the client reads the status.
    pub fn apply(&self) -> Result<String, ApplyError> {
        let transaction = self.checked(None)?;
        self.systemctl(&["systemctl", "--no-block", "start", APPLY_UNIT])
            .map_err(ApplyError::Systemctl)?;
        tracing::info!("App update {transaction}: started {APPLY_UNIT}");
        Ok(transaction)
    }

    /// Whether the staged transaction can be applied now, and the unit
    /// ready to start for it. `only` is the transaction the service decided
    /// to install: it never starts the install of another one that was
    /// staged meanwhile, which gets its own look.
    fn checked(&self, only: Option<&str>) -> Result<String, ApplyError> {
        let status = Status::read(&self.status_file);
        let transaction = self.ready(&status)?;
        if only.is_some_and(|only| only != transaction) {
            return Err(ApplyError::NotStaged);
        }
        // The unit gives up after a few failed starts in a row; every start
        // here gets a fresh count. A unit that never ran has nothing to
        // reset and systemctl says so with an error, which is not a reason
        // to stop here.
        let reset = ["systemctl", "reset-failed", APPLY_UNIT];
        if let Err(error) = self.systemctl(&reset) {
            tracing::debug!("{}: {error}", reset.join(" "));
        }
        Ok(transaction)
    }

    /// Start the apply unit and wait for its run: the unit is a oneshot,
    /// so `systemctl start` returns when the run ends. A run that defers
    /// writes `blocked` and says nothing else.
    fn run_unit(&self) -> Run {
        let argv = ["systemctl", "start", APPLY_UNIT];
        tracing::info!("Starting {APPLY_UNIT}, waiting for its run");
        match self.host.run_with_timeout(&argv, RUN_TIMEOUT) {
            Ok(output) if output.success() => Run::Ended,
            Ok(output) => Run::Failed(failure(&argv, &output)),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                tracing::warn!("{APPLY_UNIT} still runs after {RUN_TIMEOUT:?}");
                Run::TimedOut
            }
            Err(error) => Run::Failed(format!("{}: {error}", argv.join(" "))),
        }
    }

    /// Whether the apply unit is running or about to run again. An answer
    /// systemctl cannot give counts as no.
    fn unit_running(&self) -> bool {
        let argv = ["systemctl", "is-active", APPLY_UNIT];
        match self.host.run_with_timeout(&argv, SYSTEMCTL_TIMEOUT) {
            // is-active exits non-zero for anything but active.
            Ok(output) => matches!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "active" | "activating" | "deactivating" | "reloading"
            ),
            Err(error) => {
                tracing::warn!("{}: {error}", argv.join(" "));
                false
            }
        }
    }

    fn systemctl(&self, argv: &[&str]) -> Result<(), String> {
        match self.host.run_with_timeout(argv, SYSTEMCTL_TIMEOUT) {
            Ok(output) if output.success() => Ok(()),
            Ok(output) => Err(failure(argv, &output)),
            Err(error) => Err(format!("{}: {error}", argv.join(" "))),
        }
    }

    /// Shorter waits for the tests.
    #[cfg(test)]
    fn set_timing(&self, idle_settle: Duration, retry_first: Duration) {
        let mut state = self.state.lock();
        state.timing.idle_settle = idle_settle;
        state.timing.retry_first = retry_first;
    }
}

/// What systemctl wrote, or its exit status when it wrote nothing.
fn failure(argv: &[&str], output: &CommandOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        format!("{} exited with {}", argv.join(" "), output.returncode())
    } else {
        stderr
    }
}

/// The installer's status file as the machine image writes it, and a
/// machine that rested, for tests.
#[cfg(test)]
pub mod fixtures {
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use crate::app::App;

    pub const TRANSACTION: &str = "7-3fa9c1d2e4b6";
    pub const RELEASE: &str = "2026M1603-nightly";

    /// A release waiting for a trigger.
    pub fn staged(transaction: &str, release: &str) -> Value {
        json!({
            "schema": 1, "updated_at": 1765076400, "slot": "A",
            "capable": true,
            "platform": "2026M1601-nightly",
            "release": "2026M1602-nightly", "release_match": true,
            "state": "staged", "step": null,
            "blocked": null,
            "transaction": {
                "id": transaction, "origin": "usb", "trigger": null,
                "from_release": "2026M1602-nightly", "to_release": release,
                "changes": [{
                    "package": "meticulous-backend",
                    "from": "1.0.0+g1a2b3c4d",
                    "to": "1.0.1+g0a1b2c3d",
                }],
                "restarts": ["meticulous-backend.service", "meticulous-dial.service"],
                "firmware": {"changed": false, "result": null},
                "smoke": {"status": null, "failed_checks": []},
                "staged_at": 1765076400, "started_at": null, "finished_at": null,
                "error": null,
            },
        })
    }

    /// The same transaction after a run with `trigger` claimed it and it
    /// reached `state`, `finished_at` being set for a terminal one.
    pub fn claimed(
        transaction: &str,
        release: &str,
        state: &str,
        trigger: &str,
        finished_at: Option<f64>,
    ) -> Value {
        let mut status = staged(transaction, release);
        status["state"] = json!(state);
        status["transaction"]["trigger"] = json!(trigger);
        status["transaction"]["started_at"] = json!(1765076460);
        status["transaction"]["finished_at"] = json!(finished_at);
        status
    }

    pub fn write_status(app: &App, status: &Value) {
        let path = &app.env.paths.system.app_update_status;
        std::fs::create_dir_all(path.parent().expect("parent")).expect("status directory");
        std::fs::write(path, status.to_string()).expect("status file");
    }

    /// The ESP reports idle from now on, with no preheat, and the rest a
    /// staged update waits for (`IDLE_SETTLE`) is shortened to nothing; a
    /// try that leaves the update staged is followed by the next one
    /// `retry_first` later.
    pub fn rested(app: &App, retry_first: Duration) {
        {
            let mut state = app.machine.state.lock();
            state.is_idle = true;
            state.set_preheating(false);
            state.idle_since = Some(Instant::now());
        }
        app.app_update.set_timing(Duration::ZERO, retry_first);
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{RELEASE, TRANSACTION, claimed, rested, staged, write_status};
    use super::*;
    use crate::dbus_monitor::{DValue, DbusEvent};
    use crate::host::fake::FakeRunner;
    use crate::testing::{app, call, json};

    /// An app with a recording host and the machine known to the service,
    /// as after `init` but without the poll.
    fn prepared() -> (tempfile::TempDir, Arc<App>, Arc<FakeRunner>) {
        let (dir, app) = app();
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        app.app_update.attach(&app);
        (dir, app, runner)
    }

    /// The two commands the route starts the image's apply unit with, for
    /// the trigger `idle` (`meticulous-app-update@.service`, instance
    /// `idle`): the start does not wait for the run.
    fn apply_commands() -> Vec<Vec<String>> {
        [
            vec![
                "systemctl",
                "reset-failed",
                "meticulous-app-update@idle.service",
            ],
            vec![
                "systemctl",
                "--no-block",
                "start",
                "meticulous-app-update@idle.service",
            ],
        ]
        .into_iter()
        .map(|argv| argv.into_iter().map(str::to_string).collect())
        .collect()
    }

    /// The commands the service starts the same unit with once the machine
    /// rests: the start waits for the run, so the service can read what the
    /// run left (`run_unit`).
    fn install_commands() -> Vec<Vec<String>> {
        [
            vec![
                "systemctl",
                "reset-failed",
                "meticulous-app-update@idle.service",
            ],
            vec!["systemctl", "start", "meticulous-app-update@idle.service"],
        ]
        .into_iter()
        .map(|argv| argv.into_iter().map(str::to_string).collect())
        .collect()
    }

    fn now() -> f64 {
        now_seconds()
    }

    fn set_idle(app: &App, idle: bool) {
        app.machine.state.lock().is_idle = idle;
    }

    /// What a HeaterTimeoutInfo with or without preheat time left does.
    fn set_preheating(app: &App, preheating: bool) {
        app.machine.state.lock().set_preheating(preheating);
    }

    fn schedule_reboot(app: &App) {
        let scheduled = &app.env.paths.system.scheduled_shutdown;
        std::fs::create_dir_all(scheduled.parent().expect("parent")).expect("directory");
        std::fs::write(scheduled, "USEC=1\nMODE=reboot\n").expect("scheduled");
    }

    /// Evaluate as an installer event does, then let the queued work finish.
    fn look(app: &Arc<App>) {
        app.app_update.evaluate();
        app.app_update.run_queued();
    }

    /// The same through the poll, which only looks while an update waits.
    fn poll(app: &Arc<App>) {
        app.app_update.poll();
        app.app_update.run_queued();
    }

    fn app_update_event(event: &str) -> DbusEvent {
        DbusEvent::new(
            "com.Meticulous.Handler.AppUpdate",
            "StateChanged",
            vec![DValue::Str(event.into())],
        )
    }

    /// Nobody is asked any more: a staged release installs by itself, but
    /// only once the machine has rested (`IDLE_SETTLE`): never before the
    /// ESP's first idle status, never right after a shot, where a second
    /// drink would be cut off. The unit is the image's
    /// `meticulous-app-update@.service` with the trigger `idle`; a try that
    /// leaves the update staged is not repeated at once (`RETRY_FIRST`).
    #[tokio::test]
    async fn a_staged_update_starts_once_the_machine_has_rested() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        look(&app);
        assert!(runner.argvs().is_empty(), "the ESP has not said it is idle");

        app.machine.state.lock().idle_since = Some(Instant::now());
        poll(&app);
        assert!(
            runner.argvs().is_empty(),
            "rested for less than IDLE_SETTLE"
        );

        app.machine.state.lock().idle_since = Some(Instant::now() - IDLE_SETTLE);
        poll(&app);
        assert_eq!(runner.argvs(), install_commands());
        poll(&app);
        assert_eq!(runner.argvs(), install_commands(), "the next try waits");
    }

    /// A preheat keeps the ESP's status idle, but the user is about to
    /// brew: nothing starts during one, and after it the machine has to rest
    /// `IDLE_SETTLE` again (`State::set_preheating`), however long it was
    /// idle before. `can_apply` says no meanwhile. Catches: the idle status
    /// alone deciding, or an update that starts the moment a preheat ends.
    #[tokio::test]
    async fn a_preheat_keeps_it_from_starting() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.machine.state.lock().idle_since =
            Some(Instant::now() - IDLE_SETTLE - Duration::from_secs(1));
        set_preheating(&app, true);
        look(&app);
        poll(&app);
        assert!(runner.argvs().is_empty(), "preheating");
        assert_eq!(app.app_update.snapshot()["can_apply"], json!(false));

        set_preheating(&app, false);
        poll(&app);
        assert!(runner.argvs().is_empty(), "the rest starts when it ends");
        assert_eq!(app.app_update.snapshot()["can_apply"], json!(true));

        rested(&app, RETRY_FIRST);
        poll(&app);
        assert_eq!(runner.argvs(), install_commands());
    }

    /// The user is never notified about an app update: not when it is
    /// staged, not when its run defers, not however it ends, whatever
    /// started it. A notification plays a sound, at night too, and keeps a
    /// restarted Dial from its home screen. The ends are the installer's
    /// terminal states. Catches: any prompt, notice or result coming back.
    #[tokio::test]
    async fn an_app_update_never_notifies() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.dbus.dispatch(&app_update_event("staged"));
        defers(&app, &systemd, "machine_busy");
        rested(&app, Duration::ZERO);
        look(&app);
        look(&app);
        assert_eq!(systemd.starts(), 2, "deferred, then tried again");

        for trigger in ["idle", "timer", "boot", "manual"] {
            for state in ["applied", "rolled_back", "failed", "refused"] {
                let mut status = claimed(TRANSACTION, RELEASE, state, trigger, Some(now()));
                if state == "refused" {
                    status["transaction"]["error"] = json!({
                        "code": 24, "reason": "no_space",
                        "message": "Not enough free space.", "step": "prepare",
                    });
                }
                write_status(&app, &status);
                app.dbus.dispatch(&app_update_event(state));
                look(&app);
            }
        }
        assert_eq!(systemd.starts(), 2, "an end starts nothing");
        assert!(app.notifications.all().is_empty());
        assert!(app.sounds.events.lock().is_empty());
        assert!(
            !app.sio
                .emitted()
                .iter()
                .any(|event| event.event == "notification")
        );
    }

    /// Only `staged` is something to install, and a status this backend
    /// cannot read (missing, truncated, another shape, a state a newer
    /// installer added) must not break it or start anything, however long
    /// the machine has rested.
    #[tokio::test]
    async fn only_a_staged_transaction_starts_anything() {
        let (_dir, app, runner) = prepared();
        rested(&app, Duration::ZERO);
        look(&app);
        let path = app.env.paths.system.app_update_status.clone();
        for status in [
            claimed(TRANSACTION, RELEASE, "applying", "timer", None),
            claimed(TRANSACTION, RELEASE, "verifying", "boot", None),
            claimed(TRANSACTION, RELEASE, "applied", "idle", Some(now())),
            claimed(TRANSACTION, RELEASE, "not-invented-yet", "timer", None),
            json!({"schema": 1, "state": "none", "transaction": null}),
            json!({"schema": 1, "state": "staged", "transaction": null}),
            json!({"schema": 1, "state": "staged", "transaction": {"to_release": RELEASE}}),
            json!({"schema": 1, "state": "staged", "transaction": {"id": ""}}),
            json!(["staged"]),
        ] {
            write_status(&app, &status);
            look(&app);
        }
        std::fs::write(&path, "{\"state\": \"sta").expect("truncated");
        look(&app);
        assert!(runner.argvs().is_empty());
        assert!(app.notifications.all().is_empty());
    }

    /// A backend that has not been told about the machine yet (a signal
    /// arriving during start) must not start anything: it cannot know that
    /// no shot is running.
    #[tokio::test]
    async fn nothing_starts_before_the_machine_is_known() {
        let (_dir, app) = app();
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, Duration::ZERO);
        look(&app);
        assert!(runner.argvs().is_empty());
        assert_eq!(app.app_update.apply(), Err(ApplyError::Busy));
    }

    /// The poll must not re-read the status every 15 s for the whole life of
    /// the backend: once nothing waits, `poll` does nothing, even if the file
    /// changes without an event.
    #[tokio::test]
    async fn the_poll_only_runs_while_an_update_waits() {
        let (_dir, app, runner) = prepared();
        rested(&app, Duration::ZERO);
        look(&app);
        write_status(&app, &staged(TRANSACTION, RELEASE));
        poll(&app);
        assert!(runner.argvs().is_empty());
        look(&app);
        assert_eq!(runner.argvs(), install_commands());
    }

    /// While a platform update waits for its reboot the installer defers app
    /// updates, and the reboot boots the other slot, where this transaction
    /// does not exist: nothing starts. The condition is systemd's
    /// scheduled-shutdown file; the poll starts it once the file is gone.
    #[tokio::test]
    async fn a_scheduled_reboot_keeps_it_from_starting() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, Duration::ZERO);
        schedule_reboot(&app);
        look(&app);
        poll(&app);
        assert!(runner.argvs().is_empty());

        std::fs::remove_file(&app.env.paths.system.scheduled_shutdown).expect("reboot cancelled");
        poll(&app);
        assert_eq!(runner.argvs(), install_commands());
    }

    async fn wait_for_start(runner: &FakeRunner) -> bool {
        for _ in 0..500 {
            if runner.argvs() == install_commands() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// An update staged while the backend was down (a USB stick during a
    /// restart, a stage right before the nightly restart) must still be
    /// installed: `init` evaluates at start, without waiting for an event.
    #[tokio::test]
    async fn init_installs_what_is_already_staged() {
        let (_dir, app) = app();
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, RETRY_FIRST);
        app.app_update.init(&app);
        assert!(wait_for_start(&runner).await);
    }

    /// No installer event follows the end of a shot, so without the poll an
    /// update staged during one would never be installed.
    #[tokio::test]
    async fn the_poll_starts_it_once_the_machine_rests() {
        let (_dir, app) = app();
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, RETRY_FIRST);
        set_idle(&app, false);
        app.app_update.attach(&app);
        app.app_update.start_polling(Duration::from_millis(10));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(runner.argvs().is_empty());
        set_idle(&app, true);
        assert!(wait_for_start(&runner).await);
    }

    const STATUS_ROUTE: &str = "/api/v1/update/app";
    const APPLY_ROUTE: &str = "/api/v1/update/app/apply";

    /// A machine whose image has no installer, or that never staged
    /// anything, has no status file. A client must get the documented
    /// "nothing" (`snapshot`'s fallback, without a `capable` key: the backend
    /// cannot know it), not a 404 or a 500.
    #[tokio::test]
    async fn the_status_route_says_none_without_a_status_file() {
        let (_dir, app, _runner) = prepared();
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(reply.status_code(), 200);
        assert_eq!(
            json(&reply),
            json!({
                "schema": 1, "state": "none", "transaction": null,
                "blocked": null, "can_apply": false,
            })
        );
    }

    /// The route passes the installer's status on as written, fields this
    /// backend does not know included, so a client keeps working when the
    /// installer adds one. `can_apply` is `ready`'s three conditions: staged,
    /// the machine rests (`Machine::is_idle()` and no preheat), no scheduled
    /// reboot. What the installer's last run found in its way (`blocked`) is
    /// not one of them.
    #[tokio::test]
    async fn the_status_route_passes_the_status_on_and_adds_can_apply() {
        let (_dir, app, _runner) = prepared();
        let mut status = staged(TRANSACTION, RELEASE);
        status["blocked"] = json!({"reason": "rauc_busy", "at": 1765076460});
        status["added_by_a_newer_installer"] = json!({"x": [1, 2]});
        write_status(&app, &status);

        let mut expected = status.clone();
        expected["can_apply"] = json!(true);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(reply.status_code(), 200);
        assert_eq!(json(&reply), expected);

        set_idle(&app, false);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(json(&reply)["can_apply"], json!(false));
        set_idle(&app, true);

        set_preheating(&app, true);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(json(&reply)["can_apply"], json!(false));
        set_preheating(&app, false);

        schedule_reboot(&app);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(json(&reply)["can_apply"], json!(false));
        std::fs::remove_file(&app.env.paths.system.scheduled_shutdown).expect("reboot done");

        let running = claimed(TRANSACTION, RELEASE, "verifying", "idle", None);
        write_status(&app, &running);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        let mut expected = running;
        expected["can_apply"] = json!(false);
        assert_eq!(json(&reply), expected);
    }

    /// The app's way to install now: the route starts the image's apply
    /// unit for the trigger `idle` with the two commands of `apply`, answers
    /// 202 with the transaction it started, and does not refuse because the
    /// installer's last run was blocked (that run decides again).
    #[tokio::test]
    async fn the_apply_route_starts_the_apply_unit() {
        let (_dir, app, runner) = prepared();
        let mut status = staged(TRANSACTION, RELEASE);
        status["blocked"] = json!({"reason": "usb_update", "at": 1765076460});
        write_status(&app, &status);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 202);
        assert_eq!(
            json(&reply),
            json!({"status": "started", "transaction": TRANSACTION})
        );
        assert_eq!(runner.argvs(), apply_commands());
    }

    /// An apply must not start in the middle of a shot or a preheat, before
    /// a platform update's reboot or with nothing staged; each case answers
    /// 409 with `ApplyError`'s text and runs nothing.
    #[tokio::test]
    async fn the_apply_route_refuses_what_cannot_start() {
        let (_dir, app, runner) = prepared();
        let refusal = |reply: &crate::http::Reply| (reply.status_code(), json(reply));
        let expected = |error: &str| (409, json!({"status": "error", "error": error}));

        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(refusal(&reply), expected("no update is staged"));

        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applying", "timer", None),
        );
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(refusal(&reply), expected("no update is staged"));

        write_status(&app, &staged(TRANSACTION, RELEASE));
        set_idle(&app, false);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(refusal(&reply), expected("machine is busy"));
        set_idle(&app, true);

        set_preheating(&app, true);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(refusal(&reply), expected("machine is busy"));
        set_preheating(&app, false);

        schedule_reboot(&app);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(
            refusal(&reply),
            expected("a platform update is waiting for its reboot")
        );
        assert!(runner.argvs().is_empty());
    }

    /// When systemd does not take the start job (an image without the unit),
    /// the client must hear it instead of a 202 for an install that never
    /// runs: 500 with what systemctl wrote, or its exit status when it wrote
    /// nothing (`AppUpdate::systemctl`).
    #[tokio::test]
    async fn the_apply_route_reports_a_start_systemd_refused() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        runner.answer(
            "systemctl",
            crate::host::CommandOutput {
                status: Some(5),
                stderr: b"Failed to start meticulous-app-update@idle.service: Unit not found.\n"
                    .to_vec(),
                ..Default::default()
            },
        );
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 500);
        assert_eq!(
            json(&reply),
            json!({
                "status": "error",
                "error": "Failed to start meticulous-app-update@idle.service: Unit not found.",
            })
        );

        runner.exit_with("systemctl", 1);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 500);
        assert_eq!(
            json(&reply)["error"],
            "systemctl --no-block start meticulous-app-update@idle.service exited with 1"
        );
    }

    /// The app's route installs now: it does not wait for the rest the
    /// service waits for on its own (`IDLE_SETTLE`) nor for the run, and
    /// neither a refusal nor a run that defers puts anything on the Dial.
    #[tokio::test]
    async fn the_apply_route_does_not_wait_and_shows_nothing() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        set_idle(&app, false);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 409);
        set_idle(&app, true);
        app.machine.state.lock().idle_since = Some(Instant::now());
        write_status(&app, &blocked("machine_busy", now()));
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 202);
        look(&app);
        assert_eq!(runner.argvs(), apply_commands());
        assert!(app.notifications.all().is_empty());
    }

    /// A host where `reset-failed` fails and everything else works: what
    /// systemd does for a unit instance that never ran.
    struct ResetFails(FakeRunner);

    impl crate::host::CommandRunner for ResetFails {
        fn run(
            &self,
            argv: &[&str],
            stdin: Option<&[u8]>,
        ) -> std::io::Result<crate::host::CommandOutput> {
            let output = self.0.run(argv, stdin)?;
            if argv.get(1) == Some(&"reset-failed") {
                return Ok(crate::host::CommandOutput {
                    status: Some(1),
                    stderr: b"Failed to reset failed state of unit: Unit not loaded.\n".to_vec(),
                    ..Default::default()
                });
            }
            Ok(output)
        }

        fn spawn(&self, argv: &[&str]) -> std::io::Result<()> {
            self.0.spawn(argv)
        }

        fn start(&self, argv: &[&str]) -> std::io::Result<Box<dyn crate::host::Process>> {
            self.0.start(argv)
        }

        fn which(&self, name: &str) -> Option<PathBuf> {
            self.0.which(name)
        }
    }

    /// The first start on a machine finds an apply unit that never ran;
    /// systemctl then fails to reset it. That must not keep the install from
    /// starting, through the route or once the machine rests: only the start
    /// command decides (`checked`).
    #[tokio::test]
    async fn a_unit_that_never_ran_is_still_started() {
        let (_dir, app) = app();
        let runner = Arc::new(ResetFails(FakeRunner::default()));
        app.host.replace(runner.clone());
        app.app_update.attach(&app);
        write_status(&app, &staged(TRANSACTION, RELEASE));
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 202);
        assert_eq!(runner.0.argvs(), apply_commands());

        let (_dir, app) = crate::testing::app();
        let runner = Arc::new(ResetFails(FakeRunner::default()));
        app.host.replace(runner.clone());
        app.app_update.attach(&app);
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, RETRY_FIRST);
        look(&app);
        assert_eq!(runner.0.argvs(), install_commands());
    }

    /// A host whose systemctl answers per verb (`start`, `is-active`), with
    /// what happens while the unit runs.
    #[derive(Default)]
    struct Systemd {
        calls: FakeRunner,
        answers: Mutex<
            std::collections::HashMap<
                String,
                Result<crate::host::CommandOutput, std::io::ErrorKind>,
            >,
        >,
        during_start: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    impl Systemd {
        fn answer(&self, verb: &str, status: i32, stdout: &str) {
            self.answers.lock().insert(
                verb.to_string(),
                Ok(crate::host::CommandOutput {
                    status: Some(status),
                    stdout: stdout.as_bytes().to_vec(),
                    ..Default::default()
                }),
            );
        }

        fn times_out(&self) {
            self.answers
                .lock()
                .insert("start".to_string(), Err(std::io::ErrorKind::TimedOut));
        }

        fn starts(&self) -> usize {
            self.calls
                .argvs()
                .iter()
                .filter(|argv| argv.get(1).map(String::as_str) == Some("start"))
                .count()
        }
    }

    impl crate::host::CommandRunner for Systemd {
        fn run(
            &self,
            argv: &[&str],
            stdin: Option<&[u8]>,
        ) -> std::io::Result<crate::host::CommandOutput> {
            let output = self.calls.run(argv, stdin)?;
            let verb = argv.get(1).copied().unwrap_or_default();
            if verb == "start"
                && let Some(during) = self.during_start.lock().as_ref()
            {
                during();
            }
            match self.answers.lock().get(verb) {
                Some(Ok(answer)) => Ok(answer.clone()),
                Some(Err(kind)) => Err(std::io::Error::new(*kind, "fake")),
                None => Ok(output),
            }
        }

        fn spawn(&self, argv: &[&str]) -> std::io::Result<()> {
            self.calls.spawn(argv)
        }

        fn start(&self, argv: &[&str]) -> std::io::Result<Box<dyn crate::host::Process>> {
            self.calls.start(argv)
        }

        fn which(&self, name: &str) -> Option<PathBuf> {
            self.calls.which(name)
        }
    }

    fn with_systemd() -> (tempfile::TempDir, Arc<App>, Arc<Systemd>) {
        let (dir, app) = app();
        let systemd = Arc::new(Systemd::default());
        app.host.replace(systemd.clone());
        app.app_update.attach(&app);
        (dir, app, systemd)
    }

    /// While the unit runs, the installer defers: it writes `blocked` with
    /// `reason` and leaves the transaction staged (its `defer`).
    fn defers(app: &Arc<App>, systemd: &Systemd, reason: &str) {
        let app = Arc::downgrade(app);
        let reason = reason.to_string();
        *systemd.during_start.lock() = Some(Box::new(move || {
            if let Some(app) = app.upgrade() {
                write_status(&app, &blocked(&reason, now()));
            }
        }));
    }

    fn blocked(reason: &str, at: f64) -> Value {
        let mut status = staged(TRANSACTION, RELEASE);
        status["blocked"] = json!({"reason": reason, "at": at});
        status
    }

    /// A try the installer deferred is not repeated before the wait
    /// (`RETRY_FIRST`, doubling); an installer event or the end of a RAUC
    /// run ends the wait, through the D-Bus monitor. Catches: a start every
    /// 15 s while something blocks the install, or one that waits the full
    /// backoff after what blocked it went.
    #[tokio::test]
    async fn a_try_that_waits_again_backs_off() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        defers(&app, &systemd, "rauc_busy");
        rested(&app, Duration::from_secs(3600));
        look(&app);
        assert_eq!(systemd.starts(), 1);
        look(&app);
        assert_eq!(systemd.starts(), 1, "waits an hour");

        for event in [
            DbusEvent::new(
                "de.pengutronix.rauc.Installer",
                "Completed",
                vec![DValue::Int(0)],
            ),
            app_update_event("staged"),
        ] {
            let before = systemd.starts();
            app.dbus.dispatch(&event);
            app.app_update.run_queued();
            assert_eq!(systemd.starts(), before + 1, "{event:?}");
        }
    }

    /// The poll looks every 15 s, whenever that falls, and a look may be
    /// under way as a run that deferred ends. It must not find the update
    /// free to start and its next try due: the update would start again at
    /// once, without its wait (`RETRY_FIRST`, an hour here). Here a look is
    /// always under way. Catches: the end of the run set apart from the
    /// wait before the next try (`install`), which starts a deferred update
    /// twice in a row.
    #[tokio::test]
    async fn a_look_as_a_run_ends_does_not_start_it_again() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        defers(&app, &systemd, "machine_busy");
        rested(&app, Duration::from_secs(3600));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let looker = {
            let app = app.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    app.app_update.poll();
                }
            })
        };
        look(&app);
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        looker.join().expect("the looks");
        app.app_update.run_queued();
        assert_eq!(systemd.starts(), 1);
    }

    /// A shot that starts between the decision to install and the start
    /// stops it (`ready`), and the next try waits.
    #[tokio::test]
    async fn a_shot_before_the_start_stops_it() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, Duration::from_secs(3600));
        {
            // The worker `evaluate` spawns waits until the shot started.
            let _worker = app.app_update.working.lock();
            app.app_update.evaluate();
            set_idle(&app, false);
        }
        app.app_update.run_queued();
        assert!(systemd.calls.argvs().is_empty());
        set_idle(&app, true);
        look(&app);
        assert!(systemd.calls.argvs().is_empty(), "waits for its next try");
    }

    /// The service starts the transaction it decided on and no other: a
    /// newer release staged between the decision and the start is not
    /// installed by that start (`checked`'s `only`), and gets its own.
    #[tokio::test]
    async fn a_start_is_for_the_transaction_it_was_decided_for() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        rested(&app, Duration::from_secs(3600));
        {
            let _worker = app.app_update.working.lock();
            app.app_update.evaluate();
            write_status(&app, &staged("8-0a1b2c3d4e5f", "2026M1604-nightly"));
        }
        app.app_update.run_queued();
        assert!(runner.argvs().is_empty());
        look(&app);
        assert_eq!(runner.argvs(), install_commands());
    }

    /// The tries stop for this process when they cannot succeed: after
    /// `START_FAILURES_MAX` starts systemd refused (a masked unit, as on the
    /// bench), or a journal the installer cannot write. 03:00 still tries.
    /// A `journal_unwritable` an earlier run left is not this run's reason
    /// (`BLOCK_TOLERANCE_SECONDS`) and stops nothing.
    #[tokio::test]
    async fn the_tries_give_up_on_what_does_not_clear() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        systemd.answer("start", 1, "");
        rested(&app, Duration::ZERO);
        for _ in 0..5 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), START_FAILURES_MAX as usize);

        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        defers(&app, &systemd, "journal_unwritable");
        rested(&app, Duration::ZERO);
        for _ in 0..3 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), 1);

        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &blocked("journal_unwritable", now() - 60.0));
        rested(&app, Duration::ZERO);
        for _ in 0..3 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), 3);
    }

    /// A run that outlives `RUN_TIMEOUT` is not started again while systemd
    /// says it runs; once it ended the next try may start.
    #[tokio::test]
    async fn a_run_that_outlives_the_wait_is_not_started_twice() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        systemd.times_out();
        systemd.answer("is-active", 3, "activating\n");
        rested(&app, Duration::ZERO);
        look(&app);
        for _ in 0..2 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), 1);
        systemd.answer("is-active", 3, "inactive\n");
        app.app_update.on_event();
        app.app_update.run_queued();
        app.app_update.on_event();
        app.app_update.run_queued();
        assert_eq!(systemd.starts(), 2);
    }
}
