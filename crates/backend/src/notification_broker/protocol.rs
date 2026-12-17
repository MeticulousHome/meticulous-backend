use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u8 = 1;
pub const ALG_ED25519: &str = "ed25519";
pub const SIGNING_DOMAIN: &str = "meticulous-msg-v1";
pub const MAX_SEGMENT_LEN: usize = 64;
pub const MAX_TOPIC_LEN: usize = 256;
pub const MAX_TOPICS_PER_REQUEST: usize = 128;

pub const KIND_ANNOUNCEMENT: &str = "announcement";
pub const KIND_ALERT: &str = "alert";
pub const KIND_MAINTENANCE: &str = "maintenance";
pub const KIND_UPDATE_NOTICE: &str = "update_notice";
pub const KIND_RETRACT: &str = "retract";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid topic segment: {0}")]
    InvalidTopicSegment(String),

    #[error("invalid topic '{0}'")]
    InvalidTopic(String),

    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),

    #[error("envelope contains no signatures")]
    MissingSignature,

    #[error("no trusted signature matched for this envelope")]
    UntrustedSignature,

    #[error("signature uses revoked key id: {0}")]
    RevokedKey(String),

    #[error("signature verification failed")]
    InvalidSignature,

    #[error("invalid base64url encoding: {0}")]
    InvalidBase64(String),

    #[error("invalid key material: {0}")]
    InvalidKey(String),

    #[error("invalid message json: {0}")]
    InvalidJson(String),

    #[error("topic mismatch: expected '{expected}', got '{actual}'")]
    TopicMismatch { expected: String, actual: String },

    #[error("message expired at {expires_at} (now={now})")]
    Expired { expires_at: i64, now: i64 },

    #[error("message id cannot be empty")]
    EmptyMessageId,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryOptions {
    #[serde(default = "default_true")]
    pub inbox: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub home_banner: bool,
    #[serde(default)]
    pub persist_across_reboot: bool,
    #[serde(default)]
    pub priority: Priority,
}

