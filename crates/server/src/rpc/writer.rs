//! The sending half of a WebSocket: frame limits, compression, timeouts, and the reason it is closed for.

use super::{response, CLOSE_PROTOCOL, CLOSE_RESET, CLOSE_UNAUTHENTICATED};
use crate::{
    auth::{self, Device},
    Error,
};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{stream::SplitSink, SinkExt};
use harness_types::rpc::MAX_WS_FRAME_BYTES;
use serde_json::Value;
use std::time::Duration;

// A short frame deadline mistakes sustained backpressure for a dead connection.
// Bound each send (axum does not expose partial write progress), while keeping a
// terminal Close best-effort and letting revocation interrupt an ordinary send.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const GZIP_THRESHOLD_BYTES: usize = 2048;

#[derive(Debug)]
pub(super) enum CloseReason {
    SendTimeout,
    SendError,
    InitTimeout,
    SubscriptionPollError {
        error: Error,
        through: u64,
    },
    Unauthenticated,
    /// The device could not be looked up; that says nothing about whether it is still paired.
    AuthLookupFailed,
    Protocol,
}

impl CloseReason {
    fn wire_code(&self) -> u16 {
        match self {
            Self::Unauthenticated => CLOSE_UNAUTHENTICATED,
            Self::InitTimeout | Self::Protocol => CLOSE_PROTOCOL,
            _ => CLOSE_RESET,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::SendTimeout => "send timeout",
            Self::SendError => "send error",
            Self::InitTimeout => "init timeout",
            Self::SubscriptionPollError { .. } => "subscription poll error",
            Self::Unauthenticated => "unauthenticated",
            Self::AuthLookupFailed => "device lookup failed",
            Self::Protocol => "protocol",
        }
    }
}

pub(super) struct Connection<'a> {
    pub(super) socket: SplitSink<WebSocket, Message>,
    pub(super) device: &'a Device,
    pub(super) revoked: tokio::sync::watch::Receiver<bool>,
    // Successfully flushed payload bytes; excludes framing and partial failed sends.
    pub(super) sent_bytes: u64,
    pub(super) gzip: bool,
}

impl Connection<'_> {
    pub(super) fn is_revoked(&self) -> bool {
        *self.revoked.borrow() || self.device.expires_at_ms.is_some_and(|e| auth::now_ms() >= e)
    }

    pub(super) async fn send_reply(&mut self, reply: Value) -> Result<bool, CloseReason> {
        let text = reply.to_string();
        if text.len() > MAX_WS_FRAME_BYTES {
            let error = response(reply["id"].clone(), Err(Error::rpc(-32020, "RESULT_TOO_LARGE")));
            self.send(error).await?;
            return Ok(false);
        }
        self.send_text(text).await?;
        Ok(true)
    }

    pub(super) async fn send(&mut self, value: Value) -> Result<(), CloseReason> {
        self.send_text(value.to_string()).await
    }

    async fn send_text(&mut self, text: String) -> Result<(), CloseReason> {
        if text.len() > MAX_WS_FRAME_BYTES {
            return Err(CloseReason::Protocol);
        }
        if self.gzip && text.len() >= GZIP_THRESHOLD_BYTES {
            // Offload synchronous gzip compression (frames up to 4 MiB) off Tokio async workers.
            let raw_len = text.len();
            let raw_bytes = text.into_bytes();
            let (raw_bytes, compressed) = tokio::task::spawn_blocking(move || {
                let packed = gzip_payload(&raw_bytes);
                (raw_bytes, packed)
            })
            .await
            .map_err(|_| CloseReason::SendError)?;
            if let Some(compressed) = compressed {
                if compressed.len() < raw_len {
                    return self.send_frame(Message::Binary(compressed.into())).await;
                }
            }
            let text = String::from_utf8(raw_bytes).map_err(|_| CloseReason::Protocol)?;
            return self.send_frame(Message::Text(text.into())).await;
        }
        self.send_frame(Message::Text(text.into())).await
    }

    async fn send_frame(&mut self, message: Message) -> Result<(), CloseReason> {
        if self.is_revoked() {
            return Err(CloseReason::Unauthenticated);
        }
        let bytes = match &message {
            Message::Text(text) => text.len(),
            Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
            Message::Close(_) => 0,
        } as u64;
        let expires = self.device.expires_at_ms;
        let delay =
            expires.map(|e| Duration::from_millis(e.saturating_sub(auth::now_ms()).max(0) as u64)).unwrap_or_default();
        tokio::select! {biased;
            _ = self.revoked.changed() => Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep(delay), if expires.is_some() => Err(CloseReason::Unauthenticated),
            result = tokio::time::timeout(SEND_TIMEOUT, self.socket.send(message)) => match result {
                Ok(Ok(())) => { self.sent_bytes += bytes; Ok(()) }
                Ok(Err(_)) => Err(CloseReason::SendError),
                Err(_) => Err(CloseReason::SendTimeout),
            }
        }
    }

    pub(super) async fn close(&mut self, reason: CloseReason, frames_received: u64) {
        if let CloseReason::SubscriptionPollError { error, through } = &reason {
            eprintln!(
                "WebSocket subscription poll failed: device_id={:?} through={through} code={} error={}",
                self.device.id, error.code, error.message,
            );
        }
        let reason = if self.is_revoked() { CloseReason::Unauthenticated } else { reason };
        if matches!(reason, CloseReason::InitTimeout) {
            eprintln!("WebSocket init timeout: device_id={:?} frames_received={frames_received}", self.device.id);
        }
        eprintln!(
            "WebSocket close: reason={} device_id={:?} sent_bytes={}",
            reason.label(),
            self.device.id,
            self.sent_bytes
        );
        let _ = tokio::time::timeout(
            CLOSE_TIMEOUT,
            self.socket.send(Message::Close(Some(CloseFrame {
                code: reason.wire_code(),
                reason: "connection closed".into(),
            }))),
        )
        .await;
    }
}

fn gzip_payload(input: &[u8]) -> Option<Vec<u8>> {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::with_capacity(input.len() / 3), Compression::default());
    encoder.write_all(input).ok()?;
    encoder.finish().ok()
}
