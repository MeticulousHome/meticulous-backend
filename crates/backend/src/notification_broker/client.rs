use std::time::Duration;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::notification_broker::protocol::SignedEnvelope;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub seq: u64,
    pub topic: String,
    pub envelope: SignedEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchPage {
    pub last_seq: u64,
    pub has_more: bool,
    pub messages: Vec<StoredMessage>,
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("HTTP request failed: {0}")]
    Http(String),

    #[error("unexpected HTTP status {0}")]
    Status(u16),

    #[error("invalid gateway response: {0}")]
    Decode(String),
}

pub async fn fetch_messages(
    client: &reqwest::Client,
    base_url: &str,
    topics: &[String],
    after_seq: u64,
    limit: usize,
) -> Result<FetchPage, ClientError> {
    let base = base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/v1/messages"))
        .map_err(|e| ClientError::Http(e.to_string()))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("topics", &topics.join(","));
        q.append_pair("after_seq", &after_seq.to_string());
        q.append_pair("limit", &limit.to_string());
    }

    let resp = client
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(ClientError::Status(status.as_u16()));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;
    serde_json::from_slice::<FetchPage>(&bytes).map_err(|e| ClientError::Decode(e.to_string()))
}

/// Parses one raw SSE event block (delimited by `\n\n` or `\r\n\r\n`).
/// Returns `Ok(None)` for keepalive comments or non-message frames.
pub fn parse_sse_frame(raw_block: &str) -> Result<Option<StoredMessage>, ClientError> {
    let mut event_name: Option<&str> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for line in raw_block.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        }
    }

    if data_lines.is_empty() {
        return Ok(None);
    }
    if let Some(ev) = event_name
        && ev != "message"
    {
        return Ok(None);
    }

    let joined = data_lines.join("\n");
    let msg: StoredMessage =
        serde_json::from_str(&joined).map_err(|e| ClientError::Decode(e.to_string()))?;
    Ok(Some(msg))
}

/// Connects to `GET /v1/stream` and invokes `on_message` for each received [`StoredMessage`].
/// Returns when the stream closes or errors so the caller can reconnect with backoff.
pub async fn stream_sse<F>(
    client: &reqwest::Client,
    base_url: &str,
    topics: &[String],
    after_seq: u64,
    mut on_message: F,
) -> Result<(), ClientError>
where
    F: FnMut(StoredMessage),
{
    let base = base_url.trim_end_matches('/');
    let mut url = reqwest::Url::parse(&format!("{base}/v1/stream"))
        .map_err(|e| ClientError::Http(e.to_string()))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("topics", &topics.join(","));
        q.append_pair("after_seq", &after_seq.to_string());
    }

    let resp = client
        .get(url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(ClientError::Status(status.as_u16()));
    }

    let mut bytes_stream = resp.bytes_stream();
    let mut buf = String::new();

    while let Some(chunk) = bytes_stream.next().await {
        let bytes = chunk.map_err(|e| ClientError::Http(e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        buf.push_str(&text.replace("\r\n", "\n"));

        while let Some(idx) = buf.find("\n\n") {
            let block = buf[..idx].to_string();
            buf.drain(..idx + 2);
            match parse_sse_frame(&block) {
                Ok(Some(stored)) => on_message(stored),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!("ignoring malformed SSE frame: {err}");
                }
            }
        }
    }

    Ok(())
}
