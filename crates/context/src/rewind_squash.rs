//! Rewind-Squash: replaces the messages of a finished micro-transaction by one summary.

use harness_types::backend::{BackendCommand, RequestCapabilities, SquashStrategy};
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::features::HarnessFeatures;
use harness_types::ids::{CheckpointId, MessageId};
use harness_types::message::{Block, Message, NoteTag, Provenance, Role};
use serde::{Deserialize, Serialize};

use self::pairing::{keep_tool_partners, pairing_safe_cut};
use self::summary::format_system_squash_summary;
use crate::normalize_message;
use crate::note_parser::strip_thinking_from_message;
use crate::note_text::open_work_first;
use crate::skeletal_tower::fold_expired_images;

pub use self::gate::{
    should_mark_tx_start, squash_veto, PreflightGateStatus, SquashVeto, DEFAULT_TX_START_THRESHOLD_TOKENS,
};
pub use self::summary::{SQUASH_EXCERPT_SIDE_CHARS, SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS};

mod gate;
mod pairing;
mod summary;

/// One change of one file, as it is listed in the summary. The order of the fields is the order of the list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SquashedFileDiff {
    pub path: String,
    pub operation: String,
    pub pre_rev_short: String,
    pub post_rev_short: String,
    pub lines_added: u32,
    pub lines_removed: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unified_diff_excerpt: String,
}

/// Everything a squash is assembled from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RewindSquashInput {
    pub features: HarnessFeatures,
    pub capabilities: RequestCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    pub tx_start_through_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_native_ref: Option<String>,
    pub from_seq: u64,
    pub through_seq: u64,
    pub has_applied_file_writes: bool,
    pub explicit_squash_requested: bool,
    pub preflight_status: PreflightGateStatus,
    /// Optional caller-provided rationale or final prose, appended after tool rationales.
    #[serde(default)]
    pub rationales: Vec<String>,
    #[serde(default)]
    pub file_diffs: Vec<SquashedFileDiff>,
    #[serde(default)]
    pub window_messages: Vec<Message>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SquashOutcome {
    /// The feature is switched off.
    SkippedDisabled,
    /// No transaction is open, or its messages cannot be cut out.
    NoActiveTransaction,
    /// One of the rules of [`squash_veto`] applies.
    Rejected(RejectionError),
    /// The backend cannot rewind: only a handoff can shorten the window.
    DegradeToHandoffOnly { warning: String },
    Executed {
        command: BackendCommand,
        system_squash_block: Block,
        summary: String,
        rewound_messages: Vec<Message>,
        preflight_skipped_timeout: bool,
    },
}

/// The messages a squash replaces: those after `after` (`None`: from the start of the window) up to `through`.
struct SquashSpan {
    after: Option<u64>,
    through: u64,
}

impl SquashSpan {
    fn find(messages: &[Message], tx_start_through_seq: u64, through_seq: u64) -> Option<Self> {
        let through = pairing_safe_cut(messages, through_seq, u64::MAX).filter(|seq| *seq > 0)?;
        let after = pairing_safe_cut(messages, tx_start_through_seq.min(through), through);
        Some(Self { after, through })
    }

    fn starts_after(&self, message: &Message) -> bool {
        self.after.is_some_and(|after| message.seq <= after)
    }

    fn contains(&self, message: &Message) -> bool {
        !self.starts_after(message) && message.seq <= self.through
    }
}

