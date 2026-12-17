use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use serde::Deserialize;
use tempfile::tempdir;

use super::client::{FetchPage, StoredMessage, parse_sse_frame};
use super::protocol::{
    ALG_ED25519, DeliveryOptions, Message, MessageContent, PROTOCOL_VERSION, Priority,
    ProtocolError, SignatureEntry, SignedEnvelope, TrustStore, normalize_segment, signing_input,
    validate_topic, verify_envelope,
};
use super::state::BrokerState;
use super::topics::{MachineTopicInput, derive_machine_topics};
use super::{
    MIN_VALID_UNIX_TIMESTAMP, MessageHandler, NotificationBrokerConfig, NotificationBrokerService,
    is_clock_plausible,
};

#[derive(Deserialize)]
struct VectorFile {
    public_keys: BTreeMap<String, String>,
    revoked_kids: Vec<String>,
    now_unix: i64,
    vectors: Vec<TestVector>,
}

#[derive(Deserialize)]
struct TestVector {
    name: String,
    expected_topic: String,
    expected_result: String,
    envelope: SignedEnvelope,
}

fn sign_test_message(seed: [u8; 32], kid: &str, msg: &Message) -> (SignedEnvelope, String) {
    let sk = SigningKey::from_bytes(&seed);
    let pk_b64 = URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes());
    let payload_bytes = serde_json::to_vec(msg).expect("serialize test message");
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_bytes);
    let input = signing_input(ALG_ED25519, kid, &payload_b64);
    let sig = sk.sign(&input);
    let env = SignedEnvelope {
        v: PROTOCOL_VERSION,
        payload: payload_b64,
        sigs: vec![SignatureEntry {
            alg: ALG_ED25519.to_string(),
            kid: kid.to_string(),
            sig: URL_SAFE_NO_PAD.encode(sig.to_bytes()),
        }],
    };
    (env, pk_b64)
}

fn sample_msg(id: &str, topic: &str, expires_at: i64) -> Message {
    Message {
        id: id.to_string(),
        topic: topic.to_string(),
        issued_at: MIN_VALID_UNIX_TIMESTAMP + 100,
        expires_at,
        kind: "announcement".to_string(),
        delivery: DeliveryOptions {
            inbox: true,
            push: false,
            home_banner: false,
            persist_across_reboot: false,
            priority: Priority::Normal,
        },
        target: serde_json::json!({}),
        content: MessageContent {
            title: format!("Title {id}"),
            body: "Body".to_string(),
            action_url: None,
            action_label: None,
            i18n: BTreeMap::new(),
        },
        data: serde_json::json!({}),
    }
}

#[test]
fn verifies_cross_language_golden_vectors() {
    let raw = include_str!("testdata/ed25519_v1.json");
    let file: VectorFile = serde_json::from_str(raw).expect("parse golden vectors");

    let mut store = TrustStore::new();
    for (kid, pub_b64) in &file.public_keys {
        store.insert_b64(kid, pub_b64).expect("insert pubkey");
    }
    for kid in &file.revoked_kids {
        store.revoke(kid);
    }

    for vec in &file.vectors {
        let res = verify_envelope(
            &vec.envelope,
            &vec.expected_topic,
            file.now_unix,
            &store,
            true,
        );
        match vec.expected_result.as_str() {
            "ok" => assert!(res.is_ok(), "vector '{}' failed: {:?}", vec.name, res),
            "invalid_signature" => assert_eq!(res, Err(ProtocolError::InvalidSignature)),
            "topic_mismatch" => {
                assert!(matches!(res, Err(ProtocolError::TopicMismatch { .. })))
            }
            "expired" => assert!(matches!(res, Err(ProtocolError::Expired { .. }))),
            "revoked_key" => assert!(matches!(res, Err(ProtocolError::RevokedKey(_)))),
            other => panic!("unexpected vector expected_result: {other}"),
        }
    }
}

