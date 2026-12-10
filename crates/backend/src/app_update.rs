//! App updates the user approves. The image's installer
//! (`meticulous-app-update`) stages a release of the apps and records what it
//! is doing in a status file; this service turns that file into a prompt on
//! the Dial (`Skip` or `Update`), starts the installer's apply step when the
//! user approves, and says how an approved install ended. The Python backend
//! has no counterpart.
//!
//! An approval that cannot be installed now (a shot runs, another update is
//! being installed, the installer deferred its run) is answered with a
//! notice saying so. Where the cause ends before 03:00 the user chooses
//! between 03:00 and soon; soon starts the same apply step once the machine
//! has been idle for a while.
//!
//! There is no progress notification on purpose: any pending notification
//! keeps a restarted Dial from reaching its home screen, and the installer
//! waits for that screen before it accepts an update. Updates the installer
//! applies on its own (at 03:00, at boot) show nothing either, so no sound
//! plays at night and nothing is left on the screen in the morning.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::host::{CommandOutput, Host};
use crate::notifications::{Notification, NotificationManager, now_seconds, responses};

/// The unit of the machine image that applies what is staged, on the user's
/// request.
pub const APPLY_UNIT: &str = "meticulous-app-update@dial.service";
const PROMPT_ID_PREFIX: &str = "app-update-prompt-";
const RESULT_ID_PREFIX: &str = "app-update-result-";
const BUSY_ID_PREFIX: &str = "app-update-busy-";
/// How long a staged update the user could not be asked about yet (a shot is
/// running, a reboot is scheduled), or one the user wants installed soon,
/// waits before the next look.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// The calls that only queue work in systemd or ask it something.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an approval waits for the run it started to end, to learn
/// whether the installer deferred it. The unit itself may run longer; the
/// run is then still followed through the status and `systemctl is-active`.
const RUN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long the machine must have been idle before an update the user wants
/// soon starts: a second drink right after the first is not cut off.
const IDLE_SETTLE: Duration = Duration::from_secs(120);
/// The wait before an update the user wants soon is tried again after a try
/// that left it staged; it doubles with each try up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(15 * 60);
/// Starts systemd refused before this process stops trying soon; 03:00
/// still tries.
const START_FAILURES_MAX: u32 = 3;
/// A `blocked` this much older than the start of a run is still that run's:
/// the installer's clock and this one are read at different moments.
const BLOCK_TOLERANCE_SECONDS: f64 = 2.0;
/// A result older than this is not news any more: the backend may come back
/// long after an install ended.
const RESULT_WINDOW_SECONDS: f64 = 15.0 * 60.0;
/// How many transactions the prompt file remembers per list.
const REMEMBERED: usize = 10;

mod state {
    pub const NONE: &str = "none";
    pub const STAGED: &str = "staged";
    pub const APPLIED: &str = "applied";
    pub const ROLLED_BACK: &str = "rolled_back";
    pub const FAILED: &str = "failed";
    pub const REFUSED: &str = "refused";
}

/// Why the installer's run left a transaction staged (`blocked.reason`).
mod reason {
    pub const MACHINE_BUSY: &str = "machine_busy";
    pub const DB_BUSY: &str = "db_busy";
    pub const FIRMWARE_FLASH: &str = "firmware_flash";
    pub const USB_UPDATE: &str = "usb_update";
    pub const RAUC_BUSY: &str = "rauc_busy";
    pub const REBOOT_SCHEDULED: &str = "reboot_scheduled";
    pub const JOURNAL_UNWRITABLE: &str = "journal_unwritable";
}

/// The run of the installer that an approval starts records this trigger.
const TRIGGER_DIAL: &str = "dial";

/// What the installer's status says about one transaction. Every field but
/// the id is optional, so a newer installer can add or leave out fields.
#[derive(Debug, Clone, PartialEq)]
struct Transaction {
    id: String,
    trigger: Option<String>,
    to_release: Option<String>,
    finished_at: Option<f64>,
    error_message: Option<String>,
}

/// The installer's status file as read: `None` when it is missing, unreadable
/// or not a JSON object, which all mean "nothing staged".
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

    fn transaction(&self) -> Option<Transaction> {
        let tx = self.object.as_ref()?.get("transaction")?.as_object()?;
        let text = |key: &str| tx.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Transaction {
            id: text("id").filter(|id| !id.is_empty())?,
            trigger: text("trigger"),
            to_release: text("to_release").filter(|release| !release.is_empty()),
            finished_at: tx.get("finished_at").and_then(Value::as_f64),
            error_message: tx
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|message| !message.is_empty()),
        })
    }

    /// The transaction waiting for a trigger, if that is what the status shows.
    fn staged(&self) -> Option<Transaction> {
        if self.state() == state::STAGED {
            self.transaction()
        } else {
            None
        }
    }

    /// What the installer's last run found in its way, and when (seconds
    /// since the epoch).
    fn blocked(&self) -> Option<(String, f64)> {
        let blocked = self.object.as_ref()?.get("blocked")?.as_object()?;
        let reason = blocked.get("reason")?.as_str()?.to_string();
        Some((reason, blocked.get("at")?.as_f64()?))
    }
}

/// The prompt file: which staged transactions the user skipped (they are not
/// asked again after a restart), which ones the user wants installed soon
/// and which results were already shown.
#[derive(Debug, Clone, Default, PartialEq)]
struct Record {
    skipped: Vec<String>,
    reported: Vec<String>,
    when_free: Vec<String>,
}

impl Record {
    fn load(path: &Path) -> Record {
        let Ok(bytes) = std::fs::read(path) else {
            return Record::default();
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("Cannot parse {}: {error}", path.display());
                return Record::default();
            }
        };
        let list = |key: &str| -> Vec<String> {
            let mut ids = Vec::new();
            for id in value
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                remember(&mut ids, id);
            }
            ids
        };
        Record {
            skipped: list("skipped"),
            reported: list("reported"),
            when_free: list("when_free"),
        }
    }

    /// Written to a new file and renamed, so a power loss leaves the old or
    /// the new list, never half of one.
    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string(&json!({
            "schema": 1,
            "skipped": self.skipped,
            "reported": self.reported,
            "when_free": self.when_free,
        }))?;
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".new");
        let temporary = PathBuf::from(temporary);
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, path)
    }
}

/// Add `id` as the newest entry and keep the newest [`REMEMBERED`].
fn remember(ids: &mut Vec<String>, id: &str) {
    ids.retain(|known| known != id);
    ids.push(id.to_string());
    if ids.len() > REMEMBERED {
        let excess = ids.len() - REMEMBERED;
        ids.drain(..excess);
    }
}

fn prompt_id(transaction: &str) -> String {
    format!("{PROMPT_ID_PREFIX}{transaction}")
}

fn result_id(transaction: &str) -> String {
    format!("{RESULT_ID_PREFIX}{transaction}")
}

fn busy_id(transaction: &str) -> String {
    format!("{BUSY_ID_PREFIX}{transaction}")
}

/// "Update <release>", or without the name when the status has none.
fn subject(tx: &Transaction) -> String {
    match &tx.to_release {
        Some(release) => format!("Update {release}"),
        None => "The update".to_string(),
    }
}

fn prompt_message(tx: &Transaction) -> String {
    format!(
        "{} is ready.\nInstall now? The machine restarts its apps for about a minute.\nIf you skip, it installs at 03:00.",
        subject(tx)
    )
}

/// What to tell the user about a finished install; `None` for a state that
/// is not an ending the user needs to hear about.
fn result_message(state: &str, tx: &Transaction) -> Option<String> {
    let subject = subject(tx);
    match state {
        state::APPLIED => Some(format!("{subject} installed.")),
        state::ROLLED_BACK => Some(format!(
            "{subject} could not be installed.\nThe previous version was restored."
        )),
        state::FAILED => Some(format!(
            "{subject} could not be installed.\nThe machine may not work as expected."
        )),
        state::REFUSED => Some(match &tx.error_message {
            Some(reason) => format!("{subject} was not installed:\n{reason}"),
            None => format!("{subject} was not installed."),
        }),
        _ => None,
    }
}

/// What the user is told when an approved install has to wait.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Notice {
    /// The cause can end before 03:00: install at 03:00 or soon.
    Choice,
    /// Another update is being installed; this one may never follow it.
    OtherUpdate,
    /// A system update waits for its reboot at 03:00.
    RebootWaits,
    /// Nothing says when the cause ends: 03:00 tries again.
    Later,
}

impl Notice {
    /// The notice for the installer's `blocked.reason`. A reason this
    /// backend does not know promises nothing but 03:00.
    fn for_reason(blocked: &str) -> Notice {
        match blocked {
            reason::MACHINE_BUSY | reason::DB_BUSY | reason::FIRMWARE_FLASH => Notice::Choice,
            reason::USB_UPDATE | reason::RAUC_BUSY => Notice::OtherUpdate,
            reason::REBOOT_SCHEDULED => Notice::RebootWaits,
            _ => Notice::Later,
        }
    }

