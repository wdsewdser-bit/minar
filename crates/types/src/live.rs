//! What a client sees while a turn runs, before it is stored.

use serde::{Deserialize, Serialize};

/// RPC initialize feature for revision-based live block updates.
pub const LIVE_BLOCK_DELTA_V1: &str = "live_block_delta_v1";

/// Live projection carried by RPC stream.snapshot and subscription.snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveBlock {
    pub session_id: String,
    pub message_id: String,
    pub rev: String,
    pub text: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

/// RPC stream.delta params for live_block_delta_v1, distinct from the
/// original channel-based EphemeralNotification::StreamDelta envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveBlockDelta {
    pub session_id: String,
    pub message_id: String,
    pub base_rev: String,
    pub rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<LiveFieldChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<LiveFieldChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveFieldChange {
    Append(String),
    Replace(String),
}

impl LiveFieldChange {
    fn apply(self, field: &mut String) {
        match self {
            Self::Append(suffix) => field.push_str(&suffix),
            Self::Replace(value) => *field = value,
        }
    }
}

fn advances_rev(base: &str, next: &str) -> bool {
    matches!((base.parse::<u64>(), next.parse::<u64>()), (Ok(a), Ok(b)) if a < b)
}

impl LiveBlock {
    /// Do not guess when the baseline is missing or a delta is duplicated.
    pub fn apply_delta(&mut self, delta: LiveBlockDelta) -> bool {
        if self.session_id != delta.session_id
            || self.message_id != delta.message_id
            || self.rev != delta.base_rev
            || !advances_rev(&self.rev, &delta.rev)
        {
            return false;
        }
        if let Some(change) = delta.text {
            change.apply(&mut self.text);
        }
        if let Some(change) = delta.reasoning {
            change.apply(&mut self.reasoning);
        }
        if let Some(tokens) = delta.thinking_tokens {
            self.thinking_tokens = (tokens > 0).then_some(tokens);
        }
        if let Some(at) = delta.updated_at_ms {
            self.updated_at_ms = (at > 0).then_some(at);
        }
        self.rev = delta.rev;
        true
    }
}

/// Notifications that are sent once and never stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
#[non_exhaustive]
pub enum EphemeralNotification {
    #[serde(rename = "server.warning")]
    ServerWarning { code: String, message: String },
}
