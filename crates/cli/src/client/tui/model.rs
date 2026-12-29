//! What the client shows, made from the list of the sessions, the events of the log and the live blocks.

use crate::client::{
    live_blocks::AppliedDelta,
    settings::{SettingsSection, SettingsSnapshot, INDIVIDUAL_SECTIONS},
    string,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    sync::atomic::{AtomicU16, Ordering},
};

mod draft;
mod events;
mod history;
mod rows;

/// The stream of the events that belong to no session.
const GLOBAL: &str = "global";
/// The role of a notice of the server, and the kind of its row.
pub(super) const NOTICE: &str = "system_notification";
/// The kind of the row that says how a turn ended, when it did not succeed.
pub(super) const OUTCOME: &str = "outcome";

/// One block of the conversation: a prompt, an answer or the part of it between two tools, a tool, a notice.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub reasoning: String,
    pub finalized: bool,
    /// How a tool or a turn stands.
    pub state: String,
    /// What a tool works on.
    pub detail: String,
    pub error: String,
}

impl Row {
    /// Whether the client made this row itself. No message of the conversation belongs to it.
    pub(super) fn is_note(&self) -> bool {
        matches!(self.kind.as_str(), "tool" | OUTCOME)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub model: String,
    pub thinking: String,
    pub tier: String,
    pub archived: bool,
    pub run: Option<String>,
    pub(super) run_started_ms: Option<i64>,
    pub rows: Vec<Row>,
    pub approvals: BTreeMap<String, Value>,
    /// The text of each answer that its rows show together.
    texts: BTreeMap<String, String>,
    /// What the durable parts of an answer said so far. The live deltas can be ahead of them.
    part_texts: BTreeMap<String, String>,
    part_reasonings: BTreeMap<String, String>,
    part_last_step: BTreeMap<String, String>,
    runs_in_parts: HashSet<String>,
    row_seqs: BTreeMap<String, u64>,
    /// Every row there was, also those that a revert took off the screen.
    history_rows: Vec<Row>,
    /// Messages that a handoff took out of the context of the model. They stay on the screen.
    folded_message_ids: HashSet<String>,
}

#[derive(Default)]
pub struct State {
    pub sessions: BTreeMap<String, Session>,
    pub order: Vec<String>,
    pub selected: Option<String>,
    pub input: String,
    pub input_cursor: usize,
    pub drafts: BTreeMap<String, (String, usize)>,
    pub notice: String,
    pub connected: bool,
    pub show_thinking: bool,
    /// How many rows the conversation is scrolled up from its end.
    pub scroll: usize,
    pub(super) held: Option<Held>,
    pub chooser: Option<Choice>,
    pub help_open: bool,
    pub(super) settings: Option<SettingsOverlay>,
    pub(super) seen: HashSet<String>,
    pub synced: bool,
    /// The approval card that Tab focused; its keys answer that card only.
    pub approval_focus: Option<String>,
    /// The place in the open box, and the last one there is, as it was drawn.
    pub(super) box_scroll: u16,
    pub(super) box_scroll_end: AtomicU16,
    /// Counts the pictures of a moving mark.
    pub(super) frame: usize,
    pub(super) input_width: AtomicU16,
    pub(super) viewport_width: AtomicU16,
    pub(super) viewport_height: AtomicU16,
}

/// The last line on the screen of a conversation that is scrolled up.
pub(super) struct Held {
    pub session: String,
    pub row: String,
    pub line: usize,
    pub scroll: usize,
}

/// The settings on the screen, one section of them.
#[derive(Clone)]
pub(super) struct SettingsOverlay {
    pub(super) section_idx: usize,
    pub(super) snapshot: SettingsSnapshot,
}

impl SettingsOverlay {
    pub(super) fn tabs() -> Vec<SettingsSection> {
        let mut tabs = vec![SettingsSection::All];
        tabs.extend_from_slice(INDIVIDUAL_SECTIONS);
        tabs
    }