    fn message(self, tx: &Transaction) -> String {
        let subject = subject(tx);
        match self {
            Notice::Choice => format!(
                "{subject} cannot be installed now: the machine is busy.\nInstall it at 03:00, or soon, when the machine is free?"
            ),
            Notice::OtherUpdate => {
                format!("{subject} cannot be installed now: another update is being installed.")
            }
            Notice::RebootWaits => format!(
                "{subject} cannot be installed now.\nA system update is waiting to install at 03:00."
            ),
            Notice::Later => {
                format!("{subject} cannot be installed now.\nIt will be tried again at 03:00.")
            }
        }
    }

    /// `At 03:00` comes first: the Dial sends the first response unless the
    /// user turns the dial, and 03:00 is what happens without an answer.
    fn responses(self) -> &'static [&'static str] {
        match self {
            Notice::Choice => &[responses::AT_0300, responses::SOON],
            _ => &[responses::OK],
        }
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

/// Who asked for an apply.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Origin {
    /// `Update` on the prompt.
    Prompt,
    /// `Soon` on a notice, once the machine is free.
    Soon,
}

/// What an answer or the wait for a free machine asks for, done off the
/// request handler and off `evaluate`.
#[derive(Debug, Clone, PartialEq)]
enum Work {
    Apply(String, Origin),
    Skip(String),
    Soon(String),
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

/// When an update the user wants soon is tried again.
struct Retry {
    transaction: String,
    /// `None`: as soon as the machine is free.
    next_at: Option<Instant>,
    spacing: Duration,
    start_failures: u32,
    given_up: bool,
}

/// The waits of a soon install, shorter in tests.
#[derive(Debug, Clone, Copy)]
struct Timing {
    idle_settle: Duration,
    retry_first: Duration,
    retry_max: Duration,
}

/// `Machine::is_idle` and `Machine::idle_for`.
type IdleProbe = Arc<dyn Fn() -> (bool, Option<Duration>) + Send + Sync>;

struct State {
    record: Record,
    /// Transactions this process has asked about. The notifications live in
    /// memory, so after a restart an unanswered one is asked about again.
    prompted: HashSet<String>,
    /// The notifications (id, transaction) that may still be on the screen.
    open: Vec<(String, String)>,
    /// Notifications whose answer was taken; the answer is taken once.
    answered: HashSet<String>,
    queue: VecDeque<Work>,
    /// A staged transaction is waiting for the moment the user can be asked
    /// or for the machine to be free.
    waiting: bool,
    /// The machine's idle state, once the machine exists.
    idle: Option<IdleProbe>,
    /// A notice that waits for the machine to be idle before it is shown.
    held_notice: Option<(Transaction, Notice)>,
    in_flight: Option<InFlight>,
    retry: Option<Retry>,
    timing: Timing,
}

pub struct AppUpdate {
    status_file: PathBuf,
    prompt_file: PathBuf,
    scheduled_shutdown: PathBuf,
    notifications: Arc<NotificationManager>,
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
        prompt_file: PathBuf,
        scheduled_shutdown: PathBuf,
        notifications: Arc<NotificationManager>,
        host: Arc<Host>,
    ) -> Arc<AppUpdate> {
        let record = Record::load(&prompt_file);
        Arc::new(AppUpdate {
            status_file,
            prompt_file,
            scheduled_shutdown,
            notifications,
            host,
            state: Mutex::new(State {
                record,
                prompted: HashSet::new(),
                open: Vec::new(),
                answered: HashSet::new(),
                queue: VecDeque::new(),
                waiting: false,
                idle: None,
                held_notice: None,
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

    /// Let the service ask the machine whether it is idle. Until then it
    /// counts as busy: nobody is asked and nothing is started.
    pub fn attach(&self, app: &Arc<App>) {
        let app = Arc::downgrade(app);
        self.state.lock().idle = Some(Arc::new(move || match app.upgrade() {
            Some(app) => (app.machine.is_idle(), app.machine.idle_for()),
            None => (false, None),
        }));
    }

    /// At backend start: look at what the installer left, then keep looking
    /// while a staged update waits for a moment to ask.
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
                // Reading files and posting notifications stays off the runtime.
                if tokio::task::spawn_blocking(look).await.is_err() {
                    tracing::error!("App update evaluation panicked");
                }
                first = false;
                tokio::time::sleep(every).await;
            }
        });
    }

    /// Evaluate again only if a staged update is waiting to be asked about.
    pub fn poll(self: &Arc<Self>) {
        if self.state.lock().waiting {
            self.evaluate();
        }
    }

    /// The installer reported something, or RAUC ended a run: what kept an
    /// update the user wants soon may have gone, so it does not wait for
    /// its next try.
    pub fn on_event(self: &Arc<Self>) {
        if let Some(retry) = self.state.lock().retry.as_mut() {
            retry.next_at = None;
        }
        self.evaluate();
    }

    fn idle(&self) -> (bool, Option<Duration>) {
        let probe = self.state.lock().idle.clone();
        probe.map_or((false, None), |idle| idle())
    }

    fn machine_idle(&self) -> bool {
        self.idle().0
    }

    /// A platform update that waits for its reboot: the installer does not
    /// apply app updates until then, so there is nothing to offer.
    fn reboot_scheduled(&self) -> bool {
        self.scheduled_shutdown.exists()
    }

    /// Read the status again and bring the notifications in line with it.
    /// It only queues work, never runs it: the work may take minutes.
    pub fn evaluate(self: &Arc<Self>) {
        let _one_at_a_time = self.evaluating.lock();
        let status = Status::read(&self.status_file);
        let staged = status.staged();
        let staged_id = staged.as_ref().map(|tx| tx.id.clone());
        let reboot = self.reboot_scheduled();

        // What is on the screen about a transaction that is no longer
        // staged goes; so does a prompt while a reboot is scheduled, which
        // offers an install the installer would defer.
        let stale = {
            let mut state = self.state.lock();
            let (stale, open): (Vec<_>, Vec<_>) =
                state.open.drain(..).partition(|(id, transaction)| {
                    staged_id.as_ref() != Some(transaction)
                        || (reboot && *id == prompt_id(transaction))
                });
            state.open = open;
            let gone = |transaction: &String| staged_id.as_ref() != Some(transaction);
            if state
                .held_notice
                .as_ref()
                .is_some_and(|(tx, _)| gone(&tx.id))
            {
                state.held_notice = None;
            }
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
            stale
        };
        for (id, transaction) in stale {
            if self.withdraw(&id) && id == prompt_id(&transaction) {
                // Asked again once the reboot is no longer scheduled.
                self.state.lock().prompted.remove(&transaction);
            }
        }

        let mut waiting = false;
        if let Some(tx) = &staged {
            waiting |= self.start_when_free(tx, reboot);
            waiting |= self.show_held_notice(tx);
            let ask = {
                let state = self.state.lock();
                !state.record.skipped.contains(&tx.id) && !state.prompted.contains(&tx.id)
            };
            if ask {
                if self.machine_idle() && !reboot {
                    self.post_prompt(tx);
                } else {
                    waiting = true;
                }
            }
            waiting |= self.check_late_run(tx);
        } else if let Some(tx) = status.transaction() {
            self.report_result(status.state(), &tx);
        }
        self.state.lock().waiting = waiting;
    }

    /// Queue the start of a transaction the user wants soon once the
    /// machine has been idle for `IDLE_SETTLE`, no reboot is scheduled and
    /// the wait after the last try is over. Whether to keep looking.
    fn start_when_free(self: &Arc<Self>, tx: &Transaction, reboot: bool) -> bool {
        let (_, idle_for) = self.idle();
        {
            let mut state = self.state.lock();
            if !state.record.when_free.contains(&tx.id) {
                return false;
            }
            if state.in_flight.is_some() {
                return true;
            }
            let retry = state
                .retry
                .as_ref()
                .filter(|retry| retry.transaction == tx.id);
            if retry.is_some_and(|retry| retry.given_up) {
                return false;
            }
            let due = retry
                .and_then(|retry| retry.next_at)
                .is_none_or(|at| Instant::now() >= at);
            let settled = idle_for.is_some_and(|idle| idle >= state.timing.idle_settle);
            if reboot || !due || !settled {
                return true;
            }
            state.in_flight = Some(InFlight {
                transaction: tx.id.clone(),
                timed_out: false,
            });
            state
                .queue
                .push_back(Work::Apply(tx.id.clone(), Origin::Soon));
        }
        tracing::info!("App update {} waited for the machine to be free", tx.id);
        self.spawn_work();
        true
    }

    /// Show the notice held for `tx` once the machine is idle. Whether it
    /// is still held.
    fn show_held_notice(self: &Arc<Self>, tx: &Transaction) -> bool {
        let held = self
            .state
            .lock()
            .held_notice
            .as_ref()
            .is_some_and(|(held, _)| held.id == tx.id);
        if !held {
            return false;
        }
        if !self.machine_idle() {
            return true;
        }
        let held = self.state.lock().held_notice.take();
        if let Some((held, notice)) = held {
            self.post_notice(&held, notice);
        }
        false
    }

    /// A run that outlived `RUN_TIMEOUT` keeps an update the user wants
    /// soon from starting again until systemd says it ended. Whether to
    /// keep looking.
    fn check_late_run(self: &Arc<Self>, tx: &Transaction) -> bool {
        {
            let mut state = self.state.lock();
            let late = state
                .in_flight
                .as_ref()
                .is_some_and(|run| run.timed_out && run.transaction == tx.id);
            if !late {
                return false;
            }
            let check = Work::Check(tx.id.clone());
            if state.queue.contains(&check) {
                return true;
            }
            state.queue.push_back(check);
        }
        self.spawn_work();
        true
    }

    fn post_prompt(self: &Arc<Self>, tx: &Transaction) {
        let id = prompt_id(&tx.id);
        {
            let mut state = self.state.lock();
            state.prompted.insert(tx.id.clone());
            state.open.push((id.clone(), tx.id.clone()));
        }
        let service = Arc::downgrade(self);
        let transaction = tx.id.clone();
        // `Skip` comes first: the Dial sends the first response unless the
        // user turns the dial, and an install must be a choice.
        let mut prompt =
            Notification::with_responses(prompt_message(tx), &[responses::SKIP, responses::UPDATE])
                .callback(Arc::new(move || {
                    if let Some(service) = service.upgrade() {
                        service.prompt_answered(&transaction);
                    }
                }));
        prompt.id = id;
        tracing::info!("App update {} is staged, asking the user", tx.id);
        self.notifications.add(prompt);
    }

    fn post_notice(self: &Arc<Self>, tx: &Transaction, notice: Notice) {
        let id = busy_id(&tx.id);
        self.state.lock().open.push((id.clone(), tx.id.clone()));
        let service = Arc::downgrade(self);
        let transaction = tx.id.clone();
        let mut posted = Notification::with_responses(notice.message(tx), notice.responses())
            .callback(Arc::new(move || {
                if let Some(service) = service.upgrade() {
                    service.notice_answered(&transaction);
                }
            }));
        posted.id = id;
        tracing::info!("App update {} cannot be installed now: {notice:?}", tx.id);
        self.notifications.add(posted);
    }

    /// Take a notification off the screen that no longer describes what is
    /// staged. Whether it was still on the screen.
    fn withdraw(&self, id: &str) -> bool {
        let listed = self
            .notifications
            .unacknowledged()
            .iter()
            .any(|notification| notification.id == id);
        if !listed {
            return false;
        }
        tracing::info!("Withdrawing {id}: the update it is about is no longer staged");
        // A running Dial drops a notification that arrives with no message
        // and no image; acknowledging it takes it off the list a Dial reads
        // when it starts. The replacement has no callback, so this is not an
        // answer.
        let mut emptied = Notification::new("");
        emptied.id = id.to_string();
        self.notifications.add(emptied);
        self.notifications.acknowledge(id, None);
        true
    }

    /// The response of the newest acknowledged notification `id`, taken
    /// once: the notification manager runs a callback twice for one
    /// acknowledgement, inside the request handler.
    fn take_answer(&self, id: &str) -> Option<String> {
        let response = self
            .notifications
            .all()
            .into_iter()
            .rev()
            .find(|notification| notification.id == id && notification.acknowledged)
            .and_then(|notification| notification.response)?;
        self.state
            .lock()
            .answered
            .insert(id.to_string())
            .then_some(response)
    }

    /// The prompt's callback: it only reads the answer and queues what
    /// follows.
    fn prompt_answered(self: &Arc<Self>, transaction: &str) {
        let work = match self.take_answer(&prompt_id(transaction)).as_deref() {
            Some(responses::UPDATE) => Work::Apply(transaction.to_string(), Origin::Prompt),
            Some(responses::SKIP) => Work::Skip(transaction.to_string()),
            // Dismissed without an answer: the installer applies it at 03:00.
            _ => return,
        };
        self.queue(work);
    }

    /// The notice's callback. 03:00 was saved when the notice was decided,
    /// so only `Soon` has anything to do.
    fn notice_answered(self: &Arc<Self>, transaction: &str) {
        if self.take_answer(&busy_id(transaction)).as_deref() == Some(responses::SOON) {
            self.queue(Work::Soon(transaction.to_string()));
        }
    }

    fn queue(self: &Arc<Self>, work: Work) {
        self.state.lock().queue.push_back(work);
        self.spawn_work();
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

    /// Do what the answers asked for. Safe to call at any time: it returns
    /// once the queue is empty and nothing is being worked on.
    pub fn run_queued(self: &Arc<Self>) {
        let _one_at_a_time = self.working.lock();
        while let Some(work) = self.next_work() {
            match work {
                Work::Apply(transaction, origin) => self.run_approved(&transaction, origin),
                Work::Skip(transaction) => {
                    tracing::info!("App update {transaction} skipped, it installs at 03:00");
                    let record = {
                        let mut state = self.state.lock();
                        remember(&mut state.record.skipped, &transaction);
                        state.record.clone()
                    };
                    self.save(&record);
                }
                Work::Soon(transaction) => {
                    tracing::info!("App update {transaction} installs once the machine is free");
                    let record = {
                        let mut state = self.state.lock();
                        remember(&mut state.record.skipped, &transaction);
                        remember(&mut state.record.when_free, &transaction);
                        state.record.clone()
                    };
                    self.save(&record);
                    self.evaluate();
                }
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

    /// Start the apply unit for a transaction the user approved, wait for
    /// its run and say why it was not installed if it had to wait.
    fn run_approved(self: &Arc<Self>, transaction: &str, origin: Origin) {
        self.state.lock().in_flight = Some(InFlight {
            transaction: transaction.to_string(),
            timed_out: false,
        });
        let started_at = now_seconds();
        let run = self.checked(Some(transaction)).map(|_| {
            if origin == Origin::Prompt {
                self.keep_answer(transaction);
            }
            self.run_unit()
        });
        let timed_out = matches!(run, Ok(Run::TimedOut));
        {
            let mut state = self.state.lock();
            if !timed_out {
                state.in_flight = None;
            } else if let Some(in_flight) = state.in_flight.as_mut() {
                in_flight.timed_out = true;
            }
        }
        let status = Status::read(&self.status_file);
        let Some(tx) = status.staged().filter(|tx| tx.id == transaction) else {
            // Installed, refused or replaced: the installer's events and
            // `report_result` tell the rest.
            if let Err(error) = &run {
                tracing::info!("App update {transaction} was approved but not started: {error}");
            }
            return;
        };
        // The reason the run that just ended left it staged, if it was this
        // run that wrote it.
        let deferred = status
            .blocked()
            .filter(|(_, at)| *at >= started_at - BLOCK_TOLERANCE_SECONDS)
            .map(|(reason, _)| reason);
        match origin {
            Origin::Prompt => {
                let notice = match &run {
                    Err(ApplyError::Busy) => Some(Notice::Choice),
                    Err(ApplyError::RebootScheduled) => Some(Notice::RebootWaits),
                    Err(_) => None,
                    Ok(Run::Ended) => {
                        if deferred.is_none() {
                            tracing::info!(
                                "App update {transaction} is still staged, another run is at work"
                            );
                        }
                        deferred.as_deref().map(Notice::for_reason)
                    }
                    Ok(Run::Failed(error)) => {
                        tracing::warn!("App update {transaction}: {error}");
                        match deferred.as_deref() {
                            Some(reason) => Some(Notice::for_reason(reason)),
                            // systemd runs it again on its own.
                            None if self.restarts_by_itself() => None,
                            None => Some(Notice::Later),
                        }
                    }
                    Ok(Run::TimedOut) => None,
                };
                if let Some(notice) = notice {
                    self.hold_notice(tx, notice);
                }
            }
            Origin::Soon => {
                // A try that left it staged shows nothing: the user was told
                // once.
                let failed_start = matches!(run, Ok(Run::Failed(_)));
                let give_up = deferred.as_deref() == Some(reason::JOURNAL_UNWRITABLE);
                if let Some(reason) = &deferred {
                    tracing::info!("App update {transaction} still has to wait: {reason}");
                }
                self.back_off(transaction, failed_start, give_up);
            }
        }
    }

    /// The user answered the prompt: a backend restarted before the run
    /// ends (by the install, or by anything else) must not ask again. If
    /// the run does not install it, 03:00 does.
    fn keep_answer(&self, transaction: &str) {
        let record = {
            let mut state = self.state.lock();
            remember(&mut state.record.skipped, transaction);
            state.record.clone()
        };
        self.save(&record);
    }

    /// Remember 03:00 for `tx` now, so a backend restart does not ask
    /// again, and show the notice once the machine is idle: never during a
    /// shot.
    fn hold_notice(self: &Arc<Self>, tx: Transaction, notice: Notice) {
        let record = {
            let mut state = self.state.lock();
            remember(&mut state.record.skipped, &tx.id);
            state.held_notice = Some((tx, notice));
            state.record.clone()
        };
        self.save(&record);
        self.evaluate();
    }

    /// The next try of a transaction the user wants soon comes later, a
    /// little later each time.
    fn back_off(&self, transaction: &str, failed_start: bool, give_up: bool) {
        let mut state = self.state.lock();
        let timing = state.timing;
        if state
            .retry
            .as_ref()
            .is_some_and(|retry| retry.transaction != transaction)
        {
            state.retry = None;
        }
        let retry = state.retry.get_or_insert_with(|| Retry {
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
                "App update {transaction} is no longer tried soon, it installs at 03:00"
            );
        }
    }

    fn save(&self, record: &Record) {
        if let Err(error) = record.save(&self.prompt_file) {
            tracing::warn!("Cannot write {}: {error}", self.prompt_file.display());
        }
    }

    /// Say once how an install the user approved ended.
    fn report_result(&self, state: &str, tx: &Transaction) {
        if tx.trigger.as_deref() != Some(TRIGGER_DIAL) {
            return;
        }
        let recent = tx
            .finished_at
            .is_some_and(|at| (now_seconds() - at).abs() <= RESULT_WINDOW_SECONDS);
        if !recent {
            return;
        }
        let Some(message) = result_message(state, tx) else {
            return;
        };
        let record = {
            let mut state = self.state.lock();
            if state.record.reported.contains(&tx.id) {
                return;
            }
            remember(&mut state.record.reported, &tx.id);
            state.record.clone()
        };
        // Remembered before it is shown: the backend restarts around an
        // install, and the user should not hear the same result twice.
        self.save(&record);
        let mut result = Notification::new(message);
        result.id = result_id(&tx.id);
        tracing::info!("App update {} ended as {state}", tx.id);
        self.notifications.add(result);
    }

    /// Whether the staged transaction can be applied now, and its id.
    fn ready(&self, status: &Status) -> Result<String, ApplyError> {
        let Some(tx) = status.staged() else {
            return Err(ApplyError::NotStaged);
        };
        if !self.machine_idle() {
            return Err(ApplyError::Busy);
        }
        if self.reboot_scheduled() {
            return Err(ApplyError::RebootScheduled);
        }
        Ok(tx.id)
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
    /// staged; the id of that transaction. What the installer last found in
    /// its way is not a reason to refuse: its run decides. Nothing waits for
    /// the run and no notice is shown: the client reads the status.
    pub fn apply(&self) -> Result<String, ApplyError> {
        let transaction = self.checked(None)?;
        self.systemctl(&["systemctl", "--no-block", "start", APPLY_UNIT])
            .map_err(ApplyError::Systemctl)?;
        tracing::info!("App update {transaction}: started {APPLY_UNIT}");
        Ok(transaction)
    }

    /// Whether the staged transaction can be applied now, and the unit
    /// ready to start for it. `only` is the transaction a prompt asked
    /// about: an approval never starts the install of another one that was
    /// staged meanwhile.
    fn checked(&self, only: Option<&str>) -> Result<String, ApplyError> {
        let status = Status::read(&self.status_file);
        let transaction = self.ready(&status)?;
        if only.is_some_and(|only| only != transaction) {
            return Err(ApplyError::NotStaged);
        }
        // The unit gives up after a few failed starts in a row; the user's
        // request gets a fresh count. A unit that never ran has nothing to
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

    /// After a failed run: whether systemd starts it again by itself
    /// (`Restart=on-failure`), rather than having refused the job.
    fn restarts_by_itself(&self) -> bool {
        let argv = [
            "systemctl",
            "show",
            "--property=SubState",
            "--value",
            APPLY_UNIT,
        ];
        match self.host.run_with_timeout(&argv, SYSTEMCTL_TIMEOUT) {
            Ok(output) if output.success() => {
                String::from_utf8_lossy(&output.stdout).trim() == "auto-restart"
            }
            _ => false,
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

    /// Shorter waits for the tests of a soon install.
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

/// The installer's status file as the machine image writes it, for tests.
#[cfg(test)]
pub mod fixtures {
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
}

#[cfg(test)]
mod tests {
    use super::fixtures::{RELEASE, TRANSACTION, claimed, staged, write_status};
    use super::*;
    use crate::env::BackendMode;
    use crate::host::fake::FakeRunner;
    use crate::sounds::SoundEvent;
    use crate::testing::{app, app_with, call, json};

    const PROMPT: &str = "app-update-prompt-7-3fa9c1d2e4b6";

    /// An app with a recording host and the machine known to the service,
    /// as after `init` but without the poll.
    fn prepared() -> (tempfile::TempDir, Arc<App>, Arc<FakeRunner>) {
        let (dir, app) = app();
        let runner = Arc::new(FakeRunner::default());
        app.host.replace(runner.clone());
        app.app_update.attach(&app);
        (dir, app, runner)
    }

    /// The two commands that start the image's apply unit for the Dial
    /// trigger (`meticulous-app-update@.service`, instance `dial`).
    fn apply_commands() -> Vec<Vec<String>> {
        [
            vec![
                "systemctl",
                "reset-failed",
                "meticulous-app-update@dial.service",
            ],
            vec![
                "systemctl",
                "--no-block",
                "start",
                "meticulous-app-update@dial.service",
            ],
        ]
        .into_iter()
        .map(|argv| argv.into_iter().map(str::to_string).collect())
        .collect()
    }

    /// The commands that start the apply unit after `Update` on the prompt
    /// or for an update the user wants soon: the start waits for the run, so
    /// the backend can read what the run left (`run_unit`).
    fn dial_commands() -> Vec<Vec<String>> {
        [
            vec![
                "systemctl",
                "reset-failed",
                "meticulous-app-update@dial.service",
            ],
            vec!["systemctl", "start", "meticulous-app-update@dial.service"],
        ]
        .into_iter()
        .map(|argv| argv.into_iter().map(str::to_string).collect())
        .collect()
    }

    fn pending_ids(notifications: &NotificationManager) -> Vec<String> {
        notifications
            .unacknowledged()
            .into_iter()
            .map(|notification| notification.id)
            .collect()
    }

    /// Acknowledge as the Dial does, then let the queued work finish.
    async fn answer(app: &Arc<App>, id: &str, response: Option<&str>) -> u16 {
        let body = json!({"id": id, "response": response}).to_string();
        let reply = call(
            app,
            http::Method::POST,
            "/api/v1/notifications/acknowledge",
            body,
        )
        .await;
        app.app_update.run_queued();
        reply.status_code()
    }

    /// The service as a restarted backend builds it: the same files, an
    /// empty notification list, nothing remembered in memory.
    fn restarted(app: &Arc<App>) -> (Arc<NotificationManager>, Arc<AppUpdate>) {
        let notifications = Arc::new(NotificationManager::new(
            app.sio.clone(),
            app.config.clone(),
            app.sounds.clone(),
        ));
        let system = &app.env.paths.system;
        let service = AppUpdate::new(
            system.app_update_status.clone(),
            app.env.paths.app_update_prompt.clone(),
            system.scheduled_shutdown.clone(),
            notifications.clone(),
            app.host.clone(),
        );
        service.attach(app);
        (notifications, service)
    }

    fn now() -> f64 {
        now_seconds()
    }

    /// Without this the user is never asked about a staged update, or is
    /// asked again (with the sound) on every installer event. The id, the
    /// text and the order of the responses are this module's constants and
    /// `prompt_message`; `Skip` must be first because the Dial answers with
    /// the first response when the knob is pressed without turning it.
    #[tokio::test]
    async fn a_staged_update_asks_the_user_once() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        app.app_update.evaluate();

        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, PROMPT);
        assert_eq!(
            pending[0].message,
            "Update 2026M1603-nightly is ready.\nInstall now? The machine restarts its apps for about a minute.\nIf you skip, it installs at 03:00."
        );
        assert_eq!(pending[0].responses, ["Skip", "Update"]);
        assert_eq!(pending[0].image, None);
        let events = app.sio.emitted();
        assert_eq!(
            events.iter().filter(|e| e.event == "notification").count(),
            1
        );
        assert_eq!(*app.sounds.events.lock(), [SoundEvent::Notification]);
        assert!(runner.argvs().is_empty(), "asking starts nothing");
    }

    /// A prompt in the middle of a shot would take the screen from the
    /// brew; one while a platform update waits for its reboot offers an
    /// install the installer would defer. The conditions are `evaluate`'s:
    /// `Machine::is_idle()` and systemd's scheduled-shutdown file. The poll
    /// asks as soon as both hold.
    #[tokio::test]
    async fn the_prompt_waits_until_the_user_can_be_asked() {
        let (_dir, app, _runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.machine.state.lock().is_idle = false;
        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());

        app.machine.state.lock().is_idle = true;
        let scheduled = app.env.paths.system.scheduled_shutdown.clone();
        std::fs::create_dir_all(scheduled.parent().expect("parent")).expect("directory");
        std::fs::write(&scheduled, "USEC=1\nMODE=reboot\n").expect("scheduled");
        app.app_update.poll();
        assert!(pending_ids(&app.notifications).is_empty());

        std::fs::remove_file(&scheduled).expect("reboot done");
        app.app_update.poll();
        assert_eq!(pending_ids(&app.notifications), [PROMPT]);
    }

    /// A backend that has not been told about the machine yet (a signal
    /// arriving during start) must not ask or start anything: it cannot know
    /// that no shot is running.
    #[tokio::test]
    async fn nothing_is_offered_before_the_machine_is_known() {
        let (_dir, app) = app();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());
        assert_eq!(app.app_update.apply(), Err(ApplyError::Busy));
    }

    /// The poll must not re-read the status every 15 s for the whole life of
    /// the backend: once nothing waits, `poll` does nothing, even if the file
    /// changes without an event.
    #[tokio::test]
    async fn the_poll_only_runs_while_an_update_waits() {
        let (_dir, app, _runner) = prepared();
        app.app_update.evaluate();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.poll();
        assert!(pending_ids(&app.notifications).is_empty());
        app.app_update.evaluate();
        assert_eq!(pending_ids(&app.notifications), [PROMPT]);
    }

    /// Only `staged` is something to approve, and a status this backend
    /// cannot read (missing, truncated, another shape, a state a newer
    /// installer added) must not break it or ask anything.
    #[tokio::test]
    async fn other_states_and_unreadable_files_ask_nothing() {
        let (_dir, app, _runner) = prepared();
        app.app_update.evaluate();
        let path = app.env.paths.system.app_update_status.clone();
        for status in [
            claimed(TRANSACTION, RELEASE, "applying", "timer", None),
            claimed(TRANSACTION, RELEASE, "verifying", "boot", None),
            claimed(TRANSACTION, RELEASE, "not-invented-yet", "timer", None),
            json!({"schema": 1, "state": "none", "transaction": null}),
            json!({"schema": 1, "state": "staged", "transaction": null}),
            json!({"schema": 1, "state": "staged", "transaction": {"to_release": RELEASE}}),
            json!(["staged"]),
        ] {
            write_status(&app, &status);
            app.app_update.evaluate();
        }
        std::fs::write(&path, "{\"state\": \"sta").expect("truncated");
        app.app_update.evaluate();
        assert!(app.notifications.all().is_empty());
    }

    /// A staged transaction without a release name is still offered; the
    /// text falls back to `subject`'s wording instead of a doubled space.
    #[tokio::test]
    async fn a_transaction_without_a_release_name_is_still_offered() {
        let (_dir, app, _runner) = prepared();
        let mut status = staged(TRANSACTION, RELEASE);
        status["transaction"]
            .as_object_mut()
            .expect("transaction")
            .remove("to_release");
        write_status(&app, &status);
        app.app_update.evaluate();
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].message.starts_with("The update is ready.\n"));
    }

    /// `Skip` must not start an install, must survive a backend restart (the
    /// nightly one included) so the same update is not offered again, and
    /// must not silence the next release: its `Update` starts the apply
    /// unit. The file's shape is `Record::save`'s.
    #[tokio::test]
    async fn skip_is_remembered_and_a_later_update_is_applied() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert_eq!(answer(&app, PROMPT, Some("Skip")).await, 200);
        assert!(runner.argvs().is_empty(), "Skip starts nothing");
        let saved: Value = serde_json::from_slice(
            &std::fs::read(&app.env.paths.app_update_prompt).expect("prompt file"),
        )
        .expect("JSON");
        assert_eq!(
            saved,
            json!({"schema": 1, "skipped": [TRANSACTION], "reported": [], "when_free": []})
        );

        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());
        let (notifications, service) = restarted(&app);
        service.evaluate();
        assert!(
            notifications.all().is_empty(),
            "not asked again after a restart"
        );

        let later = "8-0a1b2c3d4e5f";
        write_status(&app, &staged(later, "2026M1604-nightly"));
        app.app_update.evaluate();
        let prompt = format!("app-update-prompt-{later}");
        assert_eq!(pending_ids(&app.notifications), [prompt.as_str()]);
        assert_eq!(answer(&app, &prompt, Some("Update")).await, 200);
        assert_eq!(runner.argvs(), dial_commands());
    }

    /// The notification manager runs a callback twice per acknowledgement
    /// (`NotificationManager::acknowledge`); `Update` must start the apply
    /// unit once, not twice. A prompt dismissed without a response (the app
    /// acknowledging by id only) starts nothing and is not asked again.
    #[tokio::test]
    async fn the_callback_running_twice_starts_one_apply() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert_eq!(runner.argvs(), dial_commands());

        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert_eq!(answer(&app, PROMPT, None).await, 200);
        app.app_update.evaluate();
        assert!(runner.argvs().is_empty());
        assert!(pending_ids(&app.notifications).is_empty());
        assert!(!app.env.paths.app_update_prompt.exists(), "not a Skip");
    }

    /// `Update` on a prompt must never install a release the user did not
    /// see: if another transaction replaced the staged one before the answer
    /// arrived, nothing starts (`start_apply`'s `only`).
    #[tokio::test]
    async fn an_approval_does_not_start_another_transaction() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        write_status(&app, &staged("8-0a1b2c3d4e5f", "2026M1604-nightly"));
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(runner.argvs().is_empty());
    }

    /// A prompt left on the screen after the 03:00 run (or a newer bundle)
    /// took the transaction would offer an install that is already running
    /// or gone, and would keep a restarted Dial from its home screen. The
    /// withdrawal is `withdraw`'s: an emptied notification with the same id
    /// (a running Dial drops it), acknowledged so the list is empty; it is
    /// not an answer.
    #[tokio::test]
    async fn the_prompt_is_withdrawn_when_the_update_is_no_longer_staged() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        app.sio.clear_emitted();
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applying", "timer", None),
        );
        app.app_update.evaluate();