impl Default for DeliveryOptions {
    fn default() -> Self {
        Self {
            inbox: true,
            push: false,
            home_banner: false,
            persist_across_reboot: false,
            priority: Priority::Normal,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalizedContent {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageContent {
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub i18n: BTreeMap<String, LocalizedContent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub topic: String,
    pub issued_at: i64,
    pub expires_at: i64,
    pub kind: String,
    #[serde(default)]
    pub delivery: DeliveryOptions,
    #[serde(default)]
    pub target: serde_json::Value,
    pub content: MessageContent,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureEntry {
    pub alg: String,
    pub kid: String,
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEnvelope {
    pub v: u8,
    pub payload: String,
    pub sigs: Vec<SignatureEntry>,
}

/// Exact domain-separated byte sequence signed and verified across Rust and TypeScript.
pub fn signing_input(alg: &str, kid: &str, payload_b64: &str) -> Vec<u8> {
    let cap = SIGNING_DOMAIN.len() + alg.len() + kid.len() + payload_b64.len() + 3;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(SIGNING_DOMAIN.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(alg.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(kid.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(payload_b64.as_bytes());
    out
}

/// Normalizes an attribute string into a valid topic segment `[a-z0-9_-]{1,64}`.
pub fn normalize_segment(raw: &str) -> Result<String, ProtocolError> {
    let mut out = String::with_capacity(raw.len().min(MAX_SEGMENT_LEN));
    let mut prev_dash = false;

    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        let mapped = if lower.is_ascii_alphanumeric() || lower == '_' || lower == '-' {
            lower
        } else {
            '-'
        };

        if mapped == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(mapped);
            prev_dash = false;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }

    if out.len() > MAX_SEGMENT_LEN {
        out.truncate(MAX_SEGMENT_LEN);
        while out.ends_with('-') {
            out.pop();
        }
    }

    if out.is_empty() {
        return Err(ProtocolError::InvalidTopicSegment(raw.to_string()));
    }

    Ok(out)
}

/// Validates `^(machines|companion)\.[a-z0-9_-]+(\.[a-z0-9_-]+)*$`.
pub fn validate_topic(topic: &str) -> Result<(), ProtocolError> {
    if topic.is_empty() || topic.len() > MAX_TOPIC_LEN {
        return Err(ProtocolError::InvalidTopic(topic.to_string()));
    }

    let mut segments = topic.split('.');
    let Some(root) = segments.next() else {
        return Err(ProtocolError::InvalidTopic(topic.to_string()));
    };
    if root != "machines" && root != "companion" {
        return Err(ProtocolError::InvalidTopic(topic.to_string()));
    }

    let mut count = 0usize;
    for seg in segments {
        count += 1;
        if seg.is_empty()
            || seg.len() > MAX_SEGMENT_LEN
            || !seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(ProtocolError::InvalidTopic(topic.to_string()));
        }
    }

    if count == 0 {
        return Err(ProtocolError::InvalidTopic(topic.to_string()));
    }

    Ok(())
}

/// Client trust store mapping `kid -> VerifyingKey` plus revoked key IDs.
#[derive(Debug, Clone, Default)]
pub struct TrustStore {
    keys: BTreeMap<String, VerifyingKey>,
    revoked_kids: BTreeSet<String>,
}

impl TrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_b64(
        &mut self,
        kid: impl Into<String>,
        pubkey_b64: &str,
    ) -> Result<(), ProtocolError> {
        let raw = URL_SAFE_NO_PAD
            .decode(pubkey_b64.trim())
            .map_err(|e| ProtocolError::InvalidBase64(e.to_string()))?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| ProtocolError::InvalidKey("public key must be 32 bytes".to_string()))?;
        let vk = VerifyingKey::from_bytes(&bytes)
            .map_err(|e| ProtocolError::InvalidKey(e.to_string()))?;
        self.keys.insert(kid.into(), vk);
        Ok(())
    }

    pub fn revoke(&mut self, kid: impl Into<String>) {
        self.revoked_kids.insert(kid.into());
    }

    pub fn from_json_map(keys_json: &str, revoked_csv: &str) -> Result<Self, ProtocolError> {
        let parsed: BTreeMap<String, String> = serde_json::from_str(keys_json)
            .map_err(|e| ProtocolError::InvalidJson(e.to_string()))?;
        let mut store = Self::new();
        for (kid, pub_b64) in parsed {
            store.insert_b64(kid, &pub_b64)?;
        }
        for kid in revoked_csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            store.revoke(kid.to_string());
        }
        Ok(store)
    }

    pub fn has_active_keys(&self) -> bool {
        self.keys.keys().any(|k| !self.revoked_kids.contains(k))
    }
}

/// Verifies a [`SignedEnvelope`] against `trust_store`, `expected_topic`, and optionally `now_unix`.
pub fn verify_envelope(
    envelope: &SignedEnvelope,
    expected_topic: &str,
    now_unix: i64,
    trust_store: &TrustStore,
    enforce_expiry: bool,
) -> Result<Message, ProtocolError> {
    if envelope.v != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(envelope.v));
    }
    if envelope.sigs.is_empty() {
        return Err(ProtocolError::MissingSignature);
    }

    let mut saw_revoked: Option<String> = None;
    let mut saw_trusted_bad_sig = false;
    let mut verified = false;

    for entry in &envelope.sigs {
        if entry.alg != ALG_ED25519 {
            continue;
        }
        if trust_store.revoked_kids.contains(&entry.kid) {
            saw_revoked.get_or_insert_with(|| entry.kid.clone());
            continue;
        }
        let Some(vk) = trust_store.keys.get(&entry.kid) else {
            continue;
        };

        let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(&entry.sig) else {
            saw_trusted_bad_sig = true;
            continue;
        };
        let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
            saw_trusted_bad_sig = true;
            continue;
        };
        let sig = Signature::from_bytes(&sig_arr);
        let input = signing_input(&entry.alg, &entry.kid, &envelope.payload);
        if vk.verify_strict(&input, &sig).is_ok() {
            verified = true;
            break;
        }
        saw_trusted_bad_sig = true;
    }

    if !verified {
        if let Some(kid) = saw_revoked
            && !saw_trusted_bad_sig
        {
            return Err(ProtocolError::RevokedKey(kid));
        }
        if saw_trusted_bad_sig {
            return Err(ProtocolError::InvalidSignature);
        }
        return Err(ProtocolError::UntrustedSignature);
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(&envelope.payload)
        .map_err(|e| ProtocolError::InvalidBase64(e.to_string()))?;
    let msg: Message = serde_json::from_slice(&payload_bytes)
        .map_err(|e| ProtocolError::InvalidJson(e.to_string()))?;

    if msg.id.trim().is_empty() {
        return Err(ProtocolError::EmptyMessageId);
    }
    validate_topic(&msg.topic)?;
    if msg.topic != expected_topic {
        return Err(ProtocolError::TopicMismatch {
            expected: expected_topic.to_string(),
            actual: msg.topic,
        });
    }
    if enforce_expiry && now_unix > msg.expires_at {
        return Err(ProtocolError::Expired {
            expires_at: msg.expires_at,
            now: now_unix,
        });
    }

    Ok(msg)
}