#[test]
fn derives_machine_topics_and_validates_subjects() {
    assert_eq!(
        normalize_segment("1.5.0-rc.1").ok(),
        Some("1-5-0-rc-1".into())
    );
    assert!(validate_topic("machines.broadcast").is_ok());
    assert!(validate_topic("machines.*").is_err());
    assert!(validate_topic("machines.>").is_err());

    let topics = derive_machine_topics(&MachineTopicInput {
        image_build_channel: Some("Beta".to_string()),
        image_version: Some("1.5.0-rc.1".to_string()),
        software_version: Some("2026.12.1".to_string()),
        firmware: Some("esp32-v3.2".to_string()),
        batch_number: Some("B-04".to_string()),
        main_voltage: Some(110),
        apps: vec![("dial".to_string(), "2.0.0".to_string())],
    });
    assert_eq!(
        topics,
        vec![
            "machines.app.dial.2-0-0",
            "machines.batch.b-04",
            "machines.broadcast",
            "machines.channel.beta",
            "machines.firmware.esp32-v3-2",
            "machines.image.1-5-0-rc-1",
            "machines.software.2026-12-1",
            "machines.voltage.110",
        ]
    );
}

#[test]
fn state_persists_prunes_and_tracks_new_topics() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("broker-state.json");

    {
        let mut st = BrokerState::open(&path).expect("open");
        assert_eq!(
            st.newly_added_topics(&["machines.broadcast".into(), "machines.channel.beta".into()]),
            vec![
                "machines.broadcast".to_string(),
                "machines.channel.beta".to_string()
            ]
        );
        st.mark_topics_known(&["machines.broadcast".into()]);
        st.record_seen("old", 100, 1, 100, true);
        st.record_seen("fresh", 10_000, 2, 5_000, true);
        st.save().expect("save");
    }

    let reopened = BrokerState::open(&path).expect("reopen");
    assert_eq!(reopened.last_seq(), 2);
    assert!(!reopened.is_seen("old"));
    assert!(reopened.is_seen("fresh"));
    assert_eq!(
        reopened.newly_added_topics(&["machines.broadcast".into(), "machines.channel.beta".into()]),
        vec!["machines.channel.beta".to_string()]
    );
}

#[test]
fn ntp_clock_guard_defers_expiry_before_sync() {
    assert!(!is_clock_plausible(0));
    assert!(!is_clock_plausible(MIN_VALID_UNIX_TIMESTAMP - 1));
    assert!(is_clock_plausible(MIN_VALID_UNIX_TIMESTAMP));
}

#[test]
fn sse_frame_parser_handles_keepalive_and_messages() {
    assert_eq!(parse_sse_frame(": keepalive").expect("keepalive"), None);

    let msg = sample_msg(
        "id-sse",
        "machines.broadcast",
        MIN_VALID_UNIX_TIMESTAMP + 5000,
    );
    let (env, _) = sign_test_message([9u8; 32], "k1", &msg);
    let stored = StoredMessage {
        seq: 7,
        topic: "machines.broadcast".to_string(),
        envelope: env,
    };
    let json = serde_json::to_string(&stored).expect("json");
    let block = format!("id: 7\nevent: message\ndata: {json}");
    let parsed = parse_sse_frame(&block).expect("parse").expect("some");
    assert_eq!(parsed.seq, 7);
    assert_eq!(parsed.topic, "machines.broadcast");
}

#[derive(Default)]
struct RecordingHandler {
    received: Mutex<Vec<(u64, String)>>,
}

impl MessageHandler for RecordingHandler {
    fn on_message(&self, seq: u64, msg: &Message) {
        self.received
            .lock()
            .expect("lock")
            .push((seq, msg.id.clone()));
    }
}