        assert!(pending_ids(&app.notifications).is_empty());
        let events = app.sio.emitted();
        assert_eq!(events.len(), 1);
        let sent: Value = serde_json::from_str(events[0].data.as_str().expect("JSON text"))
            .expect("notification");
        assert_eq!(sent["id"], PROMPT);
        assert_eq!(sent["message"], "");
        assert_eq!(sent["image"], Value::Null);
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 404);
        assert!(runner.argvs().is_empty());
        assert!(!app.env.paths.app_update_prompt.exists());

        // Withdrawn once: later events send nothing more.
        app.sio.clear_emitted();
        app.app_update.evaluate();
        assert!(app.sio.emitted().is_empty());
    }

    /// A prompt the user answered is on no screen any more. When the 03:00
    /// run then takes the transaction there is nothing to withdraw, and
    /// sending the emptied notification anyway would be a new notification:
    /// its sound would play at night (`withdraw` only acts on a prompt that
    /// is still listed).
    #[tokio::test]
    async fn an_answered_prompt_is_not_withdrawn() {
        let (_dir, app, _runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert_eq!(answer(&app, PROMPT, Some("Skip")).await, 200);
        app.sio.clear_emitted();
        app.sounds.events.lock().clear();

        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applying", "timer", None),
        );
        app.app_update.evaluate();
        assert!(app.sio.emitted().is_empty());
        assert!(app.sounds.events.lock().is_empty());
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// When a newer bundle replaces the staged one, the old prompt goes and
    /// the new release gets its own (the ids are per transaction).
    #[tokio::test]
    async fn another_staged_transaction_replaces_the_prompt() {
        let (_dir, app, _runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        write_status(&app, &staged("8-0a1b2c3d4e5f", "2026M1604-nightly"));
        app.app_update.evaluate();
        assert_eq!(
            pending_ids(&app.notifications),
            ["app-update-prompt-8-0a1b2c3d4e5f"]
        );
    }

    /// The backend restarts during the install it started, so the result is
    /// shown by a later process; it must show once, however often the
    /// backend restarts afterwards. Texts are `result_message`'s, the id is
    /// per transaction, the only response is `Ok`.
    #[tokio::test]
    async fn the_result_is_shown_once_across_a_restart() {
        let (_dir, app, runner) = prepared();
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applied", "dial", Some(now() - 30.0)),
        );
        app.app_update.evaluate();
        app.app_update.evaluate();
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "app-update-result-7-3fa9c1d2e4b6");
        assert_eq!(pending[0].message, "Update 2026M1603-nightly installed.");
        assert_eq!(pending[0].responses, ["Ok"]);

        let (notifications, service) = restarted(&app);
        service.evaluate();
        assert!(notifications.all().is_empty(), "not shown again");
        assert!(runner.argvs().is_empty());
    }

    /// Each ending the installer reports for an approved install has its own
    /// text (`result_message`); a refusal carries the installer's reason.
    #[tokio::test]
    async fn every_ending_of_an_approved_install_has_its_text() {
        for (state, error, expected) in [
            (
                "rolled_back",
                Value::Null,
                "Update 2026M1603-nightly could not be installed.\nThe previous version was restored.",
            ),
            (
                "failed",
                Value::Null,
                "Update 2026M1603-nightly could not be installed.\nThe machine may not work as expected.",
            ),
            (
                "refused",
                json!({"code": 24, "reason": "no_space", "message": "Not enough free space.", "step": "prepare"}),
                "Update 2026M1603-nightly was not installed:\nNot enough free space.",
            ),
            (
                "refused",
                Value::Null,
                "Update 2026M1603-nightly was not installed.",
            ),
        ] {
            let (_dir, app, _runner) = prepared();
            let mut status = claimed(TRANSACTION, RELEASE, state, "dial", Some(now()));
            status["transaction"]["error"] = error;
            write_status(&app, &status);
            app.app_update.evaluate();
            let pending = app.notifications.unacknowledged();
            assert_eq!(pending.len(), 1, "{state}");
            assert_eq!(pending[0].message, expected);
        }
    }

    /// Installs nobody approved (03:00, boot, the bench) must stay silent:
    /// a notification plays a sound at night and stays on the screen. Old
    /// results are not news either (`RESULT_WINDOW_SECONDS`), and a
    /// transaction that was replaced has no result to show.
    #[tokio::test]
    async fn unattended_or_old_results_show_nothing() {
        let (_dir, app, _runner) = prepared();
        for status in [
            claimed(TRANSACTION, RELEASE, "applied", "timer", Some(now())),
            claimed(TRANSACTION, RELEASE, "rolled_back", "boot", Some(now())),
            claimed(TRANSACTION, RELEASE, "failed", "manual", Some(now())),
            claimed(
                TRANSACTION,
                RELEASE,
                "applied",
                "dial",
                Some(now() - 16.0 * 60.0),
            ),
            claimed(TRANSACTION, RELEASE, "applied", "dial", None),
            claimed(TRANSACTION, RELEASE, "superseded", "dial", Some(now())),
            claimed(TRANSACTION, RELEASE, "verifying", "dial", None),
        ] {
            write_status(&app, &status);
            app.app_update.evaluate();
        }
        assert!(app.notifications.all().is_empty());
        assert!(app.sounds.events.lock().is_empty());
    }

    /// The prompt file must not grow with every release and must tolerate
    /// what an older or damaged file holds: the newest ten ids per list
    /// (`REMEMBERED`), anything unreadable counts as empty, and a file an
    /// older backend wrote without `when_free` reads as nobody waiting.
    #[test]
    fn the_prompt_file_keeps_the_newest_ten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config/app-update-prompt.json");
        assert_eq!(Record::load(&path), Record::default());

        let mut record = Record::default();
        for n in 0..12 {
            remember(&mut record.skipped, &format!("{n}-aaaaaaaaaaaa"));
        }
        // Twelve ids leave the ten newest, 2 to 11. An id seen again only
        // moves to the newest place: it pushes nothing out.
        remember(&mut record.skipped, "5-aaaaaaaaaaaa");
        remember(&mut record.reported, "1-bbbbbbbbbbbb");
        for n in 0..11 {
            remember(&mut record.when_free, &format!("{n}-cccccccccccc"));
        }
        record.save(&path).expect("saved");
        let loaded = Record::load(&path);
        assert_eq!(loaded, record);
        assert_eq!(loaded.skipped.len(), 10);
        assert_eq!(
            loaded.skipped.first().map(String::as_str),
            Some("2-aaaaaaaaaaaa")
        );
        assert_eq!(
            loaded.skipped.last().map(String::as_str),
            Some("5-aaaaaaaaaaaa")
        );
        assert!(!loaded.skipped.contains(&"1-aaaaaaaaaaaa".to_string()));
        assert_eq!(loaded.when_free.len(), 10);
        assert_eq!(
            loaded.when_free.first().map(String::as_str),
            Some("1-cccccccccccc")
        );

        std::fs::write(
            &path,
            "{\"schema\": 1, \"skipped\": [\"a\", 7, null], \"reported\": 3}",
        )
        .expect("odd file");
        assert_eq!(
            Record::load(&path),
            Record {
                skipped: vec!["a".to_string()],
                reported: vec![],
                when_free: vec![],
            }
        );
        std::fs::write(&path, "not json").expect("damaged file");
        assert_eq!(Record::load(&path), Record::default());
    }

    /// A skipped transaction recorded by an earlier process is read when the
    /// service is built, before any evaluation.
    #[tokio::test]
    async fn a_skip_from_an_earlier_process_is_honoured() {
        let (_dir, app) = app_with(BackendMode::Emulator, |env| {
            let path = &env.paths.app_update_prompt;
            std::fs::create_dir_all(path.parent().expect("parent")).expect("config directory");
            std::fs::write(
                path,
                json!({"schema": 1, "skipped": [TRANSACTION], "reported": []}).to_string(),
            )
            .expect("prompt file");
        });
        app.app_update.attach(&app);
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        assert!(app.notifications.all().is_empty());
    }

    async fn wait_for_prompt(app: &Arc<App>) -> bool {
        for _ in 0..500 {
            if pending_ids(&app.notifications) == [PROMPT] {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// An update staged while the backend was down (a USB stick during a
    /// restart, a stage right before the nightly restart) must still be
    /// offered: `init` evaluates at start, without waiting for an event.
    #[tokio::test]
    async fn init_asks_about_what_is_already_staged() {
        let (_dir, app) = app();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.init(&app);
        assert!(wait_for_prompt(&app).await);
    }

    /// No installer event follows the end of a shot, so without the poll an
    /// update staged during one would never be offered.
    #[tokio::test]
    async fn the_poll_asks_once_the_machine_is_idle() {
        let (_dir, app) = app();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.machine.state.lock().is_idle = false;
        app.app_update.attach(&app);
        app.app_update.start_polling(Duration::from_millis(10));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(pending_ids(&app.notifications).is_empty());
        app.machine.state.lock().is_idle = true;
        assert!(wait_for_prompt(&app).await);
    }

    const STATUS_ROUTE: &str = "/api/v1/update/app";
    const APPLY_ROUTE: &str = "/api/v1/update/app/apply";

    fn schedule_reboot(app: &App) {
        let scheduled = &app.env.paths.system.scheduled_shutdown;
        std::fs::create_dir_all(scheduled.parent().expect("parent")).expect("directory");
        std::fs::write(scheduled, "USEC=1\nMODE=reboot\n").expect("scheduled");
    }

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
    /// `Machine::is_idle()`, no scheduled reboot. What the installer's last
    /// run found in its way (`blocked`) is not one of them.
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

        app.machine.state.lock().is_idle = false;
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(json(&reply)["can_apply"], json!(false));

        app.machine.state.lock().is_idle = true;
        schedule_reboot(&app);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        assert_eq!(json(&reply)["can_apply"], json!(false));
        std::fs::remove_file(&app.env.paths.system.scheduled_shutdown).expect("reboot done");

        let running = claimed(TRANSACTION, RELEASE, "verifying", "dial", None);
        write_status(&app, &running);
        let reply = call(&app, http::Method::GET, STATUS_ROUTE, "").await;
        let mut expected = running;
        expected["can_apply"] = json!(false);
        assert_eq!(json(&reply), expected);
    }

    /// The app's way to approve: the route starts the image's apply unit for
    /// the Dial trigger with the two commands of `start_apply`, answers 202
    /// with the transaction it started, and does not refuse because the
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

    /// An apply must not start in the middle of a shot, before a platform
    /// update's reboot or with nothing staged; each case answers 409 with
    /// `ApplyError`'s text and runs nothing.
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
        app.machine.state.lock().is_idle = false;
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(refusal(&reply), expected("machine is busy"));

        app.machine.state.lock().is_idle = true;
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
                stderr: b"Failed to start meticulous-app-update@dial.service: Unit not found.\n"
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
                "error": "Failed to start meticulous-app-update@dial.service: Unit not found.",
            })
        );

        runner.exit_with("systemctl", 1);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 500);
        assert_eq!(
            json(&reply)["error"],
            "systemctl --no-block start meticulous-app-update@dial.service exited with 1"
        );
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

    /// The first approval on a machine finds an apply unit that never ran;
    /// systemctl then fails to reset it. That must not keep the install from
    /// starting: only the start command decides (`start_apply`).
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
    }

    const BUSY: &str = "app-update-busy-7-3fa9c1d2e4b6";
    const CHOICE: &str = "Update 2026M1603-nightly cannot be installed now: the machine is busy.\nInstall it at 03:00, or soon, when the machine is free?";
    const OTHER_UPDATE: &str =
        "Update 2026M1603-nightly cannot be installed now: another update is being installed.";
    const REBOOT_WAITS: &str = "Update 2026M1603-nightly cannot be installed now.\nA system update is waiting to install at 03:00.";
    const LATER: &str =
        "Update 2026M1603-nightly cannot be installed now.\nIt will be tried again at 03:00.";

    /// A host whose systemctl answers per verb (`start`, `show`,
    /// `is-active`), with what happens while the unit runs.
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

    fn saved(app: &App) -> Value {
        serde_json::from_slice(
            &std::fs::read(&app.env.paths.app_update_prompt).expect("prompt file"),
        )
        .expect("JSON")
    }

    fn set_idle(app: &App, idle: bool) {
        app.machine.state.lock().is_idle = idle;
    }

    /// The machine reported idle and the wait before a soon install is
    /// over (`IDLE_SETTLE`, shortened); tries after one that left the
    /// update staged come `retry_first` later.
    fn settled(app: &App, retry_first: Duration) {
        app.machine.state.lock().idle_since = Some(Instant::now());
        app.app_update.set_timing(Duration::ZERO, retry_first);
    }

    /// The prompt is answered `Update` while a shot runs; the notice appears
    /// once the machine is idle again.
    async fn busy_notice(app: &Arc<App>) {
        write_status(app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        set_idle(app, false);
        assert_eq!(answer(app, PROMPT, Some("Update")).await, 200);
        set_idle(app, true);
        app.app_update.poll();
        assert_eq!(pending_ids(&app.notifications), [BUSY]);
    }

    /// `Update` pressed while a shot, a preheat or a purge runs must not stop
    /// the apps under it, must not take the screen from it, and must tell
    /// the user afterwards that it waits, with a choice: 03:00 (first, what
    /// happens without an answer, `Notice::responses`) or soon. 03:00 is
    /// saved at once, so a backend restart asks nothing again. Texts are
    /// `Notice::message`'s, the id is `busy_id`'s.
    #[tokio::test]
    async fn an_approval_the_machine_cannot_take_now_offers_03_00_or_soon() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        set_idle(&app, false);
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(runner.argvs().is_empty(), "nothing starts during a shot");
        assert!(
            pending_ids(&app.notifications).is_empty(),
            "held during the shot"
        );
        assert_eq!(
            saved(&app),
            json!({"schema": 1, "skipped": [TRANSACTION], "reported": [], "when_free": []})
        );
        let (notifications, service) = restarted(&app);
        set_idle(&app, true);
        service.evaluate();
        assert!(
            notifications.all().is_empty(),
            "not asked again after a restart"
        );

        app.app_update.poll();
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, BUSY);
        assert_eq!(pending[0].message, CHOICE);
        assert_eq!(pending[0].responses, ["At 03:00", "Soon"]);
        assert!(runner.argvs().is_empty());
    }

    /// `At 03:00`, or a notice dismissed without an answer, starts nothing
    /// and is not asked again, in this process or the next.
    #[tokio::test]
    async fn at_03_00_changes_nothing_and_is_not_asked_again() {
        for response in [Some("At 03:00"), None] {
            let (_dir, app, runner) = prepared();
            busy_notice(&app).await;
            assert_eq!(answer(&app, BUSY, response).await, 200);
            app.machine.state.lock().idle_since = Some(Instant::now());
            app.app_update.set_timing(Duration::ZERO, RETRY_FIRST);
            app.app_update.evaluate();
            app.app_update.run_queued();
            assert!(runner.argvs().is_empty(), "{response:?}");
            assert!(pending_ids(&app.notifications).is_empty());
            assert_eq!(saved(&app)["when_free"], json!([]));
            let (notifications, service) = restarted(&app);
            service.evaluate();
            assert!(notifications.all().is_empty());
        }
    }

    /// `Soon` is saved and starts the apply unit only once the machine has
    /// reported idle for a while (`IDLE_SETTLE`): never before the ESP's
    /// first idle status, never right after a shot. A try that leaves the
    /// update staged is not repeated at once.
    #[tokio::test]
    async fn soon_waits_until_the_machine_has_been_idle_a_while() {
        let (_dir, app, runner) = prepared();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        assert_eq!(saved(&app)["when_free"], json!([TRANSACTION]));
        assert!(runner.argvs().is_empty(), "the ESP has not said it is idle");

        app.machine.state.lock().idle_since = Some(Instant::now());
        app.app_update.poll();
        app.app_update.run_queued();
        assert!(runner.argvs().is_empty(), "idle for less than IDLE_SETTLE");

        app.app_update.set_timing(Duration::ZERO, RETRY_FIRST);
        app.app_update.poll();
        app.app_update.run_queued();
        assert_eq!(runner.argvs(), dial_commands());
        app.app_update.poll();
        app.app_update.run_queued();
        assert_eq!(runner.argvs(), dial_commands(), "the next try waits");
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// The installer's run can defer an approved install. The user hears
    /// why from the reason it wrote (`blocked.reason`, `Notice::for_reason`):
    /// a choice only where the cause can end before 03:00 (`machine_busy`,
    /// `db_busy`, `firmware_flash`); another update being installed, a
    /// system update's reboot, or anything else gets `Ok` only.
    #[tokio::test]
    async fn a_run_that_had_to_wait_says_why() {
        for (reason, message, responses) in [
            ("machine_busy", CHOICE, vec!["At 03:00", "Soon"]),
            ("db_busy", CHOICE, vec!["At 03:00", "Soon"]),
            ("firmware_flash", CHOICE, vec!["At 03:00", "Soon"]),
            ("usb_update", OTHER_UPDATE, vec!["Ok"]),
            ("rauc_busy", OTHER_UPDATE, vec!["Ok"]),
            ("reboot_scheduled", REBOOT_WAITS, vec!["Ok"]),
            ("journal_unwritable", LATER, vec!["Ok"]),
            ("not_invented_yet", LATER, vec!["Ok"]),
        ] {
            let (_dir, app, systemd) = with_systemd();
            write_status(&app, &staged(TRANSACTION, RELEASE));
            app.app_update.evaluate();
            defers(&app, &systemd, reason);
            assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
            assert_eq!(systemd.calls.argvs(), dial_commands(), "{reason}");
            let pending = app.notifications.unacknowledged();
            assert_eq!(pending.len(), 1, "{reason}");
            assert_eq!(pending[0].id, BUSY);
            assert_eq!(pending[0].message, message, "{reason}");
            assert_eq!(pending[0].responses, responses, "{reason}");
            assert_eq!(saved(&app)["skipped"], json!([TRANSACTION]));
        }
    }

    /// A run that found another run at work (the installer's apply lock)
    /// leaves no `blocked` of its own: an older one, or none, is not this
    /// approval's reason and shows nothing.
    #[tokio::test]
    async fn a_run_behind_another_run_shows_nothing() {
        for status in [
            staged(TRANSACTION, RELEASE),
            blocked("usb_update", now() - 60.0),
        ] {
            let (_dir, app, runner) = prepared();
            write_status(&app, &status);
            app.app_update.evaluate();
            assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
            assert_eq!(runner.argvs(), dial_commands());
            assert!(pending_ids(&app.notifications).is_empty());
        }
    }

    /// The run the answer starts may restart the backend before it ends:
    /// the install does for a backend release, and so would anything else
    /// that restarts it meanwhile. The answer is kept before the run
    /// starts, so a restarted backend does not ask about the same update
    /// again; 03:00 installs it if the run did not.
    #[tokio::test]
    async fn an_approval_is_kept_before_its_run_starts() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        let seen = Arc::new(Mutex::new(None));
        {
            let app = Arc::downgrade(&app);
            let seen = seen.clone();
            *systemd.during_start.lock() = Some(Box::new(move || {
                if let Some(app) = app.upgrade() {
                    *seen.lock() = Some(saved(&app)["skipped"].clone());
                }
            }));
        }
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert_eq!(*seen.lock(), Some(json!([TRANSACTION])));
        let (notifications, service) = restarted(&app);
        service.evaluate();
        assert!(
            notifications.all().is_empty(),
            "not asked again after a restart"
        );
    }

    /// A start systemd refused (start limit, a missing unit) is tried again
    /// only at 03:00, and the user is told so. A run that failed and that
    /// systemd restarts by itself (`Restart=on-failure`, `auto-restart`)
    /// shows nothing: that run decides.
    #[tokio::test]
    async fn a_start_systemd_refuses_says_it_is_tried_at_03_00() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        systemd.answer("start", 1, "");
        systemd.answer("show", 0, "failed\n");
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message, LATER);
        assert_eq!(pending[0].responses, ["Ok"]);

        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        systemd.answer("start", 1, "");
        systemd.answer("show", 0, "auto-restart\n");
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(pending_ids(&app.notifications).is_empty());
        assert_eq!(
            systemd
                .calls
                .argvs()
                .last()
                .map(|argv| argv.join(" "))
                .as_deref(),
            Some("systemctl show --property=SubState --value meticulous-app-update@dial.service")
        );
    }

    /// A run deferred while a shot started meanwhile: the notice waits for
    /// the end of the shot, and 03:00 is saved already, so a restart before
    /// it is shown asks nothing again.
    #[tokio::test]
    async fn a_deferral_notice_waits_for_the_end_of_a_shot() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        let weak = Arc::downgrade(&app);
        *systemd.during_start.lock() = Some(Box::new(move || {
            if let Some(app) = weak.upgrade() {
                write_status(&app, &blocked("db_busy", now()));
                set_idle(&app, false);
            }
        }));
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(pending_ids(&app.notifications).is_empty());
        assert_eq!(saved(&app)["skipped"], json!([TRANSACTION]));
        let (notifications, service) = restarted(&app);
        set_idle(&app, true);
        service.evaluate();
        assert!(notifications.all().is_empty());

        app.app_update.poll();
        assert_eq!(pending_ids(&app.notifications), [BUSY]);
    }

    /// A held notice about a transaction that left `staged` (03:00 took it,
    /// a newer bundle replaced it) is never shown.
    #[tokio::test]
    async fn a_held_notice_goes_with_its_transaction() {
        let (_dir, app, _runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        set_idle(&app, false);
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applying", "timer", None),
        );
        app.app_update.evaluate();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        set_idle(&app, true);
        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// An answer that arrives while a system update waits for its reboot
    /// starts nothing and offers nothing but `Ok`: the reboot boots the
    /// other slot, where this transaction does not exist.
    #[tokio::test]
    async fn a_scheduled_reboot_says_why_and_offers_nothing() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        schedule_reboot(&app);
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(runner.argvs().is_empty());
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message, REBOOT_WAITS);
        assert_eq!(pending[0].responses, ["Ok"]);
    }

    /// A prompt left open when a system update schedules its reboot offers
    /// an install the installer would defer: it is withdrawn, and asked
    /// again once the reboot is no longer scheduled.
    #[tokio::test]
    async fn a_prompt_is_withdrawn_while_a_reboot_is_scheduled() {
        let (_dir, app, _runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        schedule_reboot(&app);
        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());
        std::fs::remove_file(&app.env.paths.system.scheduled_shutdown).expect("reboot cancelled");
        app.app_update.poll();
        assert_eq!(pending_ids(&app.notifications), [PROMPT]);
    }

    /// `Soon` survives a backend restart (the nightly one included): the
    /// next process asks nothing and starts the install once the machine is
    /// free, once.
    #[tokio::test]
    async fn soon_survives_a_restart_and_does_not_ask_again() {
        let (_dir, app, runner) = prepared();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        let (notifications, service) = restarted(&app);
        service.evaluate();
        assert!(notifications.all().is_empty());
        assert!(runner.argvs().is_empty());

        app.machine.state.lock().idle_since = Some(Instant::now());
        service.set_timing(Duration::ZERO, RETRY_FIRST);
        service.evaluate();
        service.run_queued();
        service.evaluate();
        service.run_queued();
        assert_eq!(runner.argvs(), dial_commands());
        assert!(notifications.all().is_empty());
    }

    /// `Soon` is for the release the user saw: a newer one staged meanwhile
    /// gets its own prompt and is not installed by the earlier answer. An
    /// open notice about the older one is withdrawn.
    #[tokio::test]
    async fn a_newer_release_is_not_installed_by_an_earlier_soon() {
        let later = "8-0a1b2c3d4e5f";
        let (_dir, app, runner) = prepared();
        busy_notice(&app).await;
        write_status(&app, &staged(later, "2026M1604-nightly"));
        app.app_update.evaluate();
        assert_eq!(
            pending_ids(&app.notifications),
            [format!("app-update-prompt-{later}")]
        );

        let (_dir, app, runner2) = prepared();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        write_status(&app, &staged(later, "2026M1604-nightly"));
        settled(&app, RETRY_FIRST);
        app.app_update.evaluate();
        app.app_update.run_queued();
        assert!(runner.argvs().is_empty());
        assert!(runner2.argvs().is_empty());
        assert_eq!(
            pending_ids(&app.notifications),
            [format!("app-update-prompt-{later}")]
        );
    }

    /// When 03:00 installs it first, a notice still open is withdrawn and
    /// nothing is said or started: the night stays silent.
    #[tokio::test]
    async fn soon_ends_quietly_when_03_00_installs_it() {
        let (_dir, app, runner) = prepared();
        busy_notice(&app).await;
        app.sounds.events.lock().clear();
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applied", "timer", Some(now())),
        );
        app.app_update.evaluate();
        assert!(pending_ids(&app.notifications).is_empty());

        let (_dir, app, runner2) = prepared();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        settled(&app, RETRY_FIRST);
        app.sounds.events.lock().clear();
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applied", "timer", Some(now())),
        );
        app.app_update.evaluate();
        app.app_update.run_queued();
        assert!(pending_ids(&app.notifications).is_empty());
        assert!(app.sounds.events.lock().is_empty());
        assert!(runner.argvs().is_empty());
        assert!(runner2.argvs().is_empty());
    }

    /// An install the user wanted soon is the user's (trigger `dial`), so it
    /// says how it ended, once.
    #[tokio::test]
    async fn a_soon_install_reports_its_result() {
        let (_dir, app, _runner) = prepared();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        write_status(
            &app,
            &claimed(TRANSACTION, RELEASE, "applied", "dial", Some(now())),
        );
        app.app_update.evaluate();
        app.app_update.evaluate();
        let pending = app.notifications.unacknowledged();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message, "Update 2026M1603-nightly installed.");
    }

    /// A try that has to wait again shows nothing (the user was told once)
    /// and is not repeated before the wait (`RETRY_FIRST`, doubling); an
    /// installer event or the end of a RAUC run ends the wait, through the
    /// D-Bus monitor.
    #[tokio::test]
    async fn a_try_that_waits_again_shows_nothing_and_backs_off() {
        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        defers(&app, &systemd, "rauc_busy");
        settled(&app, Duration::from_secs(3600));
        app.app_update.evaluate();
        app.app_update.run_queued();
        assert_eq!(systemd.starts(), 1);
        assert!(pending_ids(&app.notifications).is_empty());
        app.app_update.evaluate();
        app.app_update.run_queued();
        assert_eq!(systemd.starts(), 1, "waits an hour");

        for event in [
            crate::dbus_monitor::DbusEvent::new(
                "de.pengutronix.rauc.Installer",
                "Completed",
                vec![crate::dbus_monitor::DValue::Int(0)],
            ),
            crate::dbus_monitor::DbusEvent::new(
                "com.Meticulous.Handler.AppUpdate",
                "StateChanged",
                vec![crate::dbus_monitor::DValue::Str("staged".into())],
            ),
        ] {
            let before = systemd.starts();
            app.dbus.dispatch(&event);
            app.app_update.run_queued();
            assert_eq!(systemd.starts(), before + 1, "{event:?}");
        }
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// A shot that starts between the decision to install soon and the start
    /// stops it (`ready`), silently, and the next try waits.
    #[tokio::test]
    async fn a_shot_before_the_start_of_a_soon_install_stops_it() {
        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        settled(&app, Duration::from_secs(3600));
        {
            // The worker `evaluate` spawns waits until the shot started.
            let _worker = app.app_update.working.lock();
            app.app_update.evaluate();
            set_idle(&app, false);
        }
        app.app_update.run_queued();
        assert!(systemd.calls.argvs().is_empty());
        set_idle(&app, true);
        app.app_update.evaluate();
        app.app_update.run_queued();
        assert!(systemd.calls.argvs().is_empty(), "waits for its next try");
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// Soon tries stop for this process when they cannot succeed: after
    /// `START_FAILURES_MAX` starts systemd refused, or a journal the
    /// installer cannot write. 03:00 still tries.
    #[tokio::test]
    async fn soon_gives_up_on_what_does_not_clear() {
        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        systemd.answer("start", 1, "");
        settled(&app, Duration::ZERO);
        for _ in 0..5 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), START_FAILURES_MAX as usize);

        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        defers(&app, &systemd, "journal_unwritable");
        settled(&app, Duration::ZERO);
        for _ in 0..3 {
            app.app_update.on_event();
            app.app_update.run_queued();
        }
        assert_eq!(systemd.starts(), 1);
        assert!(pending_ids(&app.notifications).is_empty());
    }

    /// A run that outlives `RUN_TIMEOUT` is not started again while systemd
    /// says it runs; once it ended the next try may start. The user who
    /// pressed `Update` hears nothing about it: the run decides.
    #[tokio::test]
    async fn a_run_that_outlives_the_wait_is_not_started_twice() {
        let (_dir, app, systemd) = with_systemd();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        app.app_update.evaluate();
        systemd.times_out();
        assert_eq!(answer(&app, PROMPT, Some("Update")).await, 200);
        assert!(pending_ids(&app.notifications).is_empty());

        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        systemd.times_out();
        systemd.answer("is-active", 3, "activating\n");
        settled(&app, Duration::ZERO);
        app.app_update.evaluate();
        app.app_update.run_queued();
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

    /// The notification manager runs the callback twice: `Soon` is saved
    /// once and starts one install.
    #[tokio::test]
    async fn the_notice_callback_running_twice_arms_once() {
        let (_dir, app, systemd) = with_systemd();
        busy_notice(&app).await;
        settled(&app, Duration::from_secs(3600));
        assert_eq!(answer(&app, BUSY, Some("Soon")).await, 200);
        app.app_update.run_queued();
        assert_eq!(saved(&app)["when_free"], json!([TRANSACTION]));
        assert_eq!(systemd.starts(), 1);
    }

    /// The app's route answers for itself: neither a refusal nor a run that
    /// defers puts a notice on the Dial, and it does not wait for the run.
    #[tokio::test]
    async fn the_apply_route_posts_no_notice() {
        let (_dir, app, runner) = prepared();
        write_status(&app, &staged(TRANSACTION, RELEASE));
        set_idle(&app, false);
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 409);
        set_idle(&app, true);
        write_status(&app, &blocked("machine_busy", now()));
        let reply = call(&app, http::Method::POST, APPLY_ROUTE, "").await;
        assert_eq!(reply.status_code(), 202);
        app.app_update.run_queued();
        app.app_update.evaluate();
        assert_eq!(runner.argvs(), apply_commands());
        assert_eq!(
            pending_ids(&app.notifications),
            [PROMPT],
            "only the prompt nobody answered"
        );
    }
}
