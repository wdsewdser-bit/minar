//! Turns what the stdio bridge of Claude writes into events of the harness.

mod bridge_events;
mod messages;
#[cfg(test)]
mod tests;
mod usage;

use std::collections::{HashMap, HashSet, VecDeque};

use harness_types::{BackendEvent, ModelEvent, NativeItem, ProviderError, QuotaBucketId, StopClass, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{is_auth_error_text, TailStripGuard};
use crate::quota_reset::is_rate_limit_text;

/// Reads the lines of the stdio bridge, and the raw `stream-json` of Claude.
///
/// A hot switch hands the parser of a running turn to the next server, possibly of another version: a new field needs a
/// default, and no field may be renamed.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClaudeStreamParser {
    quota_bucket_id: QuotaBucketId,
    defer_finished_until_idle: bool,
    pub(super) claude_session_id: Option<String>,
    pub(super) open_tool_ids: HashSet<String>,
    pub(super) last_assistant_uuid: Option<String>,
    stream_message_id: String,
    streamed_text: HashMap<String, HashMap<u64, String>>,
    snapshot_text: HashMap<String, HashMap<usize, String>>,
    #[serde(default)]
    streamed_thinking: HashMap<String, HashMap<u64, String>>,
    #[serde(default)]
    snapshot_thinking: HashMap<String, HashMap<usize, String>>,
    #[serde(default)]
    thinking_tokens_estimated: u64,
    #[serde(default)]
    saw_system_thinking_tokens: bool,
    pub(super) safe_rewind_anchor: Option<String>,
    pub(super) observed_safe_anchors: Vec<String>,
    pub(super) emitted_anchors: HashSet<String>,
    pub(super) emitted_text_any: bool,
    pub(super) emitted_usage_any: bool,
    pub(super) emitted_finished: bool,
    pub(super) pending_finished: Option<ModelEvent>,
    pub(super) last_result_is_error: bool,
    pub(super) last_result_error_msg: Option<String>,
    pub(super) tail_strip_guard: Option<TailStripGuard>,
    pub(super) tail_strip_degrade_reason: Option<String>,
    usage_by_message_id: HashMap<String, TokenUsage>,
    active_usage_message: Option<String>,
    prior_window_usage: Option<TokenUsage>,
    prior_window_is_partial: bool,
    context_snapshot_ids: HashSet<String>,
    cache_request_ids: HashSet<String>,
    #[serde(default)]
    recent_messages: VecDeque<String>,
    #[serde(default)]
    messages_begun: u64,
    #[serde(skip, default = "yes")]
    session_changed: bool,
    #[serde(skip)]
    anchors_taken: usize,
}

impl Default for ClaudeStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

type Event = Result<BackendEvent, ProviderError>;
type Events = Vec<Event>;

/// The model of a message that the CLI wrote itself.
const SYNTHETIC: &str = "<synthetic>";
/// How the bridge ends a turn between two batches of tool calls.
const BATCH_BOUNDARY_END: &str = "harness_batch_boundary_end";

fn model(event: ModelEvent) -> Event {
    Ok(BackendEvent::Model(event))
}

/// Something of the native protocol that is kept as it is.
fn captured(kind: &str, payload: &Value) -> Event {
    let item = NativeItem { backend: "claude-bridge".into(), kind: kind.into(), payload: payload.clone() };
    model(ModelEvent::NativeItemCaptured { item })
}

fn yes() -> bool {
    true
}

impl ClaudeStreamParser {
    pub fn new() -> Self {
        Self {
            quota_bucket_id: QuotaBucketId::new("claude:weekly"),
            defer_finished_until_idle: false,
            claude_session_id: None,
            open_tool_ids: HashSet::new(),
            last_assistant_uuid: None,
            stream_message_id: String::new(),
            streamed_text: Default::default(),
            snapshot_text: Default::default(),
            streamed_thinking: Default::default(),
            snapshot_thinking: Default::default(),
            thinking_tokens_estimated: 0,
            saw_system_thinking_tokens: false,
            safe_rewind_anchor: None,
            observed_safe_anchors: Vec::new(),
            emitted_anchors: HashSet::new(),
            emitted_text_any: false,
            emitted_usage_any: false,
            emitted_finished: false,
            pending_finished: None,
            last_result_is_error: false,
            last_result_error_msg: None,
            tail_strip_guard: None,
            tail_strip_degrade_reason: None,
            usage_by_message_id: HashMap::new(),
            active_usage_message: None,
            prior_window_usage: None,
            prior_window_is_partial: false,
            context_snapshot_ids: HashSet::new(),
            cache_request_ids: HashSet::new(),
            recent_messages: VecDeque::new(),
            messages_begun: 0,
            session_changed: true,
            anchors_taken: 0,
        }
    }

    pub fn with_defer_finished(mut self, defer: bool) -> Self {
        self.defer_finished_until_idle = defer;
        self
    }

    pub fn claude_session_id(&self) -> Option<&str> {
        self.claude_session_id.as_deref()
    }

    pub fn safe_rewind_anchor(&self) -> Option<&str> {
        self.safe_rewind_anchor.as_deref()
    }

    pub fn last_assistant_uuid(&self) -> Option<&str> {
        self.last_assistant_uuid.as_deref()
    }