#[tokio::test]
async fn mock_edge_gateway_catchup_dedup_and_sse_integration() {
    #[derive(Clone)]
    struct GatewayState {
        records: Vec<StoredMessage>,
    }

    #[derive(Deserialize)]
    struct MsgQuery {
        topics: String,
        after_seq: u64,
        limit: usize,
    }

    #[derive(Deserialize)]
    struct StreamQuery {
        after_seq: u64,
    }

    async fn messages_handler(
        State(st): State<GatewayState>,
        Query(q): Query<MsgQuery>,
    ) -> impl IntoResponse {
        let wanted: Vec<&str> = q.topics.split(',').collect();
        let mut matched: Vec<StoredMessage> = st
            .records
            .iter()
            .filter(|r| r.seq > q.after_seq && wanted.contains(&r.topic.as_str()))
            .cloned()
            .collect();
        let has_more = matched.len() > q.limit;
        matched.truncate(q.limit);
        let max_seq = st.records.iter().map(|r| r.seq).max().unwrap_or(0);
        let last_seq = if has_more {
            matched.last().map_or(q.after_seq, |m| m.seq)
        } else {
            max_seq.max(q.after_seq)
        };
        let body = serde_json::to_string(&FetchPage {
            last_seq,
            has_more,
            messages: matched,
        })
        .expect("json");
        ([(header::CONTENT_TYPE, "application/json")], body)
    }

    async fn stream_handler(
        State(st): State<GatewayState>,
        Query(q): Query<StreamQuery>,
    ) -> impl IntoResponse {
        let mut body = String::from(": keepalive\n\n");
        for item in st.records.iter().filter(|r| r.seq > q.after_seq) {
            let data = serde_json::to_string(item).expect("json");
            body.push_str(&format!(
                "id: {}\nevent: message\ndata: {data}\n\n",
                item.seq
            ));
        }
        ([(header::CONTENT_TYPE, "text/event-stream")], body)
    }

    let now = chrono::Utc::now().timestamp();
    let m1 = sample_msg("msg-1", "machines.broadcast", now + 3600);
    let m2 = sample_msg("msg-2", "machines.channel.beta", now + 3600);
    let m3 = sample_msg("msg-3", "machines.broadcast", now + 3600);
    let m_bad = sample_msg("msg-bad", "machines.broadcast", now + 3600);

    let (e1, pk_b64) = sign_test_message([4u8; 32], "k1", &m1);
    let (e2, _) = sign_test_message([4u8; 32], "k1", &m2);
    let (e3, _) = sign_test_message([4u8; 32], "k1", &m3);
    // Signed with an untrusted key
    let (e_bad, _) = sign_test_message([99u8; 32], "unknown", &m_bad);

    let records = vec![
        StoredMessage {
            seq: 1,
            topic: "machines.broadcast".to_string(),
            envelope: e1,
        },
        StoredMessage {
            seq: 2,
            topic: "machines.broadcast".to_string(),
            envelope: e_bad,
        },
        StoredMessage {
            seq: 3,
            topic: "machines.channel.beta".to_string(),
            envelope: e2,
        },
        StoredMessage {
            seq: 4,
            topic: "machines.broadcast".to_string(),
            envelope: e3,
        },
    ];

    let app_router = Router::new()
        .route("/v1/messages", get(messages_handler))
        .route("/v1/stream", get(stream_handler))
        .with_state(GatewayState {
            records: records[..3].to_vec(),
        });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app_router).await;
    });

    let dir = tempdir().expect("tempdir");
    let mut store = TrustStore::new();
    store.insert_b64("k1", &pk_b64).expect("pubkey");

    let handler = Arc::new(RecordingHandler::default());
    let svc = NotificationBrokerService::with_handler(
        NotificationBrokerConfig {
            base_url: Some(format!("http://{addr}")),
            trust_store: store.clone(),
            state_path: dir.path().join("state.json"),
        },
        handler.clone(),
    );

    let topics = vec![
        "machines.broadcast".to_string(),
        "machines.channel.beta".to_string(),
    ];
    svc.sync_once(&topics, now).await.expect("sync_once");
    assert_eq!(svc.last_seq().await, 3);
    // Syncing again deduplicates msg-1 and msg-2
    svc.sync_once(&topics, now).await.expect("sync_once 2");

    // Stream delivers msg-3 (seq 4) over SSE
    let sse_router = Router::new()
        .route("/v1/stream", get(stream_handler))
        .with_state(GatewayState { records });
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 2");
    let addr2 = listener2.local_addr().expect("addr 2");
    tokio::spawn(async move {
        let _ = axum::serve(listener2, sse_router).await;
    });

    let svc2 = NotificationBrokerService::with_handler(
        NotificationBrokerConfig {
            base_url: Some(format!("http://{addr2}")),
            trust_store: store,
            state_path: dir.path().join("state.json"),
        },
        handler.clone(),
    );
    svc2.run_stream_once(&topics).await.expect("stream");
    assert_eq!(svc2.last_seq().await, 4);

    let got = handler.received.lock().expect("lock").clone();
    assert_eq!(
        got,
        vec![
            (1, "msg-1".to_string()),
            (3, "msg-2".to_string()),
            (4, "msg-3".to_string()),
        ]
    );
}

