//! Unified brew history view over espresso (`history`) and Pour Over
//! (`brew_history`) records without requiring any SQLite schema migration.

use chrono::{DateTime, Utc};
use rusqlite::types::ValueRef;
use serde_json::{Value, json};

use crate::db::HistoryDb;
use crate::error::Result;
use crate::files::{decompress_file, patch_non_finite};
use crate::localtime::parse_stored;
use crate::pour_over::{PourOverFile, read_compressed_record, resolve_pour_over_file};

/// One normalized brew entry across espresso and Pour Over history.
#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedBrewEntry {
    pub id: String,
    pub brew_type: String,
    pub name: Option<String>,
    pub mode: Option<String>,
    pub time: Option<f64>,
    pub started_at: Option<String>,
    pub file: String,
    pub cursor: String,
}

impl UnifiedBrewEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "brew_type": self.brew_type,
            "name": self.name,
            "mode": self.mode,
            "time": self.time,
            "started_at": self.started_at,
            "file": self.file,
            "cursor": self.cursor,
        })
    }
}

/// Raw JSON bytes and metadata of a single espresso or Pour Over brew.
#[derive(Debug, Clone)]
pub struct UnifiedBrewRaw {
    pub entry: UnifiedBrewEntry,
    pub raw_json: Vec<u8>,
}

fn text_col(row: &rusqlite::Row<'_>, index: usize) -> Result<Option<String>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => Ok(Some(String::from_utf8_lossy(bytes).into_owned())),
        ValueRef::Integer(n) => Ok(Some(n.to_string())),
        ValueRef::Real(n) => Ok(Some(n.to_string())),
        ValueRef::Blob(_) => Ok(None),
    }
}

fn parse_stored_timestamp(
    raw: Option<&str>,
    zone: &crate::localtime::LocalZone,
) -> (Option<f64>, Option<String>, i64) {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None, 0);
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        let utc = dt.with_timezone(&Utc);
        let secs = utc.timestamp() as f64 + f64::from(utc.timestamp_subsec_nanos()) / 1e9;
        let ms = utc.timestamp_millis();
        return (Some(secs), Some(utc.to_rfc3339()), ms);
    }
    if let Ok(stored) = parse_stored(text) {
        let whole = match stored.offset {
            Some(offset) => stored.naive.seconds - i64::from(offset),
            None => zone.local_to_utc(stored.naive.seconds),
        };
        let nanos = stored
            .naive
            .microsecond
            .saturating_mul(1000)
            .min(999_999_999);
        let secs = whole as f64 + f64::from(stored.naive.microsecond) / 1e6;
        let started_at = DateTime::<Utc>::from_timestamp(whole, nanos).map(|dt| dt.to_rfc3339());
        let ms = whole * 1000 + i64::from(stored.naive.microsecond / 1000);
        return (Some(secs), started_at, ms);
    }
    (None, None, 0)
}

fn make_cursor(sort_ms: i64, brew_type: &str, id: &str) -> String {
    let clamped = sort_ms.max(0);
    format!("{clamped:016}:{brew_type}:{id}")
}