    pub fn observed_safe_anchors(&self) -> &[String] {
        &self.observed_safe_anchors
    }

    pub fn is_tail_strip_degraded(&self) -> bool {
        self.tail_strip_guard.is_some_and(TailStripGuard::is_degraded)
    }

    /// Whether the last event (finished or an error) is out.
    pub fn has_finished(&self) -> bool {
        self.emitted_finished
    }

    pub fn tail_strip_degrade_reason(&self) -> Option<&str> {
        self.tail_strip_degrade_reason.as_deref()
    }

    pub fn feed_line(&mut self, line: &str) -> Vec<Result<BackendEvent, ProviderError>> {
        serde_json::from_str(line).map(|frame| self.feed_value(&frame)).unwrap_or_default()
    }

    pub fn feed_value(&mut self, frame: &Value) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Events::new();
        if frame["type"] == "event" {
            self.on_bridge_event(frame, &mut out);
        } else {
            self.on_message(frame, &mut out);
        }
        out
    }

    fn note_session(&mut self, id: &Value) {
        let Some(id) = id.as_str().filter(|id| !id.trim().is_empty()) else { return };
        if self.claude_session_id.as_deref() != Some(id) {
            self.claude_session_id = Some(id.to_owned());
            self.session_changed = true;
        }
    }

    fn note_assistant(&mut self, uuid: &str) {
        self.last_assistant_uuid = Some(uuid.to_owned());
        self.session_changed = true;
    }

    fn set_tail_strip_guard(&mut self, guard: TailStripGuard) {
        self.tail_strip_guard = Some(guard);
        self.session_changed = true;
    }

    fn record_safe_anchor(&mut self, uuid: &str, out: &mut Events) {
        self.safe_rewind_anchor = Some(uuid.to_owned());
        self.session_changed = true;
        if !self.observed_safe_anchors.iter().any(|anchor| anchor == uuid) {
            self.observed_safe_anchors.push(uuid.to_owned());
        }
        if self.emitted_anchors.insert(uuid.to_owned()) {
            out.push(Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref: uuid.to_owned() }));
        }
    }

    fn forget_anchors(&mut self) {
        self.last_assistant_uuid = None;
        self.safe_rewind_anchor = None;
        self.observed_safe_anchors.clear();
        self.anchors_taken = 0;
        self.session_changed = true;
    }

    /// Whether the session, an anchor or the tail strip guard changed since the last call.
    pub(super) fn take_session_change(&mut self) -> bool {
        std::mem::take(&mut self.session_changed)
    }

    /// The safe anchors that were not handed out yet.
    pub(super) fn take_new_anchors(&mut self) -> &[String] {
        let taken = std::mem::replace(&mut self.anchors_taken, self.observed_safe_anchors.len());
        &self.observed_safe_anchors[taken..]
    }

    /// The turn is over. That is said now, or once the bridge is idle again.
    fn finish(&mut self, native_reason: Option<&str>, out: &mut Events) {
        let class = StopClass::of(native_reason.unwrap_or_default());
        let finished = ModelEvent::Finished {
            finish_reason: class.finish_reason(false).to_owned(),
            native_finish_reason: native_reason.map(str::to_owned),
        };
        if self.defer_finished_until_idle {
            self.pending_finished = Some(finished);
        } else {
            self.emitted_finished = true;
            out.push(model(finished));
        }
    }

    fn fail(&mut self, message: &str, out: &mut Events) {
        self.last_result_is_error = true;
        self.last_result_error_msg = Some(message.to_owned());
        if !self.defer_finished_until_idle {
            self.emitted_finished = true;
            out.push(Err(classify_claude_error(message, false)));
        }
    }

    /// Sends the `Finished` that was held back once the bridge is `Idle` again.
    pub fn flush_on_idle(&mut self) -> Option<Result<BackendEvent, ProviderError>> {
        if self.emitted_finished {
            return None;
        }
        if self.last_result_is_error {
            self.emitted_finished = true;
            let msg = self.last_result_error_msg.take().unwrap_or_else(|| "Claude turn failed".to_owned());
            return Some(Err(classify_claude_error(&msg, false)));
        }
        if let Some(fin) = self.pending_finished.take() {
            self.emitted_finished = true;
            return Some(Ok(BackendEvent::Model(fin)));
        }
        None
    }

    /// Finalize on unexpected bridge EOF.
    pub fn finish_on_eof(&mut self, detail: Option<&str>) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        if self.emitted_finished {
            return out;
        }
        if let Some(ev) = self.flush_on_idle() {
            out.push(ev);
            return out;
        }
        let msg = detail
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "claude-bridge stream ended unexpectedly before Idle/result".to_owned());
        out.push(Err(ProviderError::Transport { message: msg, retryable: true }));
        out
    }
}

pub(super) fn classify_claude_error(msg: &str, retryable_default: bool) -> ProviderError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("overloaded_error") || lower.contains("http 529") {
        ProviderError::Transport { message: msg.to_owned(), retryable: true }
    } else if is_rate_limit_text(msg) {
        ProviderError::RateLimited { message: msg.to_owned(), retry_after_ms: None }
    } else if is_auth_error_text(msg) {
        ProviderError::AuthRequired { message: msg.to_owned() }
    } else {
        ProviderError::Transport { message: msg.to_owned(), retryable: retryable_default }
    }
}