#[tokio::test]
#[ignore = "requires LIVE_BROKER_URL"]
async fn live_edge_gateway_key_rotation_drill() {
    let base_url = std::env::var("LIVE_BROKER_URL").expect("LIVE_BROKER_URL");
    let k1_pub = std::env::var("LIVE_K1_PUB").expect("LIVE_K1_PUB");
    let k2_pub = std::env::var("LIVE_K2_PUB").expect("LIVE_K2_PUB");
    let now = chrono::Utc::now().timestamp();
    let topics = vec!["machines.broadcast".to_string()];

    // 1. Pre-rotation client (only trusts drill-k1): accepts k1 + dual-signed (k1+k2), rejects k2-only.
    let dir1 = tempdir().expect("dir1");
    let mut store1 = TrustStore::new();
    store1.insert_b64("drill-k1", &k1_pub).expect("k1");
    let handler1 = Arc::new(RecordingHandler::default());
    let svc1 = NotificationBrokerService::with_handler(
        NotificationBrokerConfig {
            base_url: Some(base_url.clone()),
            trust_store: store1,
            state_path: dir1.path().join("state1.json"),
        },
        handler1.clone(),
    );
    svc1.sync_once(&topics, now).await.expect("sync1");
    let got1 = handler1.received.lock().expect("lock1").clone();
    assert_eq!(
        got1.len(),
        2,
        "expected k1 and dual-signed messages: {got1:?}"
    );

    // 2. Rotated client (trusts drill-k2, revokes drill-k1): accepts dual-signed + k2-only, rejects k1-only.
    let dir2 = tempdir().expect("dir2");
    let mut store2 = TrustStore::new();
    store2.insert_b64("drill-k1", &k1_pub).expect("k1");
    store2.insert_b64("drill-k2", &k2_pub).expect("k2");
    store2.revoke("drill-k1");
    let handler2 = Arc::new(RecordingHandler::default());
    let svc2 = NotificationBrokerService::with_handler(
        NotificationBrokerConfig {
            base_url: Some(base_url),
            trust_store: store2,
            state_path: dir2.path().join("state2.json"),
        },
        handler2.clone(),
    );
    svc2.sync_once(&topics, now).await.expect("sync2");
    let got2 = handler2.received.lock().expect("lock2").clone();
    assert_eq!(
        got2.len(),
        2,
        "expected dual-signed and k2-only messages: {got2:?}"
    );
}