impl HistoryDb {
    /// List espresso and/or Pour Over brews under one unified envelope and
    /// deterministic cursor (`<ms>:<brew_type>:<id>`).
    pub fn list_unified_brews(
        &self,
        brew_types: Option<&[String]>,
        after_cursor: Option<&str>,
        descending: bool,
        max_results: i64,
    ) -> Result<Vec<UnifiedBrewEntry>> {
        let limit = max_results.clamp(1, 201) as usize;
        let include_espresso = brew_types
            .is_none_or(|types| types.is_empty() || types.iter().any(|t| t == "espresso"));
        let include_pour_over = brew_types
            .is_none_or(|types| types.is_empty() || types.iter().any(|t| t == "pour_over"));
        let after = after_cursor.filter(|s| !s.is_empty());
        let order = if descending { "DESC" } else { "ASC" };

        let matches_after = |cursor: &str| -> bool {
            match after {
                Some(bound) if descending => cursor < bound,
                Some(bound) => cursor > bound,
                None => true,
            }
        };

        let conn = self.connection();
        let mut entries = Vec::new();

        if include_espresso {
            let sql = format!(
                "SELECT uuid, file, time, profile_name FROM history \
                 WHERE uuid IS NOT NULL AND file IS NOT NULL \
                 ORDER BY time {order}, uuid {order}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            let mut collected = 0usize;
            while let Some(row) = rows.next()? {
                let Some(id) = text_col(row, 0)?.filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(file) = text_col(row, 1)?.filter(|s| !s.is_empty()) else {
                    continue;
                };
                let raw_time = text_col(row, 2)?;
                let name = text_col(row, 3)?;
                let (time, started_at, sort_ms) =
                    parse_stored_timestamp(raw_time.as_deref(), &self.zone);
                let cursor = make_cursor(sort_ms, "espresso", &id);
                if !matches_after(&cursor) {
                    continue;
                }
                entries.push(UnifiedBrewEntry {
                    id,
                    brew_type: "espresso".into(),
                    name,
                    mode: None,
                    time,
                    started_at,
                    file,
                    cursor,
                });
                collected += 1;
                if collected >= limit {
                    break;
                }
            }
        }

        if include_pour_over {
            let has_table: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'brew_history'",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if has_table {
                let sql = format!(
                    "SELECT uuid, brew_type, mode, file, time, name FROM brew_history \
                     WHERE uuid IS NOT NULL AND file IS NOT NULL \
                     ORDER BY time {order}, uuid {order}"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query([])?;
                let mut collected = 0usize;
                while let Some(row) = rows.next()? {
                    let Some(id) = text_col(row, 0)?.filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let brew_type = text_col(row, 1)?.unwrap_or_else(|| "pour_over".into());
                    if brew_types.is_some_and(|types| {
                        !types.is_empty() && !types.iter().any(|t| t == &brew_type)
                    }) {
                        continue;
                    }
                    let mode = text_col(row, 2)?;
                    let Some(file) = text_col(row, 3)?.filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let raw_time = text_col(row, 4)?;
                    let name = text_col(row, 5)?;
                    let (time, started_at, sort_ms) =
                        parse_stored_timestamp(raw_time.as_deref(), &self.zone);
                    let cursor = make_cursor(sort_ms, &brew_type, &id);
                    if !matches_after(&cursor) {
                        continue;
                    }
                    entries.push(UnifiedBrewEntry {
                        id,
                        brew_type,
                        name,
                        mode,
                        time,
                        started_at,
                        file,
                        cursor,
                    });
                    collected += 1;
                    if collected >= limit {
                        break;
                    }
                }
            }
        }

        if descending {
            entries.sort_by(|a, b| b.cursor.cmp(&a.cursor));
        } else {
            entries.sort_by(|a, b| a.cursor.cmp(&b.cursor));
        }

        entries.truncate(limit);
        Ok(entries)
    }

    /// Look up one espresso or Pour Over brew by UUID and return its exact
    /// decompressed JSON payload.
    pub fn read_unified_brew_raw(&self, id: &str) -> Result<Option<UnifiedBrewRaw>> {
        if id.is_empty() {
            return Ok(None);
        }
        let conn = self.connection();

        // Check espresso history first.
        let mut espresso_stmt = conn
            .prepare("SELECT uuid, file, time, profile_name FROM history WHERE uuid = ? LIMIT 1")?;
        let mut espresso_rows = espresso_stmt.query([id])?;
        if let Some(row) = espresso_rows.next()? {
            let uuid = text_col(row, 0)?.unwrap_or_else(|| id.to_string());
            let file = text_col(row, 1)?.unwrap_or_default();
            let raw_time = text_col(row, 2)?;
            let name = text_col(row, 3)?;
            drop(espresso_rows);
            drop(espresso_stmt);
            drop(conn);

            let (time, started_at, sort_ms) =
                parse_stored_timestamp(raw_time.as_deref(), &self.zone);
            let full_path = self.paths.shot_dir().join(&file);
            if !full_path.is_file() {
                return Ok(None);
            }
            let mut raw = if file.ends_with(".zst") {
                decompress_file(&full_path, None)?
            } else {
                std::fs::read(&full_path)?
            };
            let _ = patch_non_finite(&mut raw);
            let cursor = make_cursor(sort_ms, "espresso", &uuid);
            return Ok(Some(UnifiedBrewRaw {
                entry: UnifiedBrewEntry {
                    id: uuid,
                    brew_type: "espresso".into(),
                    name,
                    mode: None,
                    time,
                    started_at,
                    file,
                    cursor,
                },
                raw_json: raw,
            }));
        }
        drop(espresso_rows);
        drop(espresso_stmt);

        // Check brew_history (Pour Over).
        let has_table: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'brew_history'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !has_table {
            return Ok(None);
        }

        let mut po_stmt = conn.prepare(
            "SELECT uuid, brew_type, mode, file, time, name FROM brew_history WHERE uuid = ? LIMIT 1",
        )?;
        let mut po_rows = po_stmt.query([id])?;
        if let Some(row) = po_rows.next()? {
            let uuid = text_col(row, 0)?.unwrap_or_else(|| id.to_string());
            let brew_type = text_col(row, 1)?.unwrap_or_else(|| "pour_over".into());
            let mode = text_col(row, 2)?;
            let file = text_col(row, 3)?.unwrap_or_default();
            let raw_time = text_col(row, 4)?;
            let name = text_col(row, 5)?;
            drop(po_rows);
            drop(po_stmt);
            drop(conn);

            let (time, started_at, sort_ms) =
                parse_stored_timestamp(raw_time.as_deref(), &self.zone);
            let root = self.paths.pour_over_dir();
            let PourOverFile::Record(full_path) = resolve_pour_over_file(&root, &file)? else {
                return Ok(None);
            };
            let raw = read_compressed_record(&full_path)?;
            let cursor = make_cursor(sort_ms, &brew_type, &uuid);
            return Ok(Some(UnifiedBrewRaw {
                entry: UnifiedBrewEntry {
                    id: uuid,
                    brew_type,
                    name,
                    mode,
                    time,
                    started_at,
                    file,
                    cursor,
                },
                raw_json: raw,
            }));
        }

        Ok(None)
    }
}
