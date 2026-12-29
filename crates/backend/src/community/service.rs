//! Background Community sync worker and command API owned by the Rust backend.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::app::App;
use crate::pour_over_session::PourOverLiveState;
use crate::unified_profiles;

use super::crypto;
use super::live_relay::{
    LiveTapEvent, TAP_CAPACITY, is_active_espresso_status, is_active_pour_over_stage,
};
use super::state::{
    CommunityStatus, EnrollmentState, PersistentState, ProfileSlotBaseline, ProfileSyncState,
    QueuedShot, Storage,
};

const ENROLLMENT_TTL_SECONDS: i64 = 600;
const ENROLLMENT_EXCHANGE_GRACE_SECONDS: i64 = 300;
const TOKEN_REFRESH_LEAD_SECONDS: i64 = 30;
const MAX_QUEUE_LEN: usize = 256;
const MAX_DELIVERIES_PER_TICK: usize = 10;
const DEFAULT_IDLE_POLL_MS: u64 = 20_000; // 20 s awake idle poll (0 traffic while sleeping)
const DEFAULT_ACTIVE_POLL_MS: u64 = 3_000; // 3 s right after activity/delivery/dial turn
const ACTIVE_WINDOW_SECONDS: i64 = 60;
const MIN_SERVER_POLL_INTERVAL_SECS: u64 = 2;
const MAX_SERVER_POLL_INTERVAL_SECS: u64 = 300;
const MIN_RETRY_AFTER_SECS: i64 = 5;
const MAX_RETRY_AFTER_SECS: i64 = 300;
const DIAL_HOVER_DEBOUNCE_MS: u64 = 350;
const ENROLLMENT_POLL_MS: u64 = 2_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const PROFILE_PUSH_MAX_RETRIES: u32 = 8;
const PROFILE_PUSH_INITIAL_BACKOFF_SECS: i64 = 10;
const PROFILE_PUSH_MAX_BACKOFF_SECS: i64 = 1_800;

#[derive(Clone, Debug)]
struct ProfilePushFailure {
    key: String,
    attempts: u32,
    next_retry_at: i64,
    permanent_4xx: bool,
}

#[derive(Default)]
struct VolatileState {
    shots_token: Option<String>,
    shots_token_expires_at: i64,
    profile_token: Option<String>,
    profile_token_expires_at: i64,
    clock_offset_seconds: i64,
    active_until: i64,
    server_poll_interval_ms: Option<u64>,
    profile_sync_not_before: i64,
    equipment_sync_not_before: i64,
    /// When true, tests can simulate busy/brewing state to verify brew-safety deferral.
    force_busy_for_test: bool,
    /// When true, tests can simulate machine sleep to verify zero-traffic doorbell close.
    force_sleeping_for_test: bool,
    /// Highest `activeProfile.seq` applied from Community -> Dial.
    last_applied_community_active_seq: i64,
    /// Short echo-suppression guard after applying a Community -> Dial focus.
    last_community_hover_id: Option<String>,
    last_community_hover_until: i64,
    /// Debounced Dial -> Community active profile report: (id, brew_type, name, ready_at).
    pending_dial_hover: Option<(String, String, Option<String>, Instant)>,
    /// Per-slot retry/backoff state for failed profile pushes (upsert or delete).
    profile_push_failures: std::collections::BTreeMap<String, ProfilePushFailure>,
}

struct Runtime {
    persistent: PersistentState,
    profile_sync: ProfileSyncState,
    volatile: VolatileState,
}

pub struct CommunityService {
    api_base: String,
    has_explicit_api_base: bool,
    wake_ws_url: Option<String>,
    storage: Storage,
    http: reqwest::Client,
    runtime: Mutex<Runtime>,
    wake: Arc<Notify>,
    doorbell_state_changed: Arc<Notify>,
    poll_override_ms: Option<u64>,
    live_tap_tx: mpsc::Sender<LiveTapEvent>,
    pub(super) live_tap_rx: Mutex<Option<mpsc::Receiver<LiveTapEvent>>>,
    espresso_relay_open: AtomicBool,
    pour_over_tap_active: AtomicBool,
    pour_over_terminal_pending: AtomicBool,
    connected: AtomicBool,
    active_espresso_brew_id: Mutex<Option<String>>,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp())
}

fn parse_poll_interval_ms(headers: &reqwest::header::HeaderMap, body: &Value) -> Option<u64> {
    let secs = body
        .get("pollIntervalSeconds")
        .and_then(Value::as_u64)
        .or_else(|| {
            headers
                .get("x-poll-interval-seconds")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
        })?;
    Some(secs.clamp(MIN_SERVER_POLL_INTERVAL_SECS, MAX_SERVER_POLL_INTERVAL_SECS) * 1_000)
}

fn parse_retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|secs| secs.clamp(MIN_RETRY_AFTER_SECS, MAX_RETRY_AFTER_SECS))
}