#[test]
fn dial_handler_queues_while_busy_flushes_on_idle_and_retracts() {
    let dir = tempdir().expect("tempdir");
    let config = Arc::new(crate::config::ConfigStore::open(
        dir.path().join("config.yml"),
        crate::config::defaults(),
    ));
    let sio = Arc::new(crate::sio::Sio::default());
    let sounds = Arc::new(crate::sounds::SoundPlayer::new(
        config.clone(),
        Arc::new(crate::host::Host::default()),
        dir.path().join("s"),
        dir.path().join("u"),
        true,
    ));
    let notifications = crate::notifications::NotificationManager::new(sio, config, sounds);
    let svc = NotificationBrokerService::with_handler(
        NotificationBrokerConfig {
            base_url: None,
            trust_store: TrustStore::new(),
            state_path: dir.path().join("state.json"),
        },
        Arc::new(super::LoggingMessageHandler),
    );
    let now = MIN_VALID_UNIX_TIMESTAMP + 5_000;

    // 1. Normal priority does not show on Dial
    let normal_msg = sample_msg("normal-1", "machines.broadcast", now + 3600);
    svc.handle_dial_message(true, &notifications, 1, &normal_msg, now);
    assert!(notifications.unacknowledged().is_empty());
    assert_eq!(svc.pending_dial_count(), 0);

    // 2. High priority while busy queues until idle (even for unknown kinds -> fallback)
    let mut busy_high = sample_msg("busy-high-1", "machines.broadcast", now + 3600);
    busy_high.kind = "future_unknown_kind".to_string();
    busy_high.delivery.priority = Priority::High;
    busy_high.content.action_url = Some("https://meticuloushome.com/alert".to_string());
    svc.handle_dial_message(false, &notifications, 2, &busy_high, now);
    assert!(notifications.unacknowledged().is_empty());
    assert_eq!(svc.pending_dial_count(), 1);

    // Expired pending message is dropped when idle arrives
    let mut exp_high = sample_msg("exp-high-1", "machines.broadcast", now + 10);
    exp_high.delivery.priority = Priority::High;
    svc.handle_dial_message(false, &notifications, 3, &exp_high, now);
    assert_eq!(svc.pending_dial_count(), 2);

    // Retract removes queued pending message before flush
    let mut queued_retract_target = sample_msg("retract-queued", "machines.broadcast", now + 3600);
    queued_retract_target.delivery.priority = Priority::High;
    svc.handle_dial_message(false, &notifications, 4, &queued_retract_target, now);
    assert_eq!(svc.pending_dial_count(), 3);

    let mut retract_queued = sample_msg("ret-1", "machines.broadcast", now + 3600);
    retract_queued.kind = super::protocol::KIND_RETRACT.to_string();
    retract_queued.data = serde_json::json!({ "target_id": "retract-queued" });
    svc.handle_dial_message(false, &notifications, 5, &retract_queued, now);
    assert_eq!(svc.pending_dial_count(), 2);

    // Flush when idle at now + 20: busy-high-1 shows, exp-high-1 is dropped
    svc.flush_pending_dial(true, &notifications, now + 20);
    assert_eq!(svc.pending_dial_count(), 0);
    let active = notifications.unacknowledged();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, "busy-high-1");
    assert_eq!(active[0].responses, vec!["Ok".to_string()]);
    assert!(active[0].message.contains("Title busy-high-1"));
    assert!(
        active[0]
            .message
            .contains("https://meticuloushome.com/alert")
    );

    // 3. Active Dial alert with warning image + retract clears active notification
    let mut active_alert = sample_msg("active-alert-1", "machines.broadcast", now + 3600);
    active_alert.kind = super::protocol::KIND_ALERT.to_string();
    active_alert.delivery.priority = Priority::High;
    svc.handle_dial_message(true, &notifications, 6, &active_alert, now + 25);
    assert_eq!(notifications.unacknowledged().len(), 2);
    let alert_notif = notifications
        .unacknowledged()
        .into_iter()
        .find(|n| n.id == "active-alert-1")
        .expect("active alert");
    assert!(alert_notif.image.is_some());

    let mut retract_active = sample_msg("ret-2", "machines.broadcast", now + 3600);
    retract_active.kind = super::protocol::KIND_RETRACT.to_string();
    retract_active.data = serde_json::json!({ "target_id": "active-alert-1" });
    svc.handle_dial_message(true, &notifications, 7, &retract_active, now + 30);
    assert_eq!(notifications.unacknowledged().len(), 1);
    assert_eq!(notifications.is_acknowledged("active-alert-1"), Some(true));

    // 4. User acknowledges remaining Dial notification with "Ok"
    assert!(notifications.acknowledge("busy-high-1", Some("Ok".to_string())));
    assert!(notifications.unacknowledged().is_empty());
}
