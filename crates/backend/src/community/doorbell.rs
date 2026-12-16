//! Awake-only real-time WebSocket doorbell for instant Community profile push.
//!
//! Architectural invariant:
//! - Connects ONLY when `COMMUNITY_WAKE_WS_URL` is configured AND the machine
//!   is connected, unpaused, and awake.
//! - On any wake frame, nudges `CommunityService::request_sync_now()` so the
//!   durable delivery queue drains in < 1 second regardless of the idle poll
//!   interval.
//! - Closes cleanly with a WebSocket Close frame as soon as the machine enters
//!   sleep, pauses uploads, or disconnects (zero frames while sleeping).
//! - Reconnects automatically on wake and triggers a catch-up sync.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::app::App;

const INITIAL_BACKOFF_MS: u64 = 250;
const MAX_BACKOFF_MS: u64 = 30_000;
const HEALTHY_CONNECTION_SECS: u64 = 10;
const PING_INTERVAL: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(75);

fn redact_ws_url(raw: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(raw) else {
        return redactor::REDACTED.to_string();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username(redactor::REDACTED);
        let _ = parsed.set_password(None);
    }
    if parsed.query().is_some() {
        parsed.set_query(Some(redactor::REDACTED));
    }
    parsed.to_string()
}

pub async fn run_doorbell(app: Arc<App>) {
    if !app.community.has_wake_ws_url() {
        return;
    }

    let state_changed = app.community.doorbell_notify();
    let mut backoff_ms = INITIAL_BACKOFF_MS;

    loop {
        let Some((ws_url, token, auth_id)) = app.community.doorbell_credentials(&app).await else {
            if app.community.should_doorbell_stay_open(&app) {
                // Transient token fetch failure at boot/network glitch: retry with backoff
                // instead of parking forever until pause/enroll/reset.
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    () = state_changed.notified() => {}
                }
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            } else {
                backoff_ms = INITIAL_BACKOFF_MS;
                state_changed.notified().await;
            }
            continue;
        };

        let safe_url = redact_ws_url(&ws_url);
        let mut req = match ws_url.as_str().into_client_request() {
            Ok(req) => req,
            Err(err) => {
                tracing::warn!("Invalid COMMUNITY_WAKE_WS_URL '{safe_url}': {err}");
                state_changed.notified().await;
                continue;
            }
        };
        if let Ok(val) = HeaderValue::from_str(&format!("Bearer {token}")) {
            req.headers_mut().insert("Authorization", val);
        }
        if let Ok(val) = HeaderValue::from_str(&auth_id.to_string()) {
            req.headers_mut()
                .insert("X-Meticulous-Authorization-Id", val);
        }

        let connect_result = tokio::select! {
            res = connect_async(req) => Some(res),
            () = async {
                loop {
                    state_changed.notified().await;
                    if !app.community.should_doorbell_stay_open(&app) {
                        break;
                    }
                }
            } => None,
        };

        let Some(res) = connect_result else {
            continue;
        };

        let (mut ws, _) = match res {
            Ok(pair) => {
                tracing::info!("Community wake doorbell connected to {safe_url}");
                pair
            }
            Err(err) => {
                tracing::debug!("Community wake doorbell connect failed: {err}");
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    () = state_changed.notified() => {}
                }
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
                continue;
            }
        };

        let connected_at = Instant::now();
        let mut last_rx = Instant::now();
        let mut ping_tick = tokio::time::interval(PING_INTERVAL);
        ping_tick.tick().await;

        loop {
            let idle_remaining = READ_TIMEOUT.saturating_sub(last_rx.elapsed());
            tokio::select! {
                () = state_changed.notified() => {
                    if !app.community.should_doorbell_stay_open(&app) {
                        tracing::info!("Community wake doorbell closing (sleep/pause/disconnect)");
                        let _ = ws.send(Message::Close(None)).await;
                        let _ = ws.close(None).await;
                        break;
                    }
                }
                _ = ping_tick.tick() => {
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                () = tokio::time::sleep(idle_remaining) => {
                    tracing::debug!("Community wake doorbell read timeout; reconnecting");
                    let _ = ws.close(None).await;
                    break;
                }
                frame = ws.next() => {
                    last_rx = Instant::now();
                    match frame {
                        Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                            tracing::debug!("Community wake doorbell received wake frame");
                            app.community.request_sync_now();
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if ws.send(Message::Pong(data)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                            break;
                        }
                        Some(Ok(Message::Frame(_))) => {}
                    }
                }
            }
        }

        if connected_at.elapsed() >= Duration::from_secs(HEALTHY_CONNECTION_SECS) {
            backoff_ms = INITIAL_BACKOFF_MS;
        }

        if app.community.should_doorbell_stay_open(&app) {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                () = state_changed.notified() => {}
            }
            backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1. **Customer/Dial regression prevented:** doorbell logs must never
    ///    print query tokens or credentials embedded in `COMMUNITY_WAKE_WS_URL`.
    /// 2. **Expected-value source:** `redact_ws_url` and `redactor::REDACTED`.
    /// 3. **Bug caught:** leaking `?apikey=`/`?token=` or userinfo at info/warn.
    #[test]
    fn redact_ws_url_strips_query_userinfo_and_invalid_urls() {
        let with_query = redact_ws_url("wss://community.example/ws?token=supersecret");
        assert!(!with_query.contains("supersecret"));
        assert!(with_query.starts_with("wss://community.example/ws?"));

        let with_creds = redact_ws_url("wss://user:pass@community.example/ws");
        assert!(!with_creds.contains("user"));
        assert!(!with_creds.contains("pass"));

        assert_eq!(
            redact_ws_url("wss://community.example/ws"),
            "wss://community.example/ws"
        );
        assert_eq!(redact_ws_url("not a url"), redactor::REDACTED);
    }
}