impl CommunityService {
    pub fn new(
        config_dir: PathBuf,
        emulated: bool,
        fake_hardware: bool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Arc<Self> {
        let explicit_api_base = lookup("COMMUNITY_API_BASE")
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let has_explicit_api_base = explicit_api_base.is_some();
        let api_base = explicit_api_base.unwrap_or_else(|| {
            if emulated || fake_hardware {
                "http://127.0.0.1:9".into()
            } else {
                "https://community.meticuloushome.com".into()
            }
        });
        let wake_ws_url = lookup("COMMUNITY_WAKE_WS_URL")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let poll_override_ms = lookup("COMMUNITY_SYNC_POLL_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&ms| ms >= 25);

        let storage = Storage::new(config_dir.join("community-upload"));
        let persistent = storage.load_state().unwrap_or_else(|err| {
            let backup = storage.backup_corrupt_state(unix_now());
            tracing::error!(
                error = %err,
                backup = ?backup,
                "Could not load Community state.json; backed up corrupt file and starting fresh"
            );
            PersistentState::fresh().unwrap_or_else(|_| PersistentState {
                installation_id: Uuid::new_v4(),
                private_seed: String::new(),
                public_key: String::new(),
                enrollment: None,
                authorization_id: None,
                key_id: None,
                key_version: None,
                paused: false,
                history_baselined: false,
                history_cursor: None,
                pour_over_history_baselined: false,
                pour_over_history_cursor: None,
                unified_brew_baselined: false,
                unified_brew_cursor: None,
                queue: Vec::new(),
                last_success_at: None,
                last_error: Some("state_unavailable".into()),
                last_retry_at: None,
            })
        });
        let profile_sync = storage.load_profile_sync().unwrap_or_default();

        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .unwrap_or_default();

        let (live_tap_tx, live_tap_rx) = mpsc::channel(TAP_CAPACITY);

        let initially_connected = persistent.is_connected();
        Arc::new(Self {
            api_base,
            has_explicit_api_base,
            wake_ws_url,
            storage,
            http,
            runtime: Mutex::new(Runtime {
                persistent,
                profile_sync,
                volatile: VolatileState::default(),
            }),
            wake: Arc::new(Notify::new()),
            doorbell_state_changed: Arc::new(Notify::new()),
            poll_override_ms,
            live_tap_tx,
            live_tap_rx: Mutex::new(Some(live_tap_rx)),
            espresso_relay_open: AtomicBool::new(false),
            pour_over_tap_active: AtomicBool::new(false),
            pour_over_terminal_pending: AtomicBool::new(false),
            connected: AtomicBool::new(initially_connected),
            active_espresso_brew_id: Mutex::new(None),
        })
    }

    pub fn status(&self) -> CommunityStatus {
        let rt = self.runtime.lock();
        CommunityStatus::from_state(&rt.persistent, &rt.profile_sync)
    }

    pub fn emit_status(&self, app: &App) {
        let status = self.status();
        app.sio.emit("community_status", &json!(status));
    }

    pub fn wake_now(&self) {
        let mut rt = self.runtime.lock();
        rt.volatile.active_until = unix_now() + ACTIVE_WINDOW_SECONDS;
        rt.volatile.profile_sync_not_before = 0;
        // Allow manual sync-now to retry transient profile push failures immediately.
        rt.volatile
            .profile_push_failures
            .retain(|_, f| f.permanent_4xx);
        drop(rt);
        self.wake.notify_one();
    }

    pub fn request_sync_now(&self) {
        self.wake_now();
    }

    /// Record a Dial carousel rotation (`profileHover` with `from == "dial"`)
    /// for debounced upload to Community so an open Plan Brew stays in sync.
    pub fn notify_dial_profile_hover(&self, app: &App, profile_id: &str) {
        if Uuid::parse_str(profile_id).is_err() {
            return;
        }
        let now = unix_now();
        {
            let rt = self.runtime.lock();
            if !rt.persistent.is_connected() || rt.persistent.paused {
                return;
            }
            if rt
                .volatile
                .last_community_hover_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(profile_id))
                && now <= rt.volatile.last_community_hover_until
            {
                return;
            }
        }

        let (brew_type, profile_name) =
            if let Ok(Some(record)) = unified_profiles::get_profile(app, profile_id, false) {
                (
                    record.brew_type.as_str().to_string(),
                    if record.name.is_empty() {
                        None
                    } else {
                        Some(record.name)
                    },
                )
            } else {
                ("espresso".to_string(), None)
            };

        {
            let mut rt = self.runtime.lock();
            rt.volatile.pending_dial_hover = Some((
                profile_id.to_string(),
                brew_type,
                profile_name,
                Instant::now() + Duration::from_millis(DIAL_HOVER_DEBOUNCE_MS),
            ));
            rt.volatile.active_until = now + ACTIVE_WINDOW_SECONDS;
        }
        self.wake.notify_one();
    }

    pub fn has_explicit_api_base(&self) -> bool {
        self.has_explicit_api_base
    }

    pub fn has_wake_ws_url(&self) -> bool {
        self.wake_ws_url.is_some()
    }

    pub fn doorbell_notify(&self) -> Arc<Notify> {
        self.doorbell_state_changed.clone()
    }

    /// Test hook (emulator only) to simulate an active brew for deferral checks.
    pub fn set_busy_override(&self, busy: bool) {
        self.runtime.lock().volatile.force_busy_for_test = busy;
        if !busy {
            self.wake.notify_one();
        }
    }

    /// Test hook (emulator only) to simulate machine sleep/wake for doorbell checks.
    pub fn set_sleep_override(&self, sleeping: bool) {
        self.runtime.lock().volatile.force_sleeping_for_test = sleeping;
        self.doorbell_state_changed.notify_one();
        if !sleeping {
            self.wake_now();
        }
    }

    #[cfg(test)]
    pub(super) fn expire_active_window_for_test(&self) {
        self.runtime.lock().volatile.active_until = 0;
    }

    pub fn is_sleeping(&self, _app: &App) -> bool {
        self.runtime.lock().volatile.force_sleeping_for_test
    }

    pub fn should_doorbell_stay_open(&self, app: &App) -> bool {
        if self.wake_ws_url.is_none() || self.is_sleeping(app) {
            return false;
        }
        let rt = self.runtime.lock();
        rt.persistent.is_connected() && !rt.persistent.paused
    }

    pub(crate) async fn doorbell_credentials(&self, app: &App) -> Option<(String, String, Uuid)> {
        let ws_url = self.wake_ws_url.clone()?;
        if !self.should_doorbell_stay_open(app) {
            return None;
        }
        let auth_id = self.runtime.lock().persistent.authorization_id?;
        let token = self.ensure_token("profiles:sync").await.ok()?;
        if !self.should_doorbell_stay_open(app) {
            return None;
        }
        Some((ws_url, token, auth_id))
    }

    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub(crate) fn set_espresso_relay_open(&self, open: bool) {
        self.espresso_relay_open.store(open, Ordering::Release);
    }

    pub fn active_espresso_brew_id(&self) -> Option<String> {
        self.active_espresso_brew_id.lock().clone()
    }

    pub(crate) fn set_active_espresso_brew_id(&self, id: Option<String>) {
        *self.active_espresso_brew_id.lock() = id;
    }

    pub(crate) fn ensure_active_espresso_brew_id(&self) -> String {
        let mut guard = self.active_espresso_brew_id.lock();
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        let fresh = format!("esp-{}", Uuid::new_v4());
        *guard = Some(fresh.clone());
        fresh
    }

    /// Non-blocking, zero-allocation-when-idle tap for Espresso status frames.
    /// Once an espresso brew opens the relay, continues forwarding frames
    /// (including consecutive non-active frames) until `live_relay` finishes
    /// its termination debounce and marks the relay closed.
    pub fn tap_espresso_status(&self, status: &Value) {
        let relay_open = self.espresso_relay_open.load(Ordering::Acquire);
        if !relay_open && !self.connected.load(Ordering::Acquire) {
            return;
        }
        let active = is_active_espresso_status(status);
        if active || relay_open {
            if active && !relay_open {
                let _ = self.ensure_active_espresso_brew_id();
                self.espresso_relay_open.store(true, Ordering::Release);
            }
            let _ = self
                .live_tap_tx
                .try_send(LiveTapEvent::Espresso(status.clone()));
        }
    }

    /// Non-blocking, zero-allocation-when-idle tap for Pour-Over session frames.
    pub(crate) fn take_pour_over_terminal_pending(&self) -> bool {
        self.pour_over_terminal_pending
            .swap(false, Ordering::AcqRel)
    }

    pub fn tap_pour_over_snapshot(&self, snap: &PourOverLiveState) {
        if !self.connected.load(Ordering::Acquire)
            && !self.pour_over_tap_active.load(Ordering::Acquire)
        {
            return;
        }
        let active = is_active_pour_over_stage(snap);
        if active {
            self.pour_over_terminal_pending
                .store(false, Ordering::Release);
        }
        let was_active = self.pour_over_tap_active.swap(active, Ordering::Relaxed);
        if (active || was_active)
            && self
                .live_tap_tx
                .try_send(LiveTapEvent::PourOver(Box::new(snap.clone())))
                .is_err()
            && !active
            && was_active
        {
            // Signal live_relay tick to close the pour-over stream even though try_send dropped.
            self.pour_over_terminal_pending
                .store(true, Ordering::Release);
        }
    }

    pub(crate) async fn live_relay_credentials(
        &self,
        _app: &App,
    ) -> Option<(String, String, String, Option<String>)> {
        let (connected, paused) = {
            let rt = self.runtime.lock();
            (
                rt.persistent.authorization_id.is_some(),
                rt.persistent.paused,
            )
        };
        if !connected || paused {
            return None;
        }
        let token = match self.ensure_token("profiles:sync").await {
            Ok(t) => t,
            Err(_) => self.ensure_token("shots:write").await.ok()?,
        };
        Some((self.api_base.clone(), token, "Meticulous".into(), None))
    }

    fn machine_is_idle(&self, app: &App) -> bool {
        if self.runtime.lock().volatile.force_busy_for_test {
            return false;
        }
        app.machine.is_idle()
    }

    /// Start QR enrollment and wake the background exchange poller.
    pub fn begin_enrollment(
        &self,
        app: &App,
        machine_serial: Option<String>,
    ) -> Result<Value, String> {
        let challenge = crypto::base64url_encode(&crypto::random_bytes_32());
        let issued_at = unix_now();
        let expires_at = issued_at + ENROLLMENT_TTL_SECONDS;
        let serial = machine_serial.and_then(|s| {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });

        let (installation_id, public_key) = {
            let mut rt = self.runtime.lock();
            if rt.persistent.private_seed.is_empty() {
                rt.persistent = PersistentState::fresh()?;
            }
            rt.persistent.enrollment = Some(EnrollmentState {
                challenge: challenge.clone(),
                issued_at,
                expires_at,
                machine_serial: serial.clone(),
            });
            rt.persistent.last_error = None;
            self.storage.save_state(&rt.persistent)?;
            (
                rt.persistent.installation_id,
                rt.persistent.public_key.clone(),
            )
        };

        let qr_payload = json!({
            "kind": "meticulous-community-enrollment",
            "contractVersion": 1,
            "installationId": installation_id.to_string(),
            "challenge": challenge,
            "publicKey": public_key,
            "issuedAt": issued_at,
            "machineSerial": serial,
        });
        let encoded_qr = crypto::base64url_encode(qr_payload.to_string().as_bytes());
        let qr_url = format!(
            "{}/my-setup/machine/connect?enrollment={encoded_qr}",
            self.api_base
        );

        self.emit_status(app);
        self.wake_now();

        Ok(json!({
            "qrUrl": qr_url,
            "expiresAt": expires_at,
            "installationId": installation_id.to_string(),
            "challenge": challenge,
            "publicKey": public_key,
            "issuedAt": issued_at,
            "machineSerial": serial,
        }))
    }

    pub fn set_paused(&self, app: &App, paused: bool) -> Result<CommunityStatus, String> {
        {
            let mut rt = self.runtime.lock();
            rt.persistent.paused = paused;
            self.storage.save_state(&rt.persistent)?;
        }
        self.emit_status(app);
        self.doorbell_state_changed.notify_one();
        if !paused {
            self.wake_now();
        }
        Ok(self.status())
    }

    fn reset_live_tap_state(&self) {
        self.connected.store(false, Ordering::Release);
        self.espresso_relay_open.store(false, Ordering::Release);
        self.pour_over_tap_active.store(false, Ordering::Release);
        self.pour_over_terminal_pending
            .store(false, Ordering::Release);
        *self.active_espresso_brew_id.lock() = None;
    }

    /// Synchronously wipe local Community keys, enrollment, queue, and baselines
    /// before factory reset wipes the user partition.
    pub fn factory_reset_local(&self, app: &App) -> Result<(), String> {
        let mut rt = self.runtime.lock();
        self.storage.wipe_all()?;
        rt.persistent = PersistentState::fresh()?;
        rt.profile_sync = ProfileSyncState::default();
        rt.volatile = VolatileState::default();
        self.reset_live_tap_state();
        self.storage.save_state(&rt.persistent)?;
        drop(rt);
        self.emit_status(app);
        self.doorbell_state_changed.notify_one();
        Ok(())
    }

    /// Revoke the active installation on Community (best-effort), then wipe local state.
    pub async fn disconnect(&self, app: &App) -> Result<CommunityStatus, String> {
        let creds = {
            let rt = self.runtime.lock();
            if rt.persistent.is_connected() {
                Some((
                    rt.persistent.private_seed.clone(),
                    rt.persistent.key_id,
                    rt.persistent.key_version,
                    rt.volatile.clock_offset_seconds,
                ))
            } else {
                None
            }
        };

        if let Some((seed, Some(key_id), Some(key_version), offset)) = creds {
            let _ = self
                .send_signed_request(
                    reqwest::Method::DELETE,
                    crypto::PATH_REVOKE_CURRENT,
                    &seed,
                    key_id,
                    key_version,
                    offset,
                    None,
                    None,
                    b"",
                )
                .await;
        }

        let fresh = PersistentState::fresh()?;
        let fresh_for_disk = fresh.clone();
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            storage.wipe_all()?;
            storage.save_state(&fresh_for_disk)
        })
        .await
        .map_err(|e| format!("disconnect reset task failed: {e}"))??;
        {
            let mut rt = self.runtime.lock();
            rt.persistent = fresh;
            rt.profile_sync = ProfileSyncState::default();
            rt.volatile = VolatileState::default();
            self.reset_live_tap_state();
        }
        self.emit_status(app);
        self.doorbell_state_changed.notify_one();
        Ok(self.status())
    }

    fn effective_now(&self) -> i64 {
        unix_now() + self.runtime.lock().volatile.clock_offset_seconds
    }

    fn update_clock_offset(&self, headers: &reqwest::header::HeaderMap) {
        if let Some(raw) = headers
            .get("x-meticulous-server-time")
            .and_then(|v| v.to_str().ok())
            && let Ok(server_time) = raw.trim().parse::<i64>()
        {
            self.runtime.lock().volatile.clock_offset_seconds = server_time - unix_now();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_signed_request(
        &self,
        method: reqwest::Method,
        path: &str,
        seed: &str,
        key_id: Uuid,
        key_version: u32,
        clock_offset: i64,
        bearer: Option<&str>,
        idempotency_key: Option<&str>,
        body: &[u8],
    ) -> Result<(u16, String), String> {
        let timestamp = unix_now() + clock_offset;
        let nonce = crypto::random_nonce();
        let request_id = Uuid::new_v4();
        let body_sha256 = crypto::sha256_hex(body);
        let canonical = crypto::canonicalize_signed_request(
            method.as_str(),
            path,
            key_id,
            key_version,
            timestamp,
            &nonce,
            request_id,
            &body_sha256,
        );
        let signature = crypto::sign_string(seed, &canonical)?;

        let url = format!("{}{path}", self.api_base);
        let mut req = self
            .http
            .request(method, &url)
            .header("Content-Type", "application/json")
            .header(crypto::HEADER_KEY_ID, key_id.to_string())
            .header(crypto::HEADER_KEY_VERSION, key_version.to_string())
            .header(crypto::HEADER_TIMESTAMP, timestamp.to_string())
            .header(crypto::HEADER_NONCE, nonce)
            .header(crypto::HEADER_REQUEST_ID, request_id.to_string())
            .header(crypto::HEADER_SIGNATURE, signature);

        if let Some(token) = bearer {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(idem) = idempotency_key {
            req = req.header(crypto::HEADER_IDEMPOTENCY_KEY, idem);
        }
        if !body.is_empty() {
            req = req.body(body.to_vec());
        }

        let response = req.send().await.map_err(|e| format!("network: {e}"))?;
        self.update_clock_offset(response.headers());
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        Ok((status, text))
    }

    pub(super) async fn step_enrollment(&self, app: &App) -> bool {
        let pending = {
            let rt = self.runtime.lock();
            let Some(enrollment) = rt.persistent.enrollment.clone() else {
                return false;
            };
            (
                rt.persistent.installation_id,
                rt.persistent.private_seed.clone(),
                enrollment,
                rt.volatile.clock_offset_seconds,
            )
        };

        let (installation_id, seed, enrollment, offset) = pending;
        if unix_now() > enrollment.expires_at + ENROLLMENT_EXCHANGE_GRACE_SECONDS {
            let mut rt = self.runtime.lock();
            rt.persistent.enrollment = None;
            rt.persistent.last_error = Some("pairing_code_expired".into());
            let _ = self.storage.save_state(&rt.persistent);
            drop(rt);
            self.emit_status(app);
            return false;
        }

        let body_value = json!({
            "contractVersion": 1,
            "installationId": installation_id.to_string(),
            "challenge": enrollment.challenge,
        });
        let body = body_value.to_string();
        let timestamp = unix_now() + offset;
        let nonce = crypto::random_nonce();
        let request_id = Uuid::new_v4();
        let body_sha256 = crypto::sha256_hex(body.as_bytes());
        let canonical = crypto::canonicalize_enrollment_exchange(
            "POST",
            crypto::PATH_EXCHANGE,
            installation_id,
            timestamp,
            &nonce,
            request_id,
            &body_sha256,
        );
        let Ok(signature) = crypto::sign_string(&seed, &canonical) else {
            return false;
        };

        let url = format!("{}{}", self.api_base, crypto::PATH_EXCHANGE);
        let Ok(response) = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header(crypto::HEADER_INSTALLATION_ID, installation_id.to_string())
            .header(crypto::HEADER_TIMESTAMP, timestamp.to_string())
            .header(crypto::HEADER_NONCE, nonce)
            .header(crypto::HEADER_REQUEST_ID, request_id.to_string())
            .header(crypto::HEADER_SIGNATURE, signature)
            .body(body)
            .send()
            .await
        else {
            return false;
        };
        self.update_clock_offset(response.headers());
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();

        if status == 202 {
            return false;
        }
        if status == 200
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
            && let (Some(auth_id), Some(key_id), Some(key_ver)) = (
                parsed
                    .get("authorizationId")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok()),
                parsed
                    .get("keyId")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok()),
                parsed
                    .get("keyVersion")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
            )
        {
            // Baseline unified brew cursor at latest existing brew so we never backfill pre-enrollment history.
            let latest_cursor = app
                .history
                .db()
                .ok()
                .and_then(|db| db.list_unified_brews(None, None, true, 1).ok())
                .and_then(|rows| rows.into_iter().next())
                .map(|entry| entry.cursor);

            let access_token = parsed
                .get("accessToken")
                .and_then(Value::as_str)
                .map(str::to_string);
            let expires_at = parsed
                .get("expiresAt")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix)
                .unwrap_or_else(|| unix_now() + 240);

            {
                let mut rt = self.runtime.lock();
                rt.persistent.authorization_id = Some(auth_id);
                rt.persistent.key_id = Some(key_id);
                rt.persistent.key_version = Some(key_ver);
                self.connected.store(true, Ordering::Release);
                rt.persistent.enrollment = None;
                rt.persistent.unified_brew_baselined = true;
                rt.persistent.unified_brew_cursor = latest_cursor;
                rt.persistent.last_error = None;
                rt.persistent.last_success_at = Some(unix_now());
                rt.volatile.shots_token = access_token;
                rt.volatile.shots_token_expires_at = expires_at;
                rt.volatile.active_until = unix_now() + ACTIVE_WINDOW_SECONDS;
                rt.profile_sync = ProfileSyncState::default();
                let _ = self.storage.save_state(&rt.persistent);
                let _ = self.storage.save_profile_sync(&rt.profile_sync);
            }
            self.emit_status(app);
            self.doorbell_state_changed.notify_one();
            return true;
        }

        if status == 401 || status == 403 {
            let mut rt = self.runtime.lock();
            rt.persistent.enrollment = None;
            rt.persistent.last_error = Some("exchange_failed".into());
            let _ = self.storage.save_state(&rt.persistent);
            drop(rt);
            self.emit_status(app);
        }
        false
    }

    async fn ensure_token(&self, scope: &str) -> Result<String, (u16, String)> {
        let server_now = self.effective_now();
        let creds = {
            let rt = self.runtime.lock();
            if scope == "shots:write"
                && let Some(tok) = &rt.volatile.shots_token
                && rt.volatile.shots_token_expires_at > server_now + TOKEN_REFRESH_LEAD_SECONDS
            {
                return Ok(tok.clone());
            }
            if scope == "profiles:sync"
                && let Some(tok) = &rt.volatile.profile_token
                && rt.volatile.profile_token_expires_at > server_now + TOKEN_REFRESH_LEAD_SECONDS
            {
                return Ok(tok.clone());
            }
            let (Some(key_id), Some(key_version)) =
                (rt.persistent.key_id, rt.persistent.key_version)
            else {
                return Err((401, "not_authorized".into()));
            };
            (
                rt.persistent.private_seed.clone(),
                key_id,
                key_version,
                rt.volatile.clock_offset_seconds,
            )
        };

        let body = if scope == "profiles:sync" {
            r#"{"contractVersion":2,"scope":"profiles:sync"}"#.to_string()
        } else {
            r#"{"contractVersion":1}"#.to_string()
        };

        let (status, text) = self
            .send_signed_request(
                reqwest::Method::POST,
                crypto::PATH_TOKEN,
                &creds.0,
                creds.1,
                creds.2,
                creds.3,
                None,
                None,
                body.as_bytes(),
            )
            .await
            .map_err(|e| (503, e))?;

        if status != 200 {
            return Err((status, text));
        }

        let parsed: Value = serde_json::from_str(&text).map_err(|e| (500, e.to_string()))?;
        let token = parsed
            .get("accessToken")
            .and_then(Value::as_str)
            .ok_or_else(|| (500, "missing accessToken".to_string()))?
            .to_string();
        let expires_at = parsed
            .get("expiresAt")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_unix)
            .unwrap_or(server_now + 240);

        let mut rt = self.runtime.lock();
        if scope == "profiles:sync" {
            rt.volatile.profile_token = Some(token.clone());
            rt.volatile.profile_token_expires_at = expires_at;
        } else {
            rt.volatile.shots_token = Some(token.clone());
            rt.volatile.shots_token_expires_at = expires_at;
        }
        Ok(token)
    }

    #[cfg(test)]
    pub(crate) fn connect_for_test(&self) {
        let mut rt = self.runtime.lock();
        rt.persistent.authorization_id = Some(Uuid::new_v4());
        rt.persistent.key_id = Some(Uuid::new_v4());
        rt.persistent.key_version = Some(1);
        self.connected.store(true, Ordering::Release);
        rt.persistent.unified_brew_baselined = true;
        rt.persistent.unified_brew_cursor = None;
    }

    #[cfg(test)]
    pub(super) fn seed_legacy_pour_over_cursor_for_test(&self, cursor: String) {
        let mut rt = self.runtime.lock();
        rt.persistent.unified_brew_baselined = false;
        rt.persistent.unified_brew_cursor = None;
        rt.persistent.pour_over_history_baselined = true;
        rt.persistent.pour_over_history_cursor = Some(cursor);
    }

    #[cfg(test)]
    pub(super) fn mark_pour_over_terminal_pending_for_test(&self) {
        self.pour_over_terminal_pending
            .store(true, Ordering::Release);
    }

    pub(crate) fn enqueue_new_unified_brews(&self, app: &App) {
        let (baselined, cursor, legacy_espresso_cursor, legacy_pour_over_cursor, existing_ids) = {
            let rt = self.runtime.lock();
            if !rt.persistent.is_connected() {
                return;
            }
            let ids: BTreeSet<String> = rt
                .persistent
                .queue
                .iter()
                .map(|q| q.source_shot_id.clone())
                .collect();
            (
                rt.persistent.unified_brew_baselined,
                rt.persistent.unified_brew_cursor.clone(),
                rt.persistent
                    .history_baselined
                    .then(|| rt.persistent.history_cursor.clone())
                    .flatten(),
                rt.persistent
                    .pour_over_history_baselined
                    .then(|| rt.persistent.pour_over_history_cursor.clone())
                    .flatten(),
                ids,
            )
        };

        let Ok(db) = app.history.db() else {
            return;
        };

        if !baselined {
            // Upgraded state without a unified cursor: if legacy Qt Dial file cursors
            // exist, seed the unified cursor from the earliest matched legacy entry so
            // offline brews made since those cursors still upload; otherwise baseline at
            // the latest brew without backfilling.
            let migrated_cursor = if legacy_espresso_cursor.is_some()
                || legacy_pour_over_cursor.is_some()
            {
                let matches_legacy = |file: &str, legacy: &str| -> bool {
                    file == legacy || file.strip_suffix(".zst") == Some(legacy)
                };
                db.list_unified_brews(None, None, true, 50)
                    .ok()
                    .and_then(|rows| {
                        rows.into_iter()
                            .filter(|entry| {
                                legacy_espresso_cursor.as_deref().is_some_and(|c| {
                                    entry.brew_type == "espresso" && matches_legacy(&entry.file, c)
                                }) || legacy_pour_over_cursor.as_deref().is_some_and(|c| {
                                    entry.brew_type == "pour_over" && matches_legacy(&entry.file, c)
                                })
                            })
                            .map(|entry| entry.cursor)
                            .min()
                    })
            } else {
                None
            };
            let seed_cursor = migrated_cursor.or_else(|| {
                db.list_unified_brews(None, None, true, 1)
                    .ok()
                    .and_then(|rows| rows.into_iter().next())
                    .map(|e| e.cursor)
            });
            let mut rt = self.runtime.lock();
            rt.persistent.unified_brew_baselined = true;
            rt.persistent.unified_brew_cursor = seed_cursor;
            let _ = self.storage.save_state(&rt.persistent);
            return;
        }

        let Ok(new_entries) = db.list_unified_brews(None, cursor.as_deref(), false, 50) else {
            return;
        };
        if new_entries.is_empty() {
            return;
        }

        let mut added = false;

        for entry in new_entries {
            if existing_ids.contains(&entry.id)
                || existing_ids.contains(&entry.file)
                || entry
                    .file
                    .strip_suffix(".zst")
                    .is_some_and(|stripped| existing_ids.contains(stripped))
            {
                let mut rt = self.runtime.lock();
                rt.persistent.unified_brew_cursor = Some(entry.cursor);
                let _ = self.storage.save_state(&rt.persistent);
                continue;
            }
            let Ok(Some(raw)) = db.read_unified_brew_raw(&entry.id) else {
                continue;
            };
            let Ok(shot_value) = serde_json::from_slice::<Value>(&raw.raw_json) else {
                continue;
            };
            let envelope = json!({
                "contractVersion": 1,
                "shot": shot_value,
            });
            let Ok(body_bytes) = serde_json::to_vec(&envelope) else {
                continue;
            };

            let queue_id = Uuid::new_v4();
            if self
                .storage
                .write_queue_body(queue_id, &body_bytes)
                .is_err()
            {
                break;
            }
            {
                let mut rt = self.runtime.lock();
                if rt.persistent.queue.len() >= MAX_QUEUE_LEN {
                    self.storage.remove_queue_body(queue_id);
                    break;
                }
                rt.persistent.queue.push(QueuedShot {
                    queue_id,
                    source_shot_id: entry.id.clone(),
                    brew_type: Some(entry.brew_type.clone()),
                    attempts: 0,
                    next_attempt_at: 0,
                    last_error: None,
                });
                rt.persistent.unified_brew_cursor = Some(entry.cursor);
                let _ = self.storage.save_state(&rt.persistent);
                added = true;
            }
        }

        if added {
            self.emit_status(app);
        }
    }

    pub(super) async fn drain_brew_queue(&self, app: &App) -> bool {
        let mut delivery_hint = false;
        loop {
            let now = unix_now();
            let next_item = {
                let rt = self.runtime.lock();
                if !rt.persistent.is_connected() || rt.persistent.paused {
                    return delivery_hint;
                }
                let Some(item) = rt
                    .persistent
                    .queue
                    .iter()
                    .find(|q| q.next_attempt_at <= now)
                    .cloned()
                else {
                    return delivery_hint;
                };
                let (Some(key_id), Some(key_version)) =
                    (rt.persistent.key_id, rt.persistent.key_version)
                else {
                    return delivery_hint;
                };
                (
                    item,
                    rt.persistent.installation_id,
                    rt.persistent.private_seed.clone(),
                    key_id,
                    key_version,
                    rt.volatile.clock_offset_seconds,
                )
            };

            let (item, installation_id, seed, key_id, key_version, offset) = next_item;
            let body = match self.storage.read_queue_body(item.queue_id) {
                Ok(bytes) => bytes,
                Err(_) => {
                    let mut rt = self.runtime.lock();
                    rt.persistent.queue.retain(|q| q.queue_id != item.queue_id);
                    let _ = self.storage.save_state(&rt.persistent);
                    continue;
                }
            };

            let token = match self.ensure_token("shots:write").await {
                Ok(tok) => tok,
                Err((status, _)) => {
                    self.record_queue_retry(app, item.queue_id, status == 401, "token_failed");
                    return delivery_hint;
                }
            };

            let idem =
                crypto::deterministic_shot_idempotency_key(installation_id, &item.source_shot_id);
            let result = self
                .send_signed_request(
                    reqwest::Method::POST,
                    crypto::PATH_SHOTS,
                    &seed,
                    key_id,
                    key_version,
                    offset,
                    Some(&token),
                    Some(&idem),
                    &body,
                )
                .await;

            match result {
                Ok((status, text)) if (200..300).contains(&status) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(&text)
                        && parsed
                            .get("pendingProfileDelivery")
                            .and_then(Value::as_bool)
                            == Some(true)
                    {
                        delivery_hint = true;
                    }
                    self.storage.remove_queue_body(item.queue_id);
                    {
                        let mut rt = self.runtime.lock();
                        rt.persistent.queue.retain(|q| q.queue_id != item.queue_id);
                        rt.persistent.last_success_at = Some(unix_now());
                        rt.persistent.last_error = None;
                        let _ = self.storage.save_state(&rt.persistent);
                    }
                    self.emit_status(app);
                }
                Ok((401, text)) if text.contains("retired_or_revoked_access") => {
                    let _ = self.factory_reset_local(app);
                    return false;
                }
                Ok((401, _)) => {
                    self.runtime.lock().volatile.shots_token = None;
                    self.record_queue_retry(app, item.queue_id, false, "unauthorized");
                    return delivery_hint;
                }
                Ok((422, _)) => {
                    // Permanent validation rejection: drop this item so it never wedges the queue.
                    self.storage.remove_queue_body(item.queue_id);
                    let mut rt = self.runtime.lock();
                    rt.persistent.queue.retain(|q| q.queue_id != item.queue_id);
                    rt.persistent.last_error = Some("invalid_payload".into());
                    let _ = self.storage.save_state(&rt.persistent);
                    drop(rt);
                    self.emit_status(app);
                }
                _ => {
                    self.record_queue_retry(app, item.queue_id, false, "upload_network");
                    return delivery_hint;
                }
            }
        }
    }

    fn record_queue_retry(&self, app: &App, queue_id: Uuid, clear_token: bool, category: &str) {
        let now = unix_now();
        {
            let mut rt = self.runtime.lock();
            if clear_token {
                rt.volatile.shots_token = None;
            }
            if let Some(entry) = rt
                .persistent
                .queue
                .iter_mut()
                .find(|q| q.queue_id == queue_id)
            {
                entry.attempts = entry.attempts.saturating_add(1);
                let backoff = (5_i64 << entry.attempts.min(6)).min(300);
                entry.next_attempt_at = now + backoff;
                entry.last_error = Some(category.into());
            }
            rt.persistent.last_retry_at = Some(now);
            rt.persistent.last_error = Some(category.into());
            let _ = self.storage.save_state(&rt.persistent);
        }
        self.emit_status(app);
    }

    async fn persist_profile_sync_async(&self) {
        let snapshot = self.runtime.lock().profile_sync.clone();
        let storage = self.storage.clone();
        let _ = tokio::task::spawn_blocking(move || storage.save_profile_sync(&snapshot)).await;
    }

    /// Run one unified Espresso + Pour Over profile sync pass (deliveries + machine edits).
    pub(super) async fn step_profile_sync(&self, app: &Arc<App>) {
        let now = unix_now();
        if self.is_sleeping(app) {
            return;
        }
        {
            let rt = self.runtime.lock();
            if !rt.persistent.is_connected() || rt.persistent.paused {
                return;
            }
            if rt.volatile.profile_sync_not_before > now {
                return;
            }
        }

        let token = match self.ensure_token("profiles:sync").await {
            Ok(tok) => {
                let changed = {
                    let mut rt = self.runtime.lock();
                    let was = rt.profile_sync.enabled;
                    rt.profile_sync.enabled = true;
                    rt.profile_sync.last_error = None;
                    if !was {
                        let _ = self.storage.save_profile_sync(&rt.profile_sync);
                    }
                    !was
                };
                if changed {
                    self.emit_status(app);
                }
                tok
            }
            Err((403, _)) => {
                let mut rt = self.runtime.lock();
                rt.profile_sync.enabled = false;
                rt.profile_sync.baselined = false;
                rt.volatile.profile_token = None;
                rt.volatile.profile_sync_not_before = now + 15;
                let _ = self.storage.save_profile_sync(&rt.profile_sync);
                drop(rt);
                self.emit_status(app);
                return;
            }
            Err(_) => return,
        };

        // Ensure initial baseline exists before accepting/uploading machine diffs
        // (prevents resold machines from uploading pre-existing recipes).
        self.ensure_profile_baseline(app).await;

        // 1. Pull & apply pending Community -> Machine deliveries (when idle)
        //    and any Plan Brew -> Dial active profile selection.
        self.pull_and_apply_deliveries(app, &token).await;

        // 2. Push any debounced Dial -> Plan Brew active profile rotation.
        self.push_pending_dial_hover(&token).await;

        // 3. Push any machine-originated profile creates/edits/deletes.
        self.push_machine_profile_changes(app, &token).await;

        // 4. Refresh cached Pour Over brewer/vessel weights (at most every 5 min).
        self.pull_equipment_context(app, &token).await;
    }

    async fn push_pending_dial_hover(&self, token: &str) {
        let pending = {
            let mut rt = self.runtime.lock();
            let ready = rt
                .volatile
                .pending_dial_hover
                .as_ref()
                .is_some_and(|(_, _, _, ready_at)| Instant::now() >= *ready_at);
            if ready {
                rt.volatile.pending_dial_hover.take()
            } else {
                None
            }
        };
        let Some((machine_profile_id, brew_type, profile_name, _)) = pending else {
            return;
        };

        let url = format!(
            "{}{}",
            self.api_base,
            crypto::PATH_PROFILE_SYNC_ACTIVE_PROFILE
        );
        let Ok(body) = serde_json::to_vec(&json!({
            "machineProfileId": machine_profile_id,
            "brewType": brew_type,
            "profileName": profile_name,
        })) else {
            return;
        };
        let _ = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await;
    }

    pub(crate) fn apply_community_active_profile(&self, app: &App, active_profile: &Value) {
        if active_profile.get("source").and_then(Value::as_str) != Some("community") {
            return;
        }
        let Some(seq) = active_profile.get("seq").and_then(Value::as_i64) else {
            return;
        };
        let Some(profile_id) = active_profile
            .get("machineProfileId")
            .and_then(Value::as_str)
            .filter(|id| Uuid::parse_str(id).is_ok())
        else {
            return;
        };
        // Check idle BEFORE acquiring `self.runtime.lock()` — `machine_is_idle()`
        // locks `self.runtime` internally, so calling it under the lock deadlocks
        // the backend and freezes Dial input/events.
        if !self.machine_is_idle(app) {
            return;
        }
        {
            let mut rt = self.runtime.lock();
            if seq <= rt.volatile.last_applied_community_active_seq {
                return;
            }
            rt.volatile.last_applied_community_active_seq = seq;
            rt.volatile.last_community_hover_id = Some(profile_id.to_string());
            rt.volatile.last_community_hover_until = unix_now() + 2;
            rt.volatile.active_until = unix_now() + ACTIVE_WINDOW_SECONDS;
        }
        let hover = crate::profiles::Hover::new(profile_id, "scroll", "app");
        app.profiles.set_hover(hover.clone());
        app.sio.emit("profileHover", &hover.to_value());
    }

    async fn pull_equipment_context(&self, app: &App, token: &str) {
        let now = unix_now();
        {
            let mut rt = self.runtime.lock();
            if now < rt.volatile.equipment_sync_not_before {
                return;
            }
            rt.volatile.equipment_sync_not_before = now + 300;
        }
        let url = format!("{}{}", self.api_base, crypto::PATH_EQUIPMENT_CONTEXT);
        let Ok(response) = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
        else {
            return;
        };
        if !response.status().is_success() {
            return;
        }
        if let Ok(text) = response.text().await
            && let Ok(ctx) =
                serde_json::from_str::<crate::pour_over_session::PourOverEquipmentContext>(&text)
        {
            app.pour_over_session.update_equipment(ctx);
        }
    }

    async fn ensure_profile_baseline(&self, app: &Arc<App>) {
        if self.runtime.lock().profile_sync.baselined {
            return;
        }
        let app_clone = Arc::clone(app);
        let existing = tokio::task::spawn_blocking(move || {
            unified_profiles::list_profiles(&app_clone, None, true)
        })
        .await
        .unwrap_or_default();
        let should_persist = {
            let mut rt = self.runtime.lock();
            if rt.profile_sync.baselined {
                false
            } else {
                rt.profile_sync.slots.clear();
                for rec in existing {
                    if Uuid::parse_str(&rec.id).is_ok() {
                        rt.profile_sync.slots.insert(
                            rec.id,
                            ProfileSlotBaseline {
                                brew_type: rec.brew_type.as_str().into(),
                                checksum: rec.content_hash,
                                community_version_id: None,
                            },
                        );
                    }
                }
                rt.profile_sync.baselined = true;
                true
            }
        };
        if should_persist {
            self.persist_profile_sync_async().await;
        }
    }

    async fn pull_and_apply_deliveries(&self, app: &App, token: &str) {
        for _ in 0..MAX_DELIVERIES_PER_TICK {
            let url = format!("{}{}", self.api_base, crypto::PATH_PROFILE_SYNC);
            let Ok(response) = self
                .http
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await
            else {
                return;
            };
            let headers = response.headers().clone();
            self.update_clock_offset(&headers);
            let status = response.status().as_u16();
            if status == 401 {
                self.runtime.lock().volatile.profile_token = None;
                return;
            }
            if status == 429 || status == 503 {
                if let Some(delay_secs) = parse_retry_after_secs(&headers) {
                    self.runtime.lock().volatile.profile_sync_not_before = unix_now() + delay_secs;
                }
                return;
            }
            if status != 200 {
                return;
            }
            let Ok(text) = response.text().await else {
                return;
            };
            let Ok(body) = serde_json::from_str::<Value>(&text) else {
                return;
            };
            if let Some(poll_ms) = parse_poll_interval_ms(&headers, &body) {
                self.runtime.lock().volatile.server_poll_interval_ms = Some(poll_ms);
            }
            if body.get("enabled").and_then(Value::as_bool) == Some(false) {
                let mut rt = self.runtime.lock();
                rt.profile_sync.enabled = false;
                rt.profile_sync.baselined = false;
                let _ = self.storage.save_profile_sync(&rt.profile_sync);
                drop(rt);
                self.emit_status(app);
                return;
            }

            if let Some(active_profile) = body.get("activeProfile").filter(|v| v.is_object()) {
                self.apply_community_active_profile(app, active_profile);
            }

            let Some(delivery) = body.get("delivery").filter(|v| !v.is_null()) else {
                if body.get("retry").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                return;
            };

            // Brew-safety gate: never mutate profiles while extracting/busy.
            if !self.machine_is_idle(app) {
                tracing::info!("Deferring Community profile delivery while machine is busy");
                return;
            }

            let applied = self.apply_single_delivery(app, token, delivery).await;
            if !applied {
                return;
            }
            self.runtime.lock().volatile.active_until = unix_now() + ACTIVE_WINDOW_SECONDS;
        }
    }

    async fn apply_single_delivery(&self, app: &App, token: &str, delivery: &Value) -> bool {
        let Some(delivery_id) = delivery.get("id").and_then(Value::as_str) else {
            return false;
        };
        let op = delivery
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("upsert");
        let mode = delivery
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("install");
        let force = delivery
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(machine_profile_id) = delivery.get("machineProfileId").and_then(Value::as_str)
        else {
            return false;
        };
        let community_version_id = delivery
            .get("communityVersionId")
            .and_then(Value::as_str)
            .map(str::to_string);

        let change_id = format!("community-sync:{delivery_id}");

        let (report_status, report_checksum, report_reason) = match op {
            "delete" => {
                match unified_profiles::delete_profile(app, machine_profile_id, Some(change_id)) {
                    Ok(_) | Err(unified_profiles::UnifiedProfileError::NotFound) => {
                        let mut rt = self.runtime.lock();
                        rt.profile_sync.slots.remove(machine_profile_id);
                        rt.profile_sync.last_sync_at = Some(unix_now());
                        let _ = self.storage.save_profile_sync(&rt.profile_sync);
                        ("delivered", None, None)
                    }
                    Err(err) => ("refused", None, Some(format!("{err:?}"))),
                }
            }
            "upsert" => {
                let Some(mut profile_json) = delivery.get("profileJson").cloned() else {
                    return false;
                };
                if let Some(map) = profile_json.as_object_mut() {
                    map.insert("id".into(), Value::String(machine_profile_id.to_string()));
                }

                let existing = unified_profiles::get_profile(app, machine_profile_id, true)
                    .ok()
                    .flatten();

                if mode == "update" && existing.is_none() {
                    ("not_installed", None, Some("profile not on machine".into()))
                } else {
                    let baseline_checksum = self
                        .runtime
                        .lock()
                        .profile_sync
                        .slots
                        .get(machine_profile_id)
                        .map(|s| s.checksum.clone());

                    let conflict = !force
                        && existing.as_ref().is_some_and(|cur| {
                            baseline_checksum
                                .as_deref()
                                .is_some_and(|base| base != cur.content_hash)
                        });

                    if conflict {
                        let cur_hash = existing.map(|c| c.content_hash);
                        (
                            "conflict",
                            cur_hash,
                            Some("machine copy changed since last sync".into()),
                        )
                    } else {
                        match unified_profiles::save_profile(app, profile_json, Some(change_id)) {
                            Ok((saved, _)) => {
                                // Read back persisted copy to guarantee exact post-save checksum baseline.
                                let readback = unified_profiles::get_profile(app, &saved.id, true)
                                    .ok()
                                    .flatten()
                                    .unwrap_or(saved);
                                let checksum = readback.content_hash.clone();
                                let mut rt = self.runtime.lock();
                                rt.profile_sync.slots.insert(
                                    readback.id.clone(),
                                    ProfileSlotBaseline {
                                        brew_type: readback.brew_type.as_str().into(),
                                        checksum: checksum.clone(),
                                        community_version_id: community_version_id.clone(),
                                    },
                                );
                                rt.profile_sync.last_sync_at = Some(unix_now());
                                let _ = self.storage.save_profile_sync(&rt.profile_sync);
                                ("delivered", Some(checksum), None)
                            }
                            Err(err) => ("refused", None, Some(format!("{err:?}"))),
                        }
                    }
                }
            }
            _ => ("refused", None, Some(format!("unsupported op: {op}"))),
        };

        let creds = {
            let rt = self.runtime.lock();
            let (Some(key_id), Some(key_version)) =
                (rt.persistent.key_id, rt.persistent.key_version)
            else {
                return false;
            };
            (
                rt.persistent.private_seed.clone(),
                key_id,
                key_version,
                rt.volatile.clock_offset_seconds,
            )
        };

        let report_path = format!(
            "{}{}",
            crypto::PATH_PROFILE_SYNC_DELIVERY_PREFIX,
            delivery_id.to_lowercase()
        );
        let report_body = json!({
            "status": report_status,
            "machineChecksum": report_checksum,
            "reason": report_reason,
        })
        .to_string();

        matches!(
            self.send_signed_request(
                reqwest::Method::POST,
                &report_path,
                &creds.0,
                creds.1,
                creds.2,
                creds.3,
                Some(token),
                None,
                report_body.as_bytes(),
            )
            .await,
            Ok((200..=299, _))
        )
    }

    pub(super) fn should_skip_profile_push(&self, slot_id: &str, key: &str, now: i64) -> bool {
        let rt = self.runtime.lock();
        let Some(fail) = rt.volatile.profile_push_failures.get(slot_id) else {
            return false;
        };
        if fail.key != key {
            return false;
        }
        fail.permanent_4xx || fail.attempts >= PROFILE_PUSH_MAX_RETRIES || now < fail.next_retry_at
    }

    pub(super) fn record_profile_push_failure(
        &self,
        slot_id: &str,
        key: &str,
        status: Option<u16>,
        err: &str,
    ) {
        let now = unix_now();
        let is_permanent_4xx =
            status.is_some_and(|s| (400..=499).contains(&s) && !matches!(s, 401 | 403 | 408 | 429));
        let mut rt = self.runtime.lock();
        let prev_attempts = rt
            .volatile
            .profile_push_failures
            .get(slot_id)
            .filter(|f| f.key == key)
            .map_or(0, |f| f.attempts);
        let attempts = prev_attempts.saturating_add(1);
        let backoff = (PROFILE_PUSH_INITIAL_BACKOFF_SECS
            .saturating_mul(1_i64 << (attempts.saturating_sub(1)).min(10)))
        .min(PROFILE_PUSH_MAX_BACKOFF_SECS);
        rt.volatile.profile_push_failures.insert(
            slot_id.to_string(),
            ProfilePushFailure {
                key: key.to_string(),
                attempts,
                next_retry_at: now + backoff,
                permanent_4xx: is_permanent_4xx,
            },
        );
        rt.profile_sync.last_error = Some(err.to_string());
    }

    async fn push_machine_profile_changes(&self, app: &Arc<App>, token: &str) {
        let pour_over_available = app.pour_over.is_available();
        let app_clone = Arc::clone(app);
        let current = tokio::task::spawn_blocking(move || {
            unified_profiles::list_profiles(&app_clone, None, true)
        })
        .await
        .unwrap_or_default();
        let (installation_id, seed, key_id, key_version, offset, slots_snapshot) = {
            let rt = self.runtime.lock();
            let (Some(key_id), Some(key_version)) =
                (rt.persistent.key_id, rt.persistent.key_version)
            else {
                return;
            };
            (
                rt.persistent.installation_id,
                rt.persistent.private_seed.clone(),
                key_id,
                key_version,
                rt.volatile.clock_offset_seconds,
                rt.profile_sync.slots.clone(),
            )
        };

        let mut seen_ids = BTreeSet::new();
        let now = unix_now();

        // 1. Created or modified profiles on machine -> upload to Community.
        for rec in current {
            if Uuid::parse_str(&rec.id).is_err() {
                continue;
            }
            seen_ids.insert(rec.id.clone());
            let baseline = slots_snapshot.get(&rec.id);
            if baseline.is_some_and(|b| b.checksum == rec.content_hash) {
                continue;
            }
            if self.should_skip_profile_push(&rec.id, &rec.content_hash, now) {
                continue;
            }
            let base_version = baseline.and_then(|b| b.community_version_id.clone());
            let body = json!({
                "op": "upsert",
                "brewType": rec.brew_type.as_str(),
                "machineProfileId": rec.id,
                "profileJson": rec.profile,
                "baseCommunityVersionId": base_version,
            })
            .to_string();
            let idem = crypto::deterministic_profile_change_idempotency_key(
                installation_id,
                &rec.id,
                &rec.content_hash,
            );
            match self
                .send_signed_request(
                    reqwest::Method::POST,
                    crypto::PATH_PROFILE_SYNC_CHANGES,
                    &seed,
                    key_id,
                    key_version,
                    offset,
                    Some(token),
                    Some(&idem),
                    body.as_bytes(),
                )
                .await
            {
                Ok((200..=299, text)) => {
                    let new_version = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| {
                            v.get("communityVersionId")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .or(base_version);
                    {
                        let mut rt = self.runtime.lock();
                        rt.volatile.profile_push_failures.remove(&rec.id);
                        rt.profile_sync.slots.insert(
                            rec.id.clone(),
                            ProfileSlotBaseline {
                                brew_type: rec.brew_type.as_str().into(),
                                checksum: rec.content_hash.clone(),
                                community_version_id: new_version,
                            },
                        );
                        rt.profile_sync.last_sync_at = Some(unix_now());
                    }
                    self.persist_profile_sync_async().await;
                }
                Ok((status, text)) => {
                    self.record_profile_push_failure(
                        &rec.id,
                        &rec.content_hash,
                        Some(status),
                        &format!("profile_push_http_{status}: {text}"),
                    );
                }
                Err(err) => {
                    self.record_profile_push_failure(&rec.id, &rec.content_hash, None, &err);
                }
            }
        }

        // 2. Profiles removed from machine -> notify Community (never deletes Community data).
        for (slot_id, baseline) in slots_snapshot {
            if seen_ids.contains(&slot_id) {
                continue;
            }
            // Guard against spurious mass deletes when Pour Over storage is
            // temporarily unavailable.
            if baseline.brew_type == "pour_over" && !pour_over_available {
                continue;
            }
            if self.should_skip_profile_push(&slot_id, "delete", now) {
                continue;
            }
            let body = json!({
                "op": "delete",
                "brewType": baseline.brew_type,
                "machineProfileId": slot_id,
            })
            .to_string();
            let idem = crypto::deterministic_profile_change_idempotency_key(
                installation_id,
                &slot_id,
                "delete",
            );
            match self
                .send_signed_request(
                    reqwest::Method::POST,
                    crypto::PATH_PROFILE_SYNC_CHANGES,
                    &seed,
                    key_id,
                    key_version,
                    offset,
                    Some(token),
                    Some(&idem),
                    body.as_bytes(),
                )
                .await
            {
                Ok((200..=299, _)) => {
                    {
                        let mut rt = self.runtime.lock();
                        rt.volatile.profile_push_failures.remove(&slot_id);
                        rt.profile_sync.slots.remove(&slot_id);
                        rt.profile_sync.last_sync_at = Some(unix_now());
                    }
                    self.persist_profile_sync_async().await;
                }
                Ok((status, text)) => {
                    self.record_profile_push_failure(
                        &slot_id,
                        "delete",
                        Some(status),
                        &format!("profile_delete_http_{status}: {text}"),
                    );
                }
                Err(err) => {
                    self.record_profile_push_failure(&slot_id, "delete", None, &err);
                }
            }
        }
    }

    pub(super) fn next_sleep_duration(&self) -> Duration {
        let rt = self.runtime.lock();
        if rt.persistent.enrollment.is_some() {
            return Duration::from_millis(self.poll_override_ms.unwrap_or(ENROLLMENT_POLL_MS));
        }
        if !rt.persistent.is_connected()
            || rt.persistent.paused
            || rt.volatile.force_sleeping_for_test
        {
            // Sleep indefinitely until woken by enrollment/unpause/wake/sync_now.
            return Duration::from_secs(3600);
        }
        let base = if let Some(override_ms) = self.poll_override_ms {
            Duration::from_millis(override_ms)
        } else if rt.volatile.active_until > unix_now() {
            Duration::from_millis(DEFAULT_ACTIVE_POLL_MS)
        } else {
            Duration::from_millis(
                rt.volatile
                    .server_poll_interval_ms
                    .unwrap_or(DEFAULT_IDLE_POLL_MS),
            )
        };
        if let Some((_, _, _, ready_at)) = rt.volatile.pending_dial_hover.as_ref() {
            let until_ready = ready_at.saturating_duration_since(Instant::now());
            return base.min(until_ready.max(Duration::from_millis(10)));
        }
        base
    }
}

