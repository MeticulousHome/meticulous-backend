pub mod client;
pub mod protocol;
pub mod state;
pub mod topics;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;

use crate::app::App;
use crate::images::WARNING_TRIANGLE_IMAGE;
use crate::notifications::{Notification, NotificationManager, responses};
use client::{StoredMessage, fetch_messages, stream_sse};
use protocol::{
    KIND_ALERT, KIND_MAINTENANCE, KIND_RETRACT, Message, Priority, TrustStore, verify_envelope,
};
use state::BrokerState;

/// Minimum plausible Unix timestamp (2025-01-01T00:00:00Z). When the machine's clock is
/// below this threshold (e.g., 1970/2020 before NTP sync finishes), expiry rejection is deferred.
pub const MIN_VALID_UNIX_TIMESTAMP: i64 = 1_735_689_600;
const STATE_FILE_NAME: &str = "notification-broker-state.json";
const PAGE_LIMIT: usize = 100;

/// Returns whether the machine's wall clock is plausible enough to enforce `expires_at`.
pub fn is_clock_plausible(now_unix: i64) -> bool {
    now_unix >= MIN_VALID_UNIX_TIMESTAMP
}

#[derive(Debug, Clone)]
pub struct NotificationBrokerConfig {
    pub base_url: Option<String>,
    pub trust_store: TrustStore,
    pub state_path: PathBuf,
}

impl NotificationBrokerConfig {
    pub fn from_lookup(config_dir: &Path, lookup: &impl Fn(&str) -> Option<String>) -> Self {
        let base_url = lookup("NOTIFICATION_BROKER_URL")
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        let pubkeys_json = lookup("NOTIFICATION_BROKER_PUBKEYS_JSON")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let revoked_csv = lookup("NOTIFICATION_BROKER_REVOKED_KIDS").unwrap_or_default();

        let trust_store = match pubkeys_json {
            Some(ref json) => match TrustStore::from_json_map(json, &revoked_csv) {
                Ok(store) => store,
                Err(err) => {
                    tracing::warn!("Invalid NOTIFICATION_BROKER_PUBKEYS_JSON: {err}");
                    TrustStore::new()
                }
            },
            None => TrustStore::new(),
        };

        Self {
            base_url,
            trust_store,
            state_path: config_dir.join(STATE_FILE_NAME),
        }
    }
}

/// Hook called for each newly verified, deduplicated message from the Edge Gateway.
pub trait MessageHandler: Send + Sync {
    fn on_message(&self, seq: u64, msg: &Message);
}

#[derive(Debug, Default)]
pub struct LoggingMessageHandler;

impl MessageHandler for LoggingMessageHandler {
    fn on_message(&self, seq: u64, msg: &Message) {
        tracing::info!(
            seq,
            id = %msg.id,
            topic = %msg.topic,
            kind = %msg.kind,
            title = %msg.content.title,
            "Verified broker notification"
        );
    }
}

#[derive(Clone)]
struct PendingDialNotification {
    id: String,
    expires_at: i64,
    notification: Notification,
}

pub struct NotificationBrokerService {
    config: NotificationBrokerConfig,
    client: reqwest::Client,
    state: Mutex<BrokerState>,
    handler: Arc<dyn MessageHandler>,
    pending_dial: parking_lot::Mutex<Vec<PendingDialNotification>>,
    dial_suppressed_callbacks: parking_lot::Mutex<BTreeMap<String, Arc<AtomicBool>>>,
}

impl NotificationBrokerService {
    pub fn new(config_dir: &Path, lookup: &impl Fn(&str) -> Option<String>) -> Self {
        Self::with_handler(
            NotificationBrokerConfig::from_lookup(config_dir, lookup),
            Arc::new(LoggingMessageHandler),
        )
    }

