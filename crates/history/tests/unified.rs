//! Tests for `history::unified`: unified espresso + Pour Over listing,
//! ascending/descending cursor pagination, `brew_type` filtering, and raw
//! decompressed payload reads.
//!
//! 1. **Customer/Dial regression prevented:** `/api/v2/brews` pagination skips
//!    or duplicates brews across pages, breaks `sort=asc` or `after` cursors,
//!    or `/api/v2/brews/{id}/raw` fails to decompress saved records.
//! 2. **Expected-value source:** `crates/history/src/unified.rs` cursor format
//!    (`<ms>:<brew_type>:<id>`) and `crates/backend/src/api/v2.rs`.
//! 3. **Bug caught:** SQL ordering/cursor bugs, full-table truncation errors,
//!    or broken raw file decompression in `unified.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Env;
use history::pour_over::PourOverSession;
use serde_json::{Value, json};

fn sample_pour_over(session_id: &str, started_at: &str, completed_at: &str, name: &str) -> Value {
    json!({
        "schemaVersion": 4,
        "id": session_id,
        "brewType": "pour_over",
        "mode": "free_pour",
        "name": name,
        "source": "dial",
        "startedAt": started_at,
        "completedAt": completed_at,
        "recipe": {
            "profileId": null,
            "profileName": name,
            "doseG": 15,
            "temperatureC": 92,
            "targetWaterG": null,
            "targetDurationMs": null,
            "pourTargets": [],
        },
        "measurements": {
            "serverBaselineG": 0.0,
            "brewerG": 134.2,
            "setupG": 149.2,
            "doseG": 15.0,
            "waterTemperatureC": 92,
            "waterPouredG": 225.0,
            "beverageG": 196.0,
            "retainedG": 29.0,
            "durationMs": 135000,
            "status": "measured",
        },
        "pours": [{
            "number": 1, "startTimeMs": 0, "endTimeMs": 10000, "startWeightG": 0,
            "endWeightG": 40.0, "waterG": 40.0, "averageFlowGps": 4.0, "peakFlowGps": 4.8,
        }],
        "samples": [{"t": 0, "w": 0, "f": 0.8, "p": 1}, {"t": 10000, "w": 40.0, "f": 0.1, "p": 0}],
        "completion": "brewer_removed",
        "sync": {"status": "pending", "attempts": 0},
    })
}

#[test]
fn unified_brews_paginates_asc_and_desc_and_reads_raw_payload() {
    let env = Env::new();
    let db = env.open();
    db.migrate().unwrap();

    let s1 = PourOverSession::validate(&sample_pour_over(
        "11111111-1111-4111-8111-111111111111",
        "2026-08-16T08:00:00.000Z",
        "2026-08-16T08:02:15.000Z",
        "First Brew",
    ))
    .unwrap();
    let s2 = PourOverSession::validate(&sample_pour_over(
        "22222222-2222-4222-8222-222222222222",
        "2026-08-16T09:00:00.000Z",
        "2026-08-16T09:02:15.000Z",
        "Second Brew",
    ))
    .unwrap();
    let s3 = PourOverSession::validate(&sample_pour_over(
        "33333333-3333-4333-8333-333333333333",
        "2026-08-16T10:00:00.000Z",
        "2026-08-16T10:02:15.000Z",
        "Third Brew",
    ))
    .unwrap();

    db.save_pour_over(&s1).unwrap();
    db.save_pour_over(&s2).unwrap();
    db.save_pour_over(&s3).unwrap();

    // Descending page 1 (limit + 1 probe = 3, page size = 2).
    let page1_desc = db.list_unified_brews(None, None, true, 3).unwrap();
    assert_eq!(page1_desc.len(), 3);
    assert_eq!(page1_desc[0].id, "33333333-3333-4333-8333-333333333333");
    assert_eq!(page1_desc[1].id, "22222222-2222-4222-8222-222222222222");

    // Descending page 2 using cursor from item 1 -> only 1 item left (no more pages).
    let page2_desc = db
        .list_unified_brews(None, Some(&page1_desc[1].cursor), true, 3)
        .unwrap();
    assert_eq!(page2_desc.len(), 1);
    assert_eq!(page2_desc[0].id, "11111111-1111-4111-8111-111111111111");

    // Ascending order with after cursor.
    let page1_asc = db.list_unified_brews(None, None, false, 2).unwrap();
    assert_eq!(page1_asc.len(), 2);
    assert_eq!(page1_asc[0].id, "11111111-1111-4111-8111-111111111111");
    assert_eq!(page1_asc[1].id, "22222222-2222-4222-8222-222222222222");

    let page2_asc = db
        .list_unified_brews(None, Some(&page1_asc[1].cursor), false, 2)
        .unwrap();
    assert_eq!(page2_asc.len(), 1);
    assert_eq!(page2_asc[0].id, "33333333-3333-4333-8333-333333333333");

    // brew_type filter excluding pour_over returns empty.
    let espresso_only = db
        .list_unified_brews(Some(&["espresso".to_string()]), None, true, 10)
        .unwrap();
    assert!(espresso_only.is_empty());

    // Raw decompressed payload read returns the full JSON record.
    let raw = db
        .read_unified_brew_raw("22222222-2222-4222-8222-222222222222")
        .unwrap()
        .expect("saved pour-over should be readable raw");
    assert_eq!(raw.entry.brew_type, "pour_over");
    let parsed: Value = serde_json::from_slice(&raw.raw_json).unwrap();
    assert_eq!(parsed["name"], "Second Brew");
    assert_eq!(parsed["measurements"]["beverageG"], 196.0);

    // Nonexistent id returns None.
    assert!(db.read_unified_brew_raw("nonexistent").unwrap().is_none());
}