    pub(super) fn current_section(&self) -> SettingsSection {
        Self::tabs().get(self.section_idx).copied().unwrap_or(SettingsSection::All)
    }

    pub(super) fn next_section(&mut self) {
        let len = Self::tabs().len();
        self.section_idx = (self.section_idx + 1) % len;
    }

    pub(super) fn prev_section(&mut self) {
        let len = Self::tabs().len();
        self.section_idx = if self.section_idx == 0 { len - 1 } else { self.section_idx - 1 };
    }
}

/// A list to choose the value of a setting from.
#[derive(Clone)]
pub struct Choice {
    pub title: &'static str,
    pub field: &'static str,
    pub items: Vec<String>,
    /// What each item stands for, when it is not its own text.
    pub(super) ids: Vec<String>,
    pub selected: usize,
    pub(super) current: Option<usize>,
    pub(super) filter: String,
}

impl Choice {
    /// The items that have every word of the filter.
    pub(super) fn matches(&self) -> Vec<usize> {
        let filter = self.filter.to_lowercase();
        let has_all = |item: &String| filter.split_whitespace().all(|word| item.to_lowercase().contains(word));
        (0..self.items.len()).filter(|i| has_all(&self.items[*i])).collect()
    }

    pub(super) fn step(&mut self, offset: isize) {
        let matches = self.matches();
        let at = matches.iter().position(|i| *i == self.selected).unwrap_or(0);
        if let Some(next) = matches.get(at.saturating_add_signed(offset).min(matches.len().saturating_sub(1))) {
            self.selected = *next;
        }
    }

    pub(super) fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        let matches = self.matches();
        if !matches.contains(&self.selected) {
            self.selected = matches.first().copied().unwrap_or(self.selected);
        }
    }

    pub(super) fn value(&self) -> Option<&String> {
        self.matches()
            .contains(&self.selected)
            .then(|| self.ids.get(self.selected).unwrap_or(&self.items[self.selected]))
    }
}

impl State {
    pub fn current(&self) -> Option<&Session> {
        self.selected.as_ref().and_then(|id| self.sessions.get(id))
    }

    /// Whether the approval card on screen is the one Tab focused.
    pub fn approval_focused(&self) -> bool {
        self.approval_focus.is_some()
            && self.current().and_then(|s| s.approvals.keys().next()) == self.approval_focus.as_ref()
    }

    pub(super) fn set_viewport(&self, width: u16, height: u16) {
        self.viewport_width.store(width, Ordering::Relaxed);
        self.viewport_height.store(height, Ordering::Relaxed);
    }

    pub(super) fn viewport(&self) -> (u16, u16) {
        (self.viewport_width.load(Ordering::Relaxed), self.viewport_height.load(Ordering::Relaxed))
    }

    /// Scroll up (older history) clamped to the actual rendered content height so no
    /// unbounded scroll debt accumulates past the top of the conversation.
    pub fn scroll_up(&mut self, lines: usize) {
        let desired = self.scroll.saturating_add(lines);
        self.scroll = super::render::clamp_scroll(self, desired);
    }

    /// Keeps the same lines on the screen while the text below them grows.
    pub(super) fn hold_view(&mut self) {
        let held =
            self.held.take().filter(|held| held.scroll == self.scroll && Some(&held.session) == self.selected.as_ref());
        if self.scroll == 0 {
            return;
        }
        if let Some(below) = held.and_then(|held| super::render::lines_below(self, &held)) {
            self.scroll = below;
        }
        self.held = super::render::last_line(self);
    }

    /// A screen of the conversation less two lines, so that the eye finds its place again.
    pub(super) fn page(&self) -> usize {
        usize::from(self.viewport().1).saturating_sub(2).max(1)
    }

    pub(super) fn scroll_box(&mut self, lines: i32) {
        let end = i32::from(self.box_scroll_end.load(Ordering::Relaxed));
        self.box_scroll = u16::try_from((i32::from(self.box_scroll) + lines).clamp(0, end)).unwrap_or(0);
    }