    pub fn with_handler(
        config: NotificationBrokerConfig,
        handler: Arc<dyn MessageHandler>,
    ) -> Self {
        let state = match BrokerState::open(&config.state_path) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(
                    "Failed to open notification broker state {}: {err}; starting fresh",
                    config.state_path.display()
                );
                BrokerState::open(config.state_path.with_extension("fallback.json")).unwrap_or_else(
                    |_| {
                        // In-memory-safe fallback if directory is unwritable.
                        let tmp = std::env::temp_dir().join("meticulous-notification-broker.json");
                        BrokerState::open(&tmp)
                            .unwrap_or_else(|_| panic!("unreachable temp fallback for BrokerState"))
                    },
                )
            }
        };
        let client = reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            state: Mutex::new(state),
            handler,
            pending_dial: parking_lot::Mutex::new(Vec::new()),
            dial_suppressed_callbacks: parking_lot::Mutex::new(BTreeMap::new()),
        }
    }

    pub fn has_explicit_url(&self) -> bool {
        self.config.base_url.is_some()
    }

    pub fn is_enabled(&self) -> bool {
        self.config.base_url.is_some() && self.config.trust_store.has_active_keys()
    }

    pub async fn last_seq(&self) -> u64 {
        self.state.lock().await.last_seq()
    }

    pub fn pending_dial_count(&self) -> usize {
        self.pending_dial.lock().len()
    }

    /// Processes a verified message for Dial display/retraction:
    /// - `kind == "retract"` cancels pending or active Dial notifications matching `data.target_id`.
    /// - `priority == High` builds a Dial `Notification` (`[Ok]`), delivering immediately when
    ///   `is_idle` is true or queuing until the machine returns to idle.
    pub fn handle_dial_message(
        &self,
        is_idle: bool,
        notifications: &NotificationManager,
        seq: u64,
        msg: &Message,
        _now_unix: i64,
    ) {
        tracing::info!(
            seq,
            id = %msg.id,
            topic = %msg.topic,
            kind = %msg.kind,
            priority = ?msg.delivery.priority,
            persist_across_reboot = msg.delivery.persist_across_reboot,
            "Processed broker message for machine"
        );

        if msg.kind == KIND_RETRACT {
            if let Some(target_id) = msg.data.get("target_id").and_then(|v| v.as_str()) {
                self.pending_dial
                    .lock()
                    .retain(|pending| pending.id != target_id);
                if let Some(suppressed) = self.dial_suppressed_callbacks.lock().remove(target_id) {
                    suppressed.store(true, Ordering::SeqCst);
                }
                let cleared = notifications.acknowledge(target_id, Some("Retracted".to_string()));
                tracing::info!(
                    target_id,
                    cleared_active = cleared,
                    "Retracted broker notification on device"
                );
            }
            return;
        }

        if msg.delivery.priority != Priority::High {
            return;
        }

        let mut text = format!("{}\n\n{}", msg.content.title, msg.content.body);
        if let Some(url) = msg
            .content
            .action_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            text.push_str("\n\n");
            text.push_str(url);
        }

        let suppressed = Arc::new(AtomicBool::new(false));
        let suppressed_cb = suppressed.clone();
        let logged_once = Arc::new(AtomicBool::new(false));
        let msg_id = msg.id.clone();
        let msg_topic = msg.topic.clone();
        let msg_kind = msg.kind.clone();

        let mut notif =
            Notification::with_responses(text, &[responses::OK]).callback(Arc::new(move || {
                if suppressed_cb.load(Ordering::SeqCst) {
                    return;
                }
                if !logged_once.swap(true, Ordering::SeqCst) {
                    tracing::info!(
                        id = %msg_id,
                        topic = %msg_topic,
                        kind = %msg_kind,
                        response = responses::OK,
                        "User acknowledged broker notification on Dial"
                    );
                }
            }));
        notif.id = msg.id.clone();
        if matches!(msg.kind.as_str(), KIND_ALERT | KIND_MAINTENANCE) {
            notif = notif.image(WARNING_TRIANGLE_IMAGE);
        }

        self.dial_suppressed_callbacks
            .lock()
            .insert(msg.id.clone(), suppressed);

        if is_idle {
            notifications.add(notif);
        } else {
            self.pending_dial.lock().push(PendingDialNotification {
                id: msg.id.clone(),
                expires_at: msg.expires_at,
                notification: notif,
            });
            tracing::info!(
                id = %msg.id,
                "Queued high-priority Dial notification until machine is idle"
            );
        }
    }

    /// Flushes queued Dial notifications once the machine is idle, dropping any expired entries.
    pub fn flush_pending_dial(
        &self,
        is_idle: bool,
        notifications: &NotificationManager,
        now_unix: i64,
    ) {
        if !is_idle {
            return;
        }
        let queued = {
            let mut guard = self.pending_dial.lock();
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };

        let enforce_expiry = is_clock_plausible(now_unix);
        for item in queued {
            if enforce_expiry && now_unix > item.expires_at {
                self.dial_suppressed_callbacks.lock().remove(&item.id);
                tracing::info!(id = %item.id, "Dropped expired pending Dial notification");
                continue;
            }
            notifications.add(item.notification);
        }
    }

    pub async fn sync_once_for_app(
        &self,
        app: &App,
        topics: &[String],
        now_unix: i64,
    ) -> Result<(), client::ClientError> {
        self.sync_once_with(topics, now_unix, |seq, msg, ts| {
            self.handle_dial_message(app.machine.is_idle(), &app.notifications, seq, msg, ts);
        })
        .await
    }

    pub async fn sync_once(
        &self,
        topics: &[String],
        now_unix: i64,
    ) -> Result<(), client::ClientError> {
        self.sync_once_with(topics, now_unix, |seq, msg, _| {
            self.handler.on_message(seq, msg);
        })
        .await
    }

    async fn sync_once_with<F>(
        &self,
        topics: &[String],
        now_unix: i64,
        mut on_accepted: F,
    ) -> Result<(), client::ClientError>
    where
        F: FnMut(u64, &Message, i64),
    {
        let Some(base_url) = self.config.base_url.as_deref() else {
            return Ok(());
        };
        if topics.is_empty() || !self.config.trust_store.has_active_keys() {
            return Ok(());
        }

        let (newly_added, initial_last_seq) = {
            let guard = self.state.lock().await;
            (guard.newly_added_topics(topics), guard.last_seq())
        };

        if !newly_added.is_empty() && newly_added.len() == topics.len() && initial_last_seq == 0 {
            self.catch_up_topics(base_url, topics, 0, true, now_unix, &mut on_accepted)
                .await?;
            let mut guard = self.state.lock().await;
            guard.mark_topics_known(topics);
            let _ = guard.save();
            return Ok(());
        }

        if !newly_added.is_empty() {
            self.catch_up_topics(base_url, &newly_added, 0, false, now_unix, &mut on_accepted)
                .await?;
            let mut guard = self.state.lock().await;
            guard.mark_topics_known(&newly_added);
            let _ = guard.save();
        }

        self.catch_up_topics(
            base_url,
            topics,
            initial_last_seq,
            true,
            now_unix,
            &mut on_accepted,
        )
        .await
    }

    async fn catch_up_topics<F>(
        &self,
        base_url: &str,
        topics: &[String],
        initial_after_seq: u64,
        advance_cursor: bool,
        now_unix: i64,
        on_accepted: &mut F,
    ) -> Result<(), client::ClientError>
    where
        F: FnMut(u64, &Message, i64),
    {
        let mut after_seq = initial_after_seq;
        loop {
            let page =
                fetch_messages(&self.client, base_url, topics, after_seq, PAGE_LIMIT).await?;
            for item in &page.messages {
                if let Some(msg) = self
                    .process_stored_message_inner(item, topics, now_unix, advance_cursor)
                    .await
                {
                    on_accepted(item.seq, &msg, now_unix);
                }
            }
            if advance_cursor {
                let mut guard = self.state.lock().await;
                guard.advance_seq(page.last_seq);
                let _ = guard.save();
            }
            if !page.has_more || page.last_seq <= after_seq {
                break;
            }
            after_seq = page.last_seq;
        }
        Ok(())
    }

    pub async fn process_stored_message(
        &self,
        item: &StoredMessage,
        allowed_topics: &[String],
        now_unix: i64,
        advance_cursor: bool,
    ) -> bool {
        if let Some(msg) = self
            .process_stored_message_inner(item, allowed_topics, now_unix, advance_cursor)
            .await
        {
            self.handler.on_message(item.seq, &msg);
            true
        } else {
            false
        }
    }

    async fn process_stored_message_inner(
        &self,
        item: &StoredMessage,
        allowed_topics: &[String],
        now_unix: i64,
        advance_cursor: bool,
    ) -> Option<Message> {
        if !allowed_topics.iter().any(|t| t == &item.topic) {
            return None;
        }
        let enforce_expiry = is_clock_plausible(now_unix);
        let msg = match verify_envelope(
            &item.envelope,
            &item.topic,
            now_unix,
            &self.config.trust_store,
            enforce_expiry,
        ) {
            Ok(msg) => msg,
            Err(err) => {
                tracing::warn!(
                    seq = item.seq,
                    topic = %item.topic,
                    "Rejected broker message: {err}"
                );
                return None;
            }
        };

        let accepted = {
            let mut guard = self.state.lock().await;
            if guard.is_seen(&msg.id) {
                if advance_cursor {
                    guard.advance_seq(item.seq);
                    let _ = guard.save();
                }
                false
            } else {
                let seq_to_store = if advance_cursor {
                    item.seq
                } else {
                    guard.last_seq()
                };
                guard.record_seen(
                    &msg.id,
                    msg.expires_at,
                    seq_to_store,
                    now_unix,
                    enforce_expiry,
                );
                let _ = guard.save();
                true
            }
        };

        accepted.then_some(msg)
    }

    pub async fn run_stream_once(&self, topics: &[String]) -> Result<(), client::ClientError> {
        self.run_stream_once_with(topics, |seq, msg, _| {
            self.handler.on_message(seq, msg);
        })
        .await
    }

    pub async fn run_stream_once_for_app(
        &self,
        app: &App,
        topics: &[String],
    ) -> Result<(), client::ClientError> {
        self.run_stream_once_with(topics, |seq, msg, ts| {
            self.handle_dial_message(app.machine.is_idle(), &app.notifications, seq, msg, ts);
        })
        .await
    }

    async fn run_stream_once_with<F>(
        &self,
        topics: &[String],
        mut on_accepted: F,
    ) -> Result<(), client::ClientError>
    where
        F: FnMut(u64, &Message, i64),
    {
        let Some(base_url) = self.config.base_url.as_deref() else {
            return Ok(());
        };
        if topics.is_empty() || !self.config.trust_store.has_active_keys() {
            return Ok(());
        }
        let after_seq = self.last_seq().await;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StoredMessage>(64);
        let topics_vec = topics.to_vec();
        let client = self.client.clone();
        let base = base_url.to_string();

        let stream_task = tokio::spawn(async move {
            stream_sse(&client, &base, &topics_vec, after_seq, |msg| {
                let _ = tx.try_send(msg);
            })
            .await
        });

        while let Some(item) = rx.recv().await {
            let now_unix = chrono::Utc::now().timestamp();
            if let Some(msg) = self
                .process_stored_message_inner(&item, topics, now_unix, true)
                .await
            {
                on_accepted(item.seq, &msg, now_unix);
            }
        }

        match stream_task.await {
            Ok(res) => res,
            Err(err) => Err(client::ClientError::Http(err.to_string())),
        }
    }
}

