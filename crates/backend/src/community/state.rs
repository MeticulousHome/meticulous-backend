//! Persistent state, durable upload queue, and profile-sync slot baselines
//! stored under `$CONFIG_PATH/community-upload/` (`0700` dir, `0600` files).
//!
//! `state.json` preserves camelCase compatibility with existing Tauri/Qt Dial
//! enrollments so already-paired machines upgrade seamlessly without re-pairing.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ring::signature::KeyPair;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::crypto;

pub const STATE_FILE: &str = "state.json";
pub const PROFILE_SYNC_FILE: &str = "profile-sync.json";
pub const QUEUE_DIR: &str = "queue";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentState {
    pub challenge: String,
    pub issued_at: i64,
    /// Legacy Qt Dial `state.json` omitted `expiresAt`; default to 0 so
    /// in-flight enrollments never fail deserialization on upgrade.
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub machine_serial: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedShot {
    /// Legacy Qt Dial `state.json` named this field `id`.
    #[serde(alias = "id")]
    pub queue_id: Uuid,
    pub source_shot_id: String,
    /// Legacy Qt Dial `state.json` named this field `historyKind`.
    #[serde(default, alias = "historyKind")]
    pub brew_type: Option<String>,
    /// Legacy Qt Dial `state.json` named this field `attemptCount`.
    #[serde(default, alias = "attemptCount")]
    pub attempts: u32,
    #[serde(default)]
    pub next_attempt_at: i64,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentState {
    pub installation_id: Uuid,
    pub private_seed: String,
    pub public_key: String,
    pub enrollment: Option<EnrollmentState>,
    pub authorization_id: Option<Uuid>,
    pub key_id: Option<Uuid>,
    pub key_version: Option<u32>,
    pub paused: bool,
    #[serde(default)]
    pub history_baselined: bool,
    #[serde(default)]
    pub history_cursor: Option<String>,
    #[serde(default)]
    pub pour_over_history_baselined: bool,
    #[serde(default)]
    pub pour_over_history_cursor: Option<String>,
    #[serde(default)]
    pub unified_brew_baselined: bool,
    #[serde(default)]
    pub unified_brew_cursor: Option<String>,
    #[serde(default)]
    pub queue: Vec<QueuedShot>,
    #[serde(default)]
    pub last_success_at: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_retry_at: Option<i64>,
}

impl fmt::Debug for PersistentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistentState")
            .field("installation_id", &self.installation_id)
            .field("private_seed", &redactor::REDACTED)
            .field("public_key", &self.public_key)
            .field("enrollment", &self.enrollment)
            .field("authorization_id", &self.authorization_id)
            .field("key_id", &self.key_id)
            .field("key_version", &self.key_version)
            .field("paused", &self.paused)
            .field("queue_len", &self.queue.len())
            .field("last_success_at", &self.last_success_at)
            .field("last_error", &self.last_error)
            .field("last_retry_at", &self.last_retry_at)
            .finish()
    }
}

impl PersistentState {
    pub fn fresh() -> Result<Self, String> {
        let (private_seed, public_key) = crypto::generate_keypair_strings()?;
        Ok(Self {
            installation_id: Uuid::new_v4(),
            private_seed,
            public_key,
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
            last_error: None,
            last_retry_at: None,
        })
    }