/// Long-running background Tokio task driving enrollment exchange, unified
/// brew upload, and bidirectional Espresso + Pour Over profile sync.
pub async fn run_worker(app: Arc<App>) {
    tokio::spawn(super::doorbell::run_doorbell(app.clone()));
    if let Some(live_rx) = app.community.live_tap_rx.lock().take() {
        tokio::spawn(super::live_relay::run_live_relay(app.clone(), live_rx));
    }
    let mut brew_rx = app.brew_events.subscribe();
    let mut profile_rx = app.profile_events.subscribe();
    let wake = app.community.wake.clone();

    loop {
        // 1. Enrollment exchange (if a QR code is pending).
        let _ = app.community.step_enrollment(&app).await;

        // 2. Scan and upload any newly completed Espresso or Pour Over brews.
        let app_for_scan = app.clone();
        let _ = tokio::task::spawn_blocking(move || {
            app_for_scan
                .community
                .enqueue_new_unified_brews(&app_for_scan);
        })
        .await;
        let delivery_hint = app.community.drain_brew_queue(&app).await;

        // 3. Profile sync & delivery apply (immediately if hinted, or on tick).
        if delivery_hint {
            app.community
                .runtime
                .lock()
                .volatile
                .profile_sync_not_before = 0;
        }
        app.community.step_profile_sync(&app).await;

        // 4. Event-driven wait: wake immediately on brew completion, local
        //    profile mutation (skipping community-sync echoes), or explicit wake.
        let sleep = app.community.next_sleep_duration();
        tokio::select! {
            () = wake.notified() => {}
            event = brew_rx.recv() => {
                if let Ok(brew) = event {
                    tracing::debug!("Community worker woken by completed {:?} brew {}", brew.brew_type, brew.id);
                }
            }
            event = profile_rx.recv() => {
                if let Ok(ev) = event {
                    let is_echo = ev
                        .change_id
                        .as_deref()
                        .is_some_and(|cid| cid.starts_with("community-sync:"));
                    if !is_echo {
                        tracing::debug!("Community worker woken by local {:?} profile mutation", ev.brew_type);
                    }
                }
            }
            () = tokio::time::sleep(sleep) => {}
        }
    }
}
