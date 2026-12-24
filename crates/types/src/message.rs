//! Messages, the blocks they are made of, and the blobs these refer to.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{CallId, DeviceId, JobId, MessageId, ProviderId};
use crate::tiers::Tier;

/// Unified BLAKE3 content-addressed blob reference.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobRef {
    /// 64-char hex BLAKE3 digest.
    pub blake3: String,
    /// Strictly blake3[0..8].
    pub rev_short: String,
    /// Original byte length.
    pub bytes: u64,
    /// MIME media type.
    pub media_type: String,
}

impl BlobRef {
    /// Compute a BLAKE3 BlobRef from raw bytes.
    pub fn from_bytes(bytes: &[u8], media_type: impl Into<String>) -> Self {
        Self::from_hash(blake3::hash(bytes), bytes.len() as u64, media_type)
    }

    /// The reference for content that was hashed while it was written, without a copy of it in memory.
    pub fn from_hash(hash: blake3::Hash, bytes: u64, media_type: impl Into<String>) -> Self {
        let blake3 = hash.to_hex().to_string();
        let rev_short = blake3[..8].to_owned();
        Self { blake3, rev_short, bytes, media_type: media_type.into() }
    }
}

/// Extracted inline <note> record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteTag {
    /// "decision" | "progress" | "constraint" | "reasoning"
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// "todo" | "active" | "done" | "blocked" | "revoked"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_status: Option<String>,
    pub content: String,
}

/// Verbatim source slice prefetched before turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchedSlice {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub rev_short: String,
    pub verbatim_lines: String,
    pub reason: String,
}

/// Conversation message role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Structured message content block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        call_id: CallId,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    ToolResult {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::ToolImage>,
        call_id: CallId,
        content: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_ref: Option<BlobRef>,
    },
    Image {
        blob: BlobRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
    PrefetchedContext {
        slices: Vec<PrefetchedSlice>,
    },
    SystemSquash {
        summary: String,
        squashed_through_seq: u64,
    },
    HarnessNote {
        source: String,
        text: String,
    },
}

/// Format a Harness runtime note block for model consumption without mixing into tool outputs.
pub fn format_harness_note(source: &str, text: &str) -> String {
    format!("<harness_note source=\"{source}\">\n{text}\n</harness_note>")
}

/// Message provenance metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provenance {
    User { device_id: DeviceId },
    Model { provider_id: ProviderId, model_id: String, tier: Tier },
    CoreSynthetic,
    Subagent { job_id: JobId },
}

/// Opaque backend-native item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeItem {
    pub backend: String,
    pub kind: String,
    pub payload: Value,
}

/// Full persistent message record (SPEC 3.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub seq: u64,
    pub role: Role,
    pub blocks: Vec<Block>,
    pub extracted_notes: Vec<NoteTag>,
    pub skeletal_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_bytes_ref: Option<BlobRef>,
    pub source: Provenance,
    pub is_pinned: bool,
    pub complete: bool,
    pub native_items: Vec<NativeItem>,
}

impl Message {
    /// Tool results and synthetic additions to a request do not start a user turn.
    pub fn is_real_user_input(&self) -> bool {
        self.role == Role::User
            && matches!(self.source, Provenance::User { .. })
            && self.blocks.iter().any(|block| !matches!(block, Block::ToolResult { .. } | Block::HarnessNote { .. }))
    }

    /// A step injection is a real user message, but not a new cache/turn anchor.
    pub fn starts_user_turn(&self) -> bool {
        self.is_real_user_input()
            && !self.native_items.iter().any(|item| item.backend == "harness" && item.kind == "step_input")
    }

    /// Start of the active user turn; preserve all thinking if no user input is visible.
    pub fn active_user_turn_start(messages: &[Self]) -> usize {
        messages.iter().rposition(Self::starts_user_turn).unwrap_or(0)
    }
}
