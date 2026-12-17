use std::collections::BTreeSet;

use serde_json::Value;

use crate::app::App;
use crate::config::keys;
use crate::notification_broker::protocol::{MAX_TOPICS_PER_REQUEST, normalize_segment};

pub const MACHINE_BROADCAST_TOPIC: &str = "machines.broadcast";

/// Normalized `/api/v1/machine` metadata used to compute this machine's broker topics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MachineTopicInput {
    pub image_build_channel: Option<String>,
    pub image_version: Option<String>,
    pub software_version: Option<String>,
    pub firmware: Option<String>,
    pub batch_number: Option<String>,
    pub main_voltage: Option<u32>,
    pub apps: Vec<(String, String)>,
}

/// Derives deduplicated sorted `machines.*` topics from machine metadata.
pub fn derive_machine_topics(info: &MachineTopicInput) -> Vec<String> {
    let mut out = BTreeSet::new();
    out.insert(MACHINE_BROADCAST_TOPIC.to_string());

    let mut insert_opt = |kind: &str, raw: Option<&str>| {
        if let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty())
            && let Ok(seg) = normalize_segment(trimmed)
        {
            out.insert(format!("machines.{kind}.{seg}"));
        }
    };

    insert_opt("channel", info.image_build_channel.as_deref());
    insert_opt("image", info.image_version.as_deref());
    insert_opt("software", info.software_version.as_deref());
    insert_opt("firmware", info.firmware.as_deref());
    insert_opt("batch", info.batch_number.as_deref());

    if let Some(voltage) = info.main_voltage.filter(|&v| v > 0) {
        out.insert(format!("machines.voltage.{voltage}"));
    }

    for (app_id, version) in &info.apps {
        let id_trimmed = app_id.trim();
        let ver_trimmed = version.trim();
        if !id_trimmed.is_empty()
            && !ver_trimmed.is_empty()
            && let (Ok(id_seg), Ok(ver_seg)) = (
                normalize_segment(id_trimmed),
                normalize_segment(ver_trimmed),
            )
        {
            out.insert(format!("machines.app.{id_seg}.{ver_seg}"));
        }
    }

    out.into_iter().take(MAX_TOPICS_PER_REQUEST).collect()
}

/// Extracts [`MachineTopicInput`] from live [`App`] state. Returns empty topics on
/// manufacturing-mode units so factory benches do not subscribe to customer broadcasts.
pub fn topics_from_app(app: &App) -> Vec<String> {
    if app.machine.enable_manufacturing() {
        return Vec::new();
    }

    let esp_info = app.machine.esp_info();
    let firmware = esp_info.as_ref().map(|i| i.firmware_v.clone());
    let main_voltage = esp_info
        .as_ref()
        .map(|i| i.main_voltage)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.round() as u32);

    let batch_number = match app.config.get(keys::SYSTEM, keys::MACHINE_BATCH_NUMBER) {
        Value::String(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    };

    let input = MachineTopicInput {
        image_build_channel: app.ota.image_channel(),
        image_version: app.ota.image_version(),
        software_version: app.ota.software_version(),
        firmware,
        batch_number,
        main_voltage,
        apps: Vec::new(),
    };

    derive_machine_topics(&input)
}