    pub fn is_connected(&self) -> bool {
        self.authorization_id.is_some() && self.key_id.is_some() && self.key_version.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSlotBaseline {
    pub brew_type: String,
    pub checksum: String,
    pub community_version_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSyncState {
    pub enabled: bool,
    pub baselined: bool,
    #[serde(default)]
    pub slots: BTreeMap<String, ProfileSlotBaseline>,
    #[serde(default)]
    pub last_sync_at: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunityStatus {
    pub state: String,
    pub connected: bool,
    pub paused: bool,
    pub pending_count: usize,
    pub profile_sync_enabled: bool,
    pub last_success_at: Option<i64>,
    pub last_error: Option<String>,
    pub last_retry_at: Option<i64>,
    pub enrollment_expires_at: Option<i64>,
}

impl CommunityStatus {
    pub fn sio_type() -> tstype::Ts {
        use tstype::{Ts, field};
        Ts::named(
            "CommunityStatusPayload",
            "The `community_status` event emitted when Community pairing, pause, queue, or profile-sync state changes.",
            Ts::object([
                field(
                    "state",
                    Ts::literals(["not_connected", "connected", "upload_paused"]),
                ),
                field("connected", Ts::Boolean),
                field("paused", Ts::Boolean),
                field("pendingCount", Ts::Number),
                field("profileSyncEnabled", Ts::Boolean),
                field("lastSuccessAt", Ts::nullable(Ts::Number)),
                field("lastError", Ts::nullable(Ts::String)),
                field("lastRetryAt", Ts::nullable(Ts::Number)),
                field("enrollmentExpiresAt", Ts::nullable(Ts::Number)),
            ]),
        )
    }

    pub fn from_state(persistent: &PersistentState, profile_sync: &ProfileSyncState) -> Self {
        let connected = persistent.is_connected();
        let state = if !connected {
            "not_connected"
        } else if persistent.paused {
            "upload_paused"
        } else {
            "connected"
        };
        Self {
            state: state.into(),
            connected,
            paused: persistent.paused,
            pending_count: persistent.queue.len(),
            profile_sync_enabled: connected && profile_sync.enabled,
            last_success_at: persistent.last_success_at,
            last_error: persistent.last_error.clone(),
            last_retry_at: persistent.last_retry_at,
            enrollment_expires_at: persistent.enrollment.as_ref().map(|e| e.expires_at),
        }
    }
}

#[derive(Clone)]
pub struct Storage {
    root: PathBuf,
}

impl Storage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn ensure_dirs(&self) -> Result<(), String> {
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.queue_dir())?;
        Ok(())
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join(STATE_FILE)
    }

    pub fn profile_sync_path(&self) -> PathBuf {
        self.root.join(PROFILE_SYNC_FILE)
    }

    pub fn queue_dir(&self) -> PathBuf {
        self.root.join(QUEUE_DIR)
    }

    pub fn queue_file(&self, queue_id: Uuid) -> PathBuf {
        self.queue_dir().join(format!("{queue_id}.json"))
    }

    pub fn load_state(&self) -> Result<PersistentState, String> {
        self.ensure_dirs()?;
        let path = self.state_path();
        if !path.exists() {
            let fresh = PersistentState::fresh()?;
            self.save_state(&fresh)?;
            return Ok(fresh);
        }
        let bytes = fs::read(&path).map_err(|e| format!("read state.json: {e}"))?;
        let mut state: PersistentState =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse state.json: {e}"))?;
        // Legacy Qt Dial `state.json` omitted `expiresAt`; synthesize a 15-minute
        // TTL from `issuedAt` so an in-flight enrollment does not immediately expire.
        if let Some(enrollment) = state.enrollment.as_mut()
            && enrollment.expires_at == 0
            && enrollment.issued_at > 0
        {
            enrollment.expires_at = enrollment.issued_at + 900;
        }
        // Validate private key seed matches stored public key.
        let kp = crypto::keypair_from_seed_b64(&state.private_seed)?;
        let derived_pub = crypto::base64url_encode(kp.public_key().as_ref());
        if derived_pub != state.public_key {
            return Err("stored Ed25519 keypair mismatch".into());
        }
        Ok(state)
    }

    pub fn save_state(&self, state: &PersistentState) -> Result<(), String> {
        self.ensure_dirs()?;
        let bytes = serde_json::to_vec(state).map_err(|e| format!("serialize state.json: {e}"))?;
        write_private_file_atomic(&self.state_path(), &bytes)
    }

    pub fn load_profile_sync(&self) -> Result<ProfileSyncState, String> {
        self.ensure_dirs()?;
        let path = self.profile_sync_path();
        if !path.exists() {
            return Ok(ProfileSyncState::default());
        }
        let bytes = fs::read(&path).map_err(|e| format!("read profile-sync.json: {e}"))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("parse profile-sync.json: {e}"))
    }

    pub fn save_profile_sync(&self, state: &ProfileSyncState) -> Result<(), String> {
        self.ensure_dirs()?;
        let bytes =
            serde_json::to_vec(state).map_err(|e| format!("serialize profile-sync.json: {e}"))?;
        write_private_file_atomic(&self.profile_sync_path(), &bytes)
    }

    pub fn write_queue_body(&self, queue_id: Uuid, body: &[u8]) -> Result<(), String> {
        self.ensure_dirs()?;
        write_private_file_atomic(&self.queue_file(queue_id), body)
    }

    pub fn read_queue_body(&self, queue_id: Uuid) -> Result<Vec<u8>, String> {
        fs::read(self.queue_file(queue_id)).map_err(|e| format!("read queued body: {e}"))
    }

    pub fn remove_queue_body(&self, queue_id: Uuid) {
        let _ = fs::remove_file(self.queue_file(queue_id));
    }

    pub fn wipe_all(&self) -> Result<(), String> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root).map_err(|e| format!("wipe community storage: {e}"))?;
        }
        Ok(())
    }

    /// Preserve an unparseable `state.json` under `state.json.corrupt.<ts>` so
    /// recovery never silently destroys pairing credentials.
    pub fn backup_corrupt_state(&self, ts: i64) -> Option<PathBuf> {
        let src = self.state_path();
        if !src.exists() {
            return None;
        }
        let dst = self.root.join(format!("{STATE_FILE}.corrupt.{ts}"));
        match fs::rename(&src, &dst) {
            Ok(()) => Some(dst),
            Err(err) => {
                tracing::error!(
                    src = %src.display(),
                    dst = %dst.display(),
                    error = %err,
                    "Failed to back up corrupt Community state.json"
                );
                None
            }
        }
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|e| format!("create {}: {e}", path.display()))?;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("missing parent for {}", path.display()))?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("atomic write {}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1. **Customer/Dial regression prevented:** debug logs or panics must
    ///    never leak the Ed25519 `private_seed`, and a corrupt `state.json`
    ///    must be backed up rather than silently overwritten.
    /// 2. **Expected-value source:** `redactor::REDACTED` and `Storage::backup_corrupt_state`.
    /// 3. **Bug caught:** accidental secret exposure via `Debug` or silent unpairing.
    #[test]
    fn debug_redacts_private_seed_and_corrupt_state_is_backed_up() {
        let state = PersistentState::fresh().expect("fresh state");
        let seed = state.private_seed.clone();
        let dbg = format!("{state:?}");
        assert!(!dbg.contains(&seed));
        assert!(dbg.contains(redactor::REDACTED));

        let dir = tempfile::tempdir().expect("tempdir");
        let storage = Storage::new(dir.path().join("community-upload"));
        assert!(storage.backup_corrupt_state(12345).is_none());

        storage.ensure_dirs().expect("dirs");
        fs::write(storage.state_path(), b"{not-json").expect("write corrupt");
        let backup = storage
            .backup_corrupt_state(12345)
            .expect("backup path returned");
        assert!(backup.ends_with("state.json.corrupt.12345"));
        assert!(backup.exists());
        assert!(!storage.state_path().exists());
    }
}