/// Builds the window after a squash. Pure: the same input always gives the same bytes.
///
/// - Messages after `through_seq` stay as they are.
/// - No edge of the squashed part separates a tool call from its result; an edge that would moves to the front.
/// - Pinned messages, everything the user said and the last user message stay in the window.
/// - The notes of the squashed messages move into the summary.
pub fn assemble_rewind_squash(input: &RewindSquashInput) -> SquashOutcome {
    if !input.features.enable_rewind_squash {
        return SquashOutcome::SkippedDisabled;
    }
    let Some(checkpoint_id) = input.tx_start_checkpoint_id.clone() else {
        return SquashOutcome::NoActiveTransaction;
    };
    if let Some(error) = rejection(input) {
        return SquashOutcome::Rejected(error);
    }
    if let Some(warning) = missing_rewind(&input.capabilities) {
        return SquashOutcome::DegradeToHandoffOnly { warning: warning.to_string() };
    }

    let mut messages = input.window_messages.clone();
    messages.iter_mut().for_each(normalize_message);
    let Some(span) = SquashSpan::find(&messages, input.tx_start_through_seq, input.through_seq) else {
        return SquashOutcome::NoActiveTransaction;
    };
    let keep = messages_to_keep(&messages, &span);
    let notes = notes_of_squashed(&messages, &keep);
    let summary = format_system_squash_summary(input, span.through, &notes);
    let system_squash_block = Block::SystemSquash { summary: summary.clone(), squashed_through_seq: span.through };
    // A user message, not a system one: adapters lift system text to the top of the request, which would break
    // the cached prefix.
    let squash = Message {
        id: MessageId(format!("squash_{}_{}", input.from_seq, span.through)),
        seq: span.through,
        role: Role::User,
        blocks: vec![system_squash_block.clone()],
        extracted_notes: notes,
        skeletal_summary: summary.clone(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    };
    let backend_checkpoint_ref = match input.capabilities.squash_strategy {
        SquashStrategy::ResumeSessionAt => input.tx_start_native_ref.clone(),
        SquashStrategy::NativeArrayRewind | SquashStrategy::MicroWindowRebuild => None,
    };
    SquashOutcome::Executed {
        command: BackendCommand::RewindTo { checkpoint_id, backend_checkpoint_ref, system_squash: summary.clone() },
        system_squash_block,
        summary,
        rewound_messages: rebuild_window(input, messages, &keep, &span, squash),
        preflight_skipped_timeout: input.preflight_status == PreflightGateStatus::SkippedTimeout,
    }
}

fn rejection(input: &RewindSquashInput) -> Option<RejectionError> {
    let diagnostics = match &input.preflight_status {
        PreflightGateStatus::Failed { diagnostics } => Some(diagnostics),
        _ => None,
    };
    let veto = squash_veto(
        &input.features,
        input.has_applied_file_writes,
        input.explicit_squash_requested,
        diagnostics.is_some(),
    )?;
    Some(match veto {
        SquashVeto::ReadOnly => RejectionError::new(
            RejectionCode::ReadonlyTxNoAutoSquash,
            "no applied file writes since tx_start_checkpoint_id and squash_transaction is false; keeping hot cache intact",
        ),
        SquashVeto::PreflightFailed => RejectionError::new(
            RejectionCode::PreflightFailedNoSquash,
            "batch preflight reported syntax/type errors; disallowing Rewind-Squash so hot cache stays available",
        )
        .with_detail(serde_json::json!({ "diagnostics": diagnostics })),
    })
}

fn missing_rewind(capabilities: &RequestCapabilities) -> Option<&'static str> {
    if capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild {
        Some("agy-bridge does not support in-window Rewind-Squash; degrading to skeletal handoff compaction")
    } else if !capabilities.rewind_available {
        Some("backend rewind_available is false after self-check; degrading Rewind-Squash to handoff-only compaction")
    } else {
        None
    }
}

fn messages_to_keep(messages: &[Message], span: &SquashSpan) -> Vec<bool> {
    let mut keep: Vec<bool> =
        messages.iter().map(|m| !span.contains(m) || m.is_pinned || m.is_real_user_input()).collect();
    if let Some(last_user) = messages.iter().rposition(|m| span.contains(m) && m.role == Role::User) {
        keep[last_user] = true;
    }
    keep_tool_partners(messages, &mut keep);
    keep
}

/// The notes of the messages that go away: open work first, then by evidence number.
fn notes_of_squashed(messages: &[Message], keep: &[bool]) -> Vec<NoteTag> {
    let mut notes: Vec<NoteTag> = messages
        .iter()
        .zip(keep)
        .filter(|(_, keep)| !**keep)
        .flat_map(|(message, _)| message.extracted_notes.iter().cloned())
        .collect();
    let key = |n: &NoteTag| {
        (
            open_work_first(n.status.as_deref()),
            n.evidence_seq,
            n.kind.clone(),
            n.task_key.clone(),
            n.status.clone(),
            n.content.clone(),
        )
    };
    notes.sort_by_cached_key(key);
    notes.dedup();
    notes
}

/// Messages before the squashed part, the kept messages of that part, the summary, everything after it.
fn rebuild_window(
    input: &RewindSquashInput,
    messages: Vec<Message>,
    keep: &[bool],
    span: &SquashSpan,
    squash: Message,
) -> Vec<Message> {
    let strip_thinking = input.features.enable_rationale && input.capabilities.can_strip_thinking_in_window;
    let mut window = Vec::with_capacity(messages.len() + 1);
    let mut squash = Some(squash);
    for (mut message, keep) in messages.into_iter().zip(keep) {
        if message.seq > span.through {
            window.extend(squash.take());
        }
        if !keep {
            continue;
        }
        if strip_thinking && message.complete && span.contains(&message) {
            strip_thinking_from_message(&mut message);
            if message.blocks.is_empty() {
                continue;
            }
        }
        window.push(message);
    }
    window.extend(squash);

    // Old images can go now, because the cache behind the squashed part is lost anyway. The part before it keeps
    // its bytes, so its cache stays valid.
    let folded = fold_expired_images(&window, input.features.image_ttl_turns);
    for (message, folded) in window.iter_mut().zip(folded) {
        if !span.starts_after(message) {
            *message = folded;
        }
    }
    window
}