/// Long-running worker spawned after HTTP listener startup. Performs catch-up then listens
/// on the Edge Gateway SSE stream, reconnecting with exponential backoff (2s..60s), while
/// flushing queued high-priority Dial notifications whenever the machine is idle.
pub async fn run_worker(app: Arc<App>) {
    if !app.notification_broker.is_enabled() {
        return;
    }

    let idle_app = app.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;
            if idle_app.notification_broker.pending_dial_count() > 0 {
                idle_app.notification_broker.flush_pending_dial(
                    idle_app.machine.is_idle(),
                    &idle_app.notifications,
                    chrono::Utc::now().timestamp(),
                );
            }
        }
    });

    let mut backoff = Duration::from_secs(2);
    loop {
        let topics = topics::topics_from_app(&app);
        if topics.is_empty() {
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }

        let now_unix = chrono::Utc::now().timestamp();
        match app
            .notification_broker
            .sync_once_for_app(&app, &topics, now_unix)
            .await
        {
            Ok(()) => {
                backoff = Duration::from_secs(2);
                if let Err(err) = app
                    .notification_broker
                    .run_stream_once_for_app(&app, &topics)
                    .await
                {
                    tracing::debug!("Notification broker stream ended: {err}");
                }
            }
            Err(err) => {
                tracing::debug!("Notification broker catch-up failed: {err}");
            }
        }

        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}