    /// Scroll down (newer history) from the clamped current position so one PageDown
    /// always moves immediately even after resizing or reverting.
    pub fn scroll_down(&mut self, lines: usize) {
        let current = super::render::clamp_scroll(self, self.scroll);
        self.scroll = current.saturating_sub(lines);
    }

    fn session(&mut self, id: &str) -> &mut Session {
        self.sessions.entry(id.to_owned()).or_insert_with(|| Session { id: id.to_owned(), ..Default::default() })
    }

    /// Takes in the list of the sessions as the server has it now.
    pub fn directory(&mut self, list: &Value) {
        self.order.clear();
        for item in list["items"].as_array().into_iter().flatten() {
            let id = string(item, "session_id");
            if id.is_empty() || id == GLOBAL {
                continue;
            }
            let session = self.session(&id);
            session.title = string(item, "title");
            session.model = string(item, "model");
            session.tier = string(item, "baseline_tier");
            session.archived = item["archived"] == true;
            if let Some(thinking) = item["thinking"].as_str().filter(|t| !t.is_empty()) {
                session.thinking = thinking.to_owned();
            }
            if let Some(run) = item.get("active_run_id") {
                session.run = run.as_str().filter(|r| !r.is_empty()).map(str::to_owned);
            }
            self.order.push(id);
        }
        if self.selected.as_ref().is_none_or(|id| !self.order.contains(id)) {
            let next = self.order.first().cloned();
            self.select_preserving_unassigned_draft(next);
        }
    }

    /// Takes the sessions of a new connection and keeps every draft and its cursor.
    pub(super) fn apply_reconnect(&mut self, new: Self) {
        self.sessions = new.sessions;
        self.order = new.order;
        self.select_preserving_unassigned_draft(new.selected);
        self.seen.clear();
        self.approval_focus = None;
        self.synced = false;
        self.connected = true;
        self.notice = "Reconnected; loading history".into();
    }

    /// Shows a message that is still being written.
    pub fn live(&mut self, block: &Value) {
        let field = |name: &str| block[name].as_str().unwrap_or_default();
        self.live_message(field("session_id"), field("message_id"), field("text"), field("reasoning"));
    }

    fn live_message(&mut self, session: &str, id: &str, text: &str, reasoning: &str) {
        let session = self.session(session);
        if !session.is_finalized(id) {
            session.set_text(id, text, false, None);
            session.set_reasoning(id, reasoning);
        }
    }

    pub(super) fn live_delta(&mut self, delta: &AppliedDelta<'_>) {
        let block = delta.block;
        if delta.text_replaced || delta.reasoning_replaced {
            return self.live_message(&block.session_id, &block.message_id, &block.text, &block.reasoning);
        }
        let session = self.session(&block.session_id);
        if !session.is_finalized(&block.message_id) {
            session.live_delta(delta);
        }
    }

    /// Shows all of a message whose event had only its start.
    pub(super) fn show_whole_text(&mut self, session: &str, id: &str, role: &str, text: &str) {
        let Some(session) = self.sessions.get_mut(session) else { return };
        if role == "assistant" {
            session.show_whole_answer(id, text);
        } else {
            session.set_row(id, if role == NOTICE { NOTICE } else { "user" }, text, true, None);
        }
        session.update_history(id);
    }

    pub(super) fn show_whole_reasoning(&mut self, session: &str, id: &str, reasoning: &str) {
        let Some(session) = self.sessions.get_mut(session) else { return };
        session.replace_reasoning(id, reasoning);
        session.update_history(id);
    }
}

/// The id of the message in the data of an event. An input that is still queued has only its own.
pub(super) fn message_id(data: &Value) -> String {
    let id = data["message_id"].as_str().filter(|id| !id.is_empty()).or_else(|| data["input_id"].as_str());
    id.unwrap_or("").to_owned()
}

/// A place in the log: a number, mostly written as a string.
fn seq(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}
