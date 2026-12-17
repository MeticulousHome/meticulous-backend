use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Persisted notification broker cursor, seen message IDs, and known topics.
/// Stored under `config_dir` so it survives reboots and is wiped on factory reset.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerStateData {
    #[serde(default)]
    pub last_seq: u64,
    #[serde(default)]
    pub seen_ids: BTreeMap<String, i64>,
    #[serde(default)]
    pub known_topics: BTreeSet<String>,
}

#[derive(Debug)]
pub struct BrokerState {
    path: PathBuf,
    data: BrokerStateData,
}

impl BrokerState {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let data = if path.exists() {
            let raw = fs::read(&path)?;
            if raw.is_empty() {
                BrokerStateData::default()
            } else {
                serde_json::from_slice(&raw)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            }
        } else {
            BrokerStateData::default()
        };

        Ok(Self { path, data })
    }

    pub fn data(&self) -> &BrokerStateData {
        &self.data
    }

    pub fn last_seq(&self) -> u64 {
        self.data.last_seq
    }

    pub fn newly_added_topics(&self, desired: &[String]) -> Vec<String> {
        desired
            .iter()
            .filter(|t| !self.data.known_topics.contains(*t))
            .cloned()
            .collect()
    }

    pub fn is_seen(&self, id: &str) -> bool {
        self.data.seen_ids.contains_key(id)
    }

    pub fn record_seen(
        &mut self,
        id: &str,
        expires_at: i64,
        seq: u64,
        now_unix: i64,
        prune_expired: bool,
    ) {
        if prune_expired {
            let cutoff = now_unix.saturating_sub(3600);
            self.data.seen_ids.retain(|_, exp| *exp >= cutoff);
        }
        self.data.seen_ids.insert(id.to_string(), expires_at);
        self.data.last_seq = self.data.last_seq.max(seq);
    }

    pub fn advance_seq(&mut self, seq: u64) {
        self.data.last_seq = self.data.last_seq.max(seq);
    }

    pub fn mark_topics_known(&mut self, topics: &[String]) {
        for topic in topics {
            self.data.known_topics.insert(topic.clone());
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}
