//! App updates the user approves. The image's installer
//! (`meticulous-app-update`) stages a release of the apps and records what it
//! is doing in a status file; this service turns that file into a prompt on
//! the Dial (`Skip` or `Update`), starts the installer's apply step when the
//! user approves, and says how an approved install ended. The Python backend
//! has no counterpart.
//!
//! There is no progress notification on purpose: any pending notification
//! keeps a restarted Dial from reaching its home screen, and the installer
//! waits for that screen before it accepts an update. Updates the installer
//! applies on its own (at 03:00, at boot) show nothing either, so no sound
//! plays at night and nothing is left on the screen in the morning.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::host::Host;
use crate::notifications::{Notification, NotificationManager, now_seconds, responses};

/// The unit of the machine image that applies what is staged, on the user's
/// request.
pub const APPLY_UNIT: &str = "meticulous-app-update@dial.service";
const PROMPT_ID_PREFIX: &str = "app-update-prompt-";
const RESULT_ID_PREFIX: &str = "app-update-result-";
/// How long a staged update the user could not be asked about yet (a shot is
/// running, a reboot is scheduled) waits before the next look.
pub const POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Both calls only queue work in systemd.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(10);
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
}

/// The prompt file: which staged transactions the user skipped (they are not
/// asked again after a restart) and which results were already shown.
#[derive(Debug, Clone, Default, PartialEq)]
struct Record {
    skipped: Vec<String>,
    reported: Vec<String>,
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

/// What the answer to a prompt asks for, done off the request handler.
#[derive(Debug, Clone, PartialEq)]
enum Work {
    Apply(String),
    Skip(String),
}

type IdleProbe = Arc<dyn Fn() -> bool + Send + Sync>;

struct State {
    record: Record,
    /// Transactions this process has asked about. The notifications live in
    /// memory, so after a restart an unanswered one is asked about again.
    prompted: HashSet<String>,
    /// The transaction whose prompt may still be on the screen.
    open_prompt: Option<String>,
    /// Transactions whose prompt was answered; the answer is taken once.
    answered: HashSet<String>,
    queue: VecDeque<Work>,
    /// A staged transaction is waiting for the moment the user can be asked.
    waiting: bool,
    /// `Machine::is_idle`, once the machine exists.
    idle: Option<IdleProbe>,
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
                open_prompt: None,
                answered: HashSet::new(),
                queue: VecDeque::new(),
                waiting: false,
                idle: None,
            }),
            evaluating: Mutex::new(()),
            working: Mutex::new(()),
        })
    }

    /// Let the service ask the machine whether it is idle. Until then it
    /// counts as busy: nobody is asked and nothing is started.
    pub fn attach(&self, app: &Arc<App>) {
        let app = Arc::downgrade(app);
        self.state.lock().idle = Some(Arc::new(move || {
            app.upgrade().is_some_and(|app| app.machine.is_idle())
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

    fn machine_idle(&self) -> bool {
        let probe = self.state.lock().idle.clone();
        probe.is_some_and(|idle| idle())
    }

    /// A platform update that waits for its reboot: the installer does not
    /// apply app updates until then, so there is nothing to offer.
    fn reboot_scheduled(&self) -> bool {
        self.scheduled_shutdown.exists()
    }

    /// Read the status again and bring the notifications in line with it.
    pub fn evaluate(self: &Arc<Self>) {
        let _one_at_a_time = self.evaluating.lock();
        let status = Status::read(&self.status_file);
        let staged = status.staged();

        let open = self.state.lock().open_prompt.clone();
        if let Some(open) = open
            && staged.as_ref().map(|tx| tx.id.as_str()) != Some(open.as_str())
        {
            self.withdraw(&open);
            self.state.lock().open_prompt = None;
        }

        let mut waiting = false;
        if let Some(tx) = &staged {
            let ask = {
                let state = self.state.lock();
                !state.record.skipped.contains(&tx.id) && !state.prompted.contains(&tx.id)
            };
            if ask {
                if self.machine_idle() && !self.reboot_scheduled() {
                    self.post_prompt(tx);
                } else {
                    waiting = true;
                }
            }
        } else if let Some(tx) = status.transaction() {
            self.report_result(status.state(), &tx);
        }
        self.state.lock().waiting = waiting;
    }

    fn post_prompt(self: &Arc<Self>, tx: &Transaction) {
        {
            let mut state = self.state.lock();
            state.prompted.insert(tx.id.clone());
            state.open_prompt = Some(tx.id.clone());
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
        prompt.id = prompt_id(&tx.id);
        tracing::info!("App update {} is staged, asking the user", tx.id);
        self.notifications.add(prompt);
    }

    /// Take a prompt off the screen that no longer describes what is staged.
    fn withdraw(&self, transaction: &str) {
        let id = prompt_id(transaction);
        let listed = self
            .notifications
            .unacknowledged()
            .iter()
            .any(|notification| notification.id == id);
        if !listed {
            return;
        }
        tracing::info!("App update {transaction} is no longer staged, withdrawing its prompt");
        // A running Dial drops a notification that arrives with no message
        // and no image; acknowledging it takes it off the list a Dial reads
        // when it starts. The replacement has no callback, so this is not an
        // answer.
        let mut emptied = Notification::new("");
        emptied.id = id.clone();
        self.notifications.add(emptied);
        self.notifications.acknowledge(&id, None);
    }

    /// The prompt's callback. The notification manager runs it twice for one
    /// acknowledgement, inside the request handler, so it only reads the
    /// answer, takes it once and queues what follows.
    fn prompt_answered(self: &Arc<Self>, transaction: &str) {
        let id = prompt_id(transaction);
        let response = self
            .notifications
            .all()
            .into_iter()
            .rev()
            .find(|notification| notification.id == id && notification.acknowledged)
            .and_then(|notification| notification.response);
        let work = match response.as_deref() {
            Some(responses::UPDATE) => Work::Apply(transaction.to_string()),
            Some(responses::SKIP) => Work::Skip(transaction.to_string()),
            // Dismissed without an answer: the installer applies it at 03:00.
            _ => return,
        };
        {
            let mut state = self.state.lock();
            if !state.answered.insert(transaction.to_string()) {
                return;
            }
            state.queue.push_back(work);
        }
        let service = self.clone();
        let run = move || service.run_queued();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(run)),
            Err(_) => {
                if let Err(error) = std::thread::Builder::new()
                    .name("AppUpdate".into())
                    .spawn(run)
                {
                    tracing::error!("Cannot handle the app update answer: {error}");
                }
            }
        }
    }

    fn next_work(&self) -> Option<Work> {
        self.state.lock().queue.pop_front()
    }

    /// Do what the answered prompts asked for. Safe to call at any time: it
    /// returns once the queue is empty and nothing is being worked on.
    pub fn run_queued(&self) {
        let _one_at_a_time = self.working.lock();
        while let Some(work) = self.next_work() {
            match work {
                Work::Apply(transaction) => match self.start_apply(Some(&transaction)) {
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        "App update {transaction} was approved but not started: {error}"
                    ),
                },
                Work::Skip(transaction) => {
                    tracing::info!("App update {transaction} skipped, it installs at 03:00");
                    let record = {
                        let mut state = self.state.lock();
                        remember(&mut state.record.skipped, &transaction);
                        state.record.clone()
                    };
                    self.save(&record);
                }
            }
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
    /// its way is not a reason to refuse: its run decides.
    pub fn apply(&self) -> Result<String, ApplyError> {
        self.start_apply(None)
    }

    /// `only` is the transaction a prompt asked about: an approval never
    /// starts the install of another one that was staged meanwhile.
    fn start_apply(&self, only: Option<&str>) -> Result<String, ApplyError> {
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
        self.systemctl(&["systemctl", "--no-block", "start", APPLY_UNIT])
            .map_err(ApplyError::Systemctl)?;
        tracing::info!("App update {transaction}: started {APPLY_UNIT}");
        Ok(transaction)
    }

    fn systemctl(&self, argv: &[&str]) -> Result<(), String> {
        match self.host.run_with_timeout(argv, SYSTEMCTL_TIMEOUT) {
            Ok(output) if output.success() => Ok(()),
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if stderr.is_empty() {
                    Err(format!(
                        "{} exited with {}",
                        argv.join(" "),
                        output.returncode()
                    ))
                } else {
                    Err(stderr)
                }
            }
            Err(error) => Err(format!("{}: {error}", argv.join(" "))),
        }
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
            json!({"schema": 1, "skipped": [TRANSACTION], "reported": []})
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
        assert_eq!(runner.argvs(), apply_commands());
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
        assert_eq!(runner.argvs(), apply_commands());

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
    /// (`REMEMBERED`), anything unreadable counts as empty.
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
}
