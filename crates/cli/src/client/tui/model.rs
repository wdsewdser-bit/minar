//! Terminal-independent event projection; the same baseline/event/live-block contract as chat/web.
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    sync::atomic::{AtomicU16, Ordering},
};

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub id: String,
    pub kind: String,
    pub text: String,
    pub reasoning: String,
    pub finalized: bool,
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
    pub rows: Vec<Row>,
    pub approvals: BTreeMap<String, Value>,
    pub texts: BTreeMap<String, String>,
    part_texts: BTreeMap<String, String>,
    part_reasonings: BTreeMap<String, String>,
    part_last_step: BTreeMap<String, String>,
    row_seqs: BTreeMap<String, u64>,
    history_rows: Vec<Row>,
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
    pub scroll: u16,
    pub chooser: Option<Choice>,
    pub help_open: bool,
    pub settings: Option<SettingsOverlay>,
    pub seen: HashSet<String>,
    pub synced: bool,
    /// The approval card that Tab focused; its keys answer that card only.
    pub approval_focus: Option<String>,
    pub(super) viewport_width: AtomicU16,
    pub(super) viewport_height: AtomicU16,
}

/// The input this client sent last, and whether Ctrl+C asked to stop it once it starts.
/// It names its session, so a stop pressed while another session is selected leaves it alone.
#[derive(Default)]
pub struct PendingStop {
    target: Option<(String, String)>,
    armed: bool,
}

impl PendingStop {
    pub fn sent(&mut self, session: &str, input: &str) {
        self.target = Some((session.to_owned(), input.to_owned()));
        self.armed = false;
    }
    /// Ctrl+C with no run in the selected session. Returns whether an input is queued there.
    pub fn arm(&mut self, selected: Option<&str>) -> bool {
        let here = self
            .target
            .as_ref()
            .is_some_and(|(session, _)| Some(session.as_str()) == selected);
        self.armed |= here;
        here
    }
    /// The session's current run is being interrupted; an input queued behind it keeps going.
    pub fn forget(&mut self, session: &str) {
        if self.target.as_ref().is_some_and(|(owner, _)| owner == session) {
            self.target = None;
            self.armed = false;
        }
    }
    /// Returns the session and run to interrupt when the armed input has just started.
    pub fn on_event(&mut self, event: &Value) -> Option<(String, String)> {
        let (session, input) = self.target.as_ref()?;
        if event["stream_id"] != session.as_str() {
            return None;
        }
        let direct = event["data"]["input_id"] == input.as_str();
        let kind = event["type"].as_str().unwrap_or("");
        let started = (kind == "input.delivered" && direct)
            || (kind == "run.started"
                && event["data"]["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == input.as_str())));
        if started {
            let (session, _) = self.target.take()?;
            return std::mem::take(&mut self.armed).then(|| (session, s(&event["data"], "run_id")));
        }
        if direct && matches!(kind, "input.cancelled" | "input.uncertain") {
            self.target = None;
            self.armed = false;
        }
        None
    }
}

#[derive(Clone)]
pub struct SettingsOverlay {
    pub section_idx: usize,
    pub scroll: u16,
    pub snapshot: super::super::settings::SettingsSnapshot,
}

impl SettingsOverlay {
    pub fn tabs() -> Vec<super::super::settings::SettingsSection> {
        let mut tabs = vec![super::super::settings::SettingsSection::All];
        tabs.extend_from_slice(super::super::settings::INDIVIDUAL_SECTIONS);
        tabs
    }
    pub fn current_section(&self) -> super::super::settings::SettingsSection {
        let tabs = Self::tabs();
        tabs.get(self.section_idx)
            .copied()
            .unwrap_or(super::super::settings::SettingsSection::All)
    }
    /// 滚动不超过最后一行 / Never scroll past the last line.
    pub fn scroll_down(&mut self, lines: u16) {
        let count = self.snapshot.to_text(self.current_section()).lines().count();
        let max = u16::try_from(count.saturating_sub(1)).unwrap_or(u16::MAX);
        self.scroll = self.scroll.saturating_add(lines).min(max);
    }
    pub fn next_section(&mut self) {
        let len = Self::tabs().len();
        self.section_idx = (self.section_idx + 1) % len;
        self.scroll = 0;
    }
    pub fn prev_section(&mut self) {
        let len = Self::tabs().len();
        self.section_idx = if self.section_idx == 0 {
            len - 1
        } else {
            self.section_idx - 1
        };
        self.scroll = 0;
    }
}

#[derive(Clone)]
pub struct Choice {
    pub title: String,
    pub field: String,
    pub items: Vec<(String, String)>,
    pub selected: usize,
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

    /// Returns true if this event carries an already-processed `event_id`.
    pub fn is_duplicate_event(&self, event: &Value) -> bool {
        let id = s(event, "event_id");
        !id.is_empty() && self.seen.contains(&id)
    }

    pub(super) fn set_viewport(&self, width: u16, height: u16) {
        self.viewport_width.store(width, Ordering::Relaxed);
        self.viewport_height.store(height, Ordering::Relaxed);
    }

    pub(super) fn viewport(&self) -> (u16, u16) {
        (
            self.viewport_width.load(Ordering::Relaxed),
            self.viewport_height.load(Ordering::Relaxed),
        )
    }

    /// Scroll up (older history) clamped to the actual rendered content height so no
    /// unbounded scroll debt accumulates past the top of the conversation.
    pub fn scroll_up(&mut self, lines: u16) {
        let desired = self.scroll.saturating_add(lines);
        self.scroll = super::render::clamp_scroll(self, desired);
    }

    /// Scroll down (newer history) from the clamped current position so one PageDown
    /// always moves immediately even after resizing or reverting.
    pub fn scroll_down(&mut self, lines: u16) {
        let current = super::render::clamp_scroll(self, self.scroll);
        self.scroll = current.saturating_sub(lines);
    }

    pub fn directory(&mut self, list: &Value) {
        self.order.clear();
        for item in list["items"].as_array().into_iter().flatten() {
            let id = s(item, "session_id");
            if id.is_empty() || id == "global" {
                continue;
            }
            self.order.push(id.clone());
            let session = self.sessions.entry(id.clone()).or_default();
            session.id = id;
            session.title = s(item, "title");
            session.model = s(item, "model");
            session.tier = s(item, "baseline_tier");
            session.archived = item["archived"] == true;
            if let Some(thinking) = item["thinking"].as_str().filter(|t| !t.is_empty()) {
                session.thinking = thinking.to_owned();
            }
            if let Some(run_val) = item.get("active_run_id") {
                session.run = run_val.as_str().filter(|r| !r.is_empty()).map(str::to_owned);
            }
        }
        if self
            .selected
            .as_ref()
            .is_none_or(|id| !self.order.contains(id))
        {
            let next = self.order.first().cloned();
            self.select_preserving_unassigned_draft(next);
        }
    }

    /// Apply a refreshed session list after WS reconnect while preserving all composer drafts
    /// (both the active input buffer/cursor and per-session saved drafts).
    pub fn apply_reconnect(
        &mut self,
        sessions: BTreeMap<String, Session>,
        order: Vec<String>,
        selected: Option<String>,
    ) {
        self.sessions = sessions;
        self.order = order;
        if self.selected != selected {
            self.select_preserving_unassigned_draft(selected);
        }
        self.seen.clear();
        self.approval_focus = None;
        self.synced = false;
        self.connected = true;
        self.notice = "Reconnected; loading history".into();
    }

    fn select_preserving_unassigned_draft(&mut self, next: Option<String>) {
        if self.selected == next {
            return;
        }
        if self.selected.is_none() && !self.input.is_empty() {
            let keep_unassigned = next
                .as_ref()
                .is_none_or(|id| !self.drafts.contains_key(id));
            if keep_unassigned {
                self.selected = next;
                self.scroll = 0;
                return;
            }
        }
        self.switch_selected(next);
    }

    pub fn event(&mut self, event: &Value) {
        let id = s(event, "event_id");
        if !id.is_empty() && !self.seen.insert(id) {
            return;
        }
        let sid = s(event, "stream_id");
        let kind = event["type"].as_str().unwrap_or("");
        let d = &event["data"];

        if kind == "session.deleted" {
            let target = d["session_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or(&sid);
            if !target.is_empty() && target != "global" {
                self.remove_session(target);
            }
            return;
        }
        if sid == "global" {
            if kind == "session.listed" {
                let listed_id = s(d, "session_id");
                if !listed_id.is_empty() && listed_id != "global" {
                    if !self.order.iter().any(|id| id == &listed_id) {
                        self.order.insert(0, listed_id.clone());
                    }
                    let session = self.sessions.entry(listed_id.clone()).or_insert_with(|| Session {
                        id: listed_id,
                        ..Default::default()
                    });
                    let title = s(d, "title");
                    if !title.is_empty() && session.title.is_empty() {
                        session.title = title;
                    }
                }
            }
            return;
        }

        let seq = parse_seq(event.get("seq"));
        let session = self.sessions.entry(sid.clone()).or_insert_with(|| Session {
            id: sid,
            ..Default::default()
        });

        match kind {
            "session.created" => {
                session.title = s(d, "title");
                session.model = s(d, "model");
                session.thinking = s(d, "thinking");
                session.tier = s(d, "baseline_tier");
            }
            "session.changed" => {
                let patch = &d["patch"];
                for (field, target) in [
                    ("title", &mut session.title),
                    ("thinking", &mut session.thinking),
                    ("baseline_tier", &mut session.tier),
                ] {
                    if let Some(text) = patch[field].as_str() {
                        *target = text.into();
                    }
                }
                if let Some(model) = patch["explicit_model"].as_str() {
                    session.model = model.into();
                }
                if let Some(archived) = patch["archived"].as_bool() {
                    session.archived = archived;
                }
            }
            "input.enqueued" => {
                let msg_id = message_id_of(d);
                let row_kind = if d["role"] == "system_notification" {
                    "system_notification"
                } else {
                    "user"
                };
                upsert(session, &msg_id, row_kind, &s(d, "text"), "", true, seq);
            }
            "message.part" => {
                apply_message_part(session, d, seq);
            }
            "message.finalized" => {
                let role = d["role"].as_str().unwrap_or("");
                if role == "harness_note" {
                    return;
                }
                let msg_id = message_id_of(d);
                if role == "system_notification" {
                    upsert(
                        session,
                        &msg_id,
                        "system_notification",
                        &s(d, "text"),
                        "",
                        true,
                        seq,
                    );
                } else if role == "user" {
                    upsert(session, &msg_id, "user", &s(d, "text"), "", true, seq);
                } else if role == "assistant" {
                    let mut reasoning = s(d, "reasoning");
                    if d["reasoning_deferred"] == true {
                        if !reasoning.is_empty() {
                            reasoning.push('\n');
                        }
                        reasoning.push_str("（思考内容过长，仅显示开头）");
                    }
                    let preview_text = s(d, "text");
                    let keep_streamed_text = d["content_deferred"] == true
                        && session
                            .texts
                            .get(&msg_id)
                            .is_some_and(|existing| existing.len() > preview_text.len());
                    if keep_streamed_text {
                        finalize_assistant_rows(session, &msg_id, &reasoning);
                    } else {
                        assistant(session, &msg_id, &preview_text, &reasoning, true, seq);
                    }
                }
            }
            "context.activated" => {
                apply_context_activated(session, d);
            }
            "run.started" => {
                session.run = Some(s(d, "run_id"));
                session.model = s(d, "model");
                session.thinking = s(d, "thinking");
                session.tier = s(d, "tier");
            }
            "run.finished" => {
                if session.run.as_deref()
                    == event["run_id"].as_str().or_else(|| d["run_id"].as_str())
                {
                    session.run = None;
                }
            }
            "tool.state" => {
                let text = format!("{} [{}]", s(d, "name"), s(d, "state"));
                upsert(
                    session,
                    &format!("tool:{}", s(d, "call_id")),
                    "tool",
                    &text,
                    "",
                    false,
                    seq,
                );
            }
            "permission.requested" => {
                session.approvals.insert(s(d, "permission_id"), d.clone());
            }
            "permission.resolved" => {
                session.approvals.remove(&s(d, "permission_id"));
            }
            _ => {}
        }
    }

    fn remove_session(&mut self, deleted_id: &str) {
        self.sessions.remove(deleted_id);
        self.order.retain(|id| id != deleted_id);
        self.drafts.remove(deleted_id);
        if self.selected.as_deref() == Some(deleted_id) {
            self.input.clear();
            self.input_cursor = 0;
            self.approval_focus = None;
            self.selected = None;
            let next = self.order.first().cloned();
            self.switch_selected(next);
            self.notice = "Session deleted".into();
        }
    }

    /// Replace a deferred message preview with hydrated full text fetched asynchronously.
    pub(super) fn apply_hydrated_content(
        &mut self,
        sid: &str,
        message_id: &str,
        role: &str,
        full_text: &str,
    ) {
        let Some(session) = self.sessions.get_mut(sid) else {
            return;
        };
        if role == "assistant" {
            let parts = session
                .rows
                .iter()
                .filter(|r| is_part_of(&r.id, message_id))
                .count();
            if parts == 1 {
                if let Some(row) = session
                    .rows
                    .iter_mut()
                    .find(|r| is_part_of(&r.id, message_id))
                {
                    row.text.clear();
                    row.text.push_str(full_text);
                }
                if let Some(prev) = session.texts.get_mut(message_id) {
                    prev.clear();
                    prev.push_str(full_text);
                } else {
                    session.texts.insert(message_id.to_owned(), full_text.to_owned());
                }
            } else if parts == 0 {
                assistant(session, message_id, full_text, "", true, None);
            } else if let Some(prev) = session.texts.get(message_id) {
                if prev.len() < full_text.len() {
                    if let Some(suffix) = full_text.strip_prefix(prev.as_str()) {
                        assistant(session, message_id, full_text, "", true, None);
                        let _ = suffix;
                    }
                }
            }
            update_existing_history_rows(session, message_id);
        } else {
            let row_kind = if role == "system_notification" {
                "system_notification"
            } else {
                "user"
            };
            upsert(session, message_id, row_kind, full_text, "", true, None);
            update_existing_history_rows(session, message_id);
        }
    }

    /// Replace a deferred reasoning preview with hydrated full reasoning fetched asynchronously.
    pub(super) fn apply_hydrated_reasoning(
        &mut self,
        sid: &str,
        message_id: &str,
        full_reasoning: &str,
    ) {
        let Some(session) = self.sessions.get_mut(sid) else {
            return;
        };
        if let Some(first) = session.rows.iter_mut().find(|r| r.id == message_id) {
            first.reasoning.clear();
            first.reasoning.push_str(full_reasoning);
        }
        update_existing_history_rows(session, message_id);
    }

    pub fn live(&mut self, block: &Value) {
        self.live_content(
            block["session_id"].as_str().unwrap_or_default(),
            block["message_id"].as_str().unwrap_or_default(),
            block["text"].as_str().unwrap_or_default(),
            block["reasoning"].as_str().unwrap_or_default(),
        );
    }

    pub(super) fn live_content(&mut self, sid: &str, id: &str, text: &str, reasoning: &str) {
        let session = self.sessions.entry(sid.to_owned()).or_insert_with(|| Session {
            id: sid.to_owned(),
            ..Default::default()
        });
        if is_message_finalized(session, id) {
            return;
        }
        assistant(session, id, text, reasoning, false, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn live_delta(
        &mut self,
        sid: &str,
        id: &str,
        prev_text_len: usize,
        text_delta: &str,
        full_text: &str,
        prev_reasoning_len: usize,
        reasoning_delta: &str,
        full_reasoning: &str,
    ) {
        let session = self.sessions.entry(sid.to_owned()).or_insert_with(|| Session {
            id: sid.to_owned(),
            ..Default::default()
        });
        if is_message_finalized(session, id) {
            return;
        }

        let text_aligned = session
            .texts
            .get(id)
            .map_or(prev_text_len == 0, |t| t.len() == prev_text_len);
        if text_aligned {
            if !text_delta.is_empty() || !session.rows.iter().any(|r| r.id == id) {
                if let Some(prev) = session.texts.get_mut(id) {
                    prev.push_str(text_delta);
                } else {
                    session.texts.insert(id.to_owned(), text_delta.to_owned());
                }
                append_assistant_chunk(session, id, text_delta, None);
            }
        } else {
            assistant(session, id, full_text, "", false, None);
        }

        if !reasoning_delta.is_empty() {
            if !session.rows.iter().any(|r| r.id == id) {
                append_assistant_chunk(session, id, "", None);
            }
            if let Some(first) = session.rows.iter_mut().find(|r| r.id == id) {
                if first.reasoning.len() == prev_reasoning_len {
                    first.reasoning.push_str(reasoning_delta);
                } else if let Some(suffix) = full_reasoning.strip_prefix(first.reasoning.as_str()) {
                    if !suffix.is_empty() {
                        first.reasoning.push_str(suffix);
                    }
                } else if !first.reasoning.starts_with(full_reasoning) {
                    first.reasoning.clear();
                    first.reasoning.push_str(full_reasoning);
                }
            }
        }
    }

    pub fn switch_selected(&mut self, next: Option<String>) {
        if self.selected == next {
            return;
        }
        if let Some(prev) = self.selected.as_ref() {
            if self.input.is_empty() {
                self.drafts.remove(prev);
            } else {
                self.drafts
                    .insert(prev.clone(), (std::mem::take(&mut self.input), self.input_cursor));
            }
        }
        (self.input, self.input_cursor) = next
            .as_ref()
            .and_then(|id| self.drafts.get(id))
            .cloned()
            .unwrap_or_default();
        self.selected = next;
        self.scroll = 0;
    }

    pub fn insert_input(&mut self, text: &str) {
        self.input.insert_str(self.input_cursor, text);
        self.input_cursor += text.len();
    }

    pub fn move_input_left(&mut self) {
        if let Some((i, _)) = self.input[..self.input_cursor].char_indices().next_back() {
            self.input_cursor = i;
        }
    }

    pub fn move_input_right(&mut self) {
        if let Some(c) = self.input[self.input_cursor..].chars().next() {
            self.input_cursor += c.len_utf8();
        }
    }

    pub fn delete_input(&mut self) {
        if self.input_cursor < self.input.len() {
            self.input.remove(self.input_cursor);
        }
    }

    pub fn backspace_input(&mut self) {
        if self.input_cursor > 0 {
            self.move_input_left();
            self.delete_input();
        }
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.input_cursor = 0;
        if let Some(id) = &self.selected {
            self.drafts.remove(id);
        }
    }

    pub fn select(&mut self, offset: isize) {
        if self.order.is_empty() {
            return;
        }
        let current = self
            .order
            .iter()
            .position(|id| Some(id) == self.selected.as_ref())
            .unwrap_or(0);
        let next = self.order
            [(current as isize + offset).rem_euclid(self.order.len() as isize) as usize]
            .clone();
        self.switch_selected(Some(next));
    }
}

fn is_part_of(row_id: &str, msg_id: &str) -> bool {
    row_id == msg_id
        || row_id
            .strip_prefix(msg_id)
            .is_some_and(|rest| rest.starts_with(":part:"))
}

fn base_message_id(row_id: &str) -> &str {
    row_id.split_once(":part:").map_or(row_id, |(base, _)| base)
}

fn is_message_finalized(session: &Session, id: &str) -> bool {
    session
        .rows
        .iter()
        .any(|r| is_part_of(&r.id, id) && r.finalized)
}

fn parse_seq(value: Option<&Value>) -> Option<u64> {
    let val = value?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn message_id_of(d: &Value) -> String {
    d["message_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| d["input_id"].as_str())
        .unwrap_or("")
        .to_owned()
}

fn sync_history_rows(session: &mut Session) {
    for row in &session.rows {
        if let Some(existing) = session.history_rows.iter_mut().find(|h| h.id == row.id) {
            *existing = row.clone();
        } else {
            session.history_rows.push(row.clone());
        }
    }
}

fn update_existing_history_rows(session: &mut Session, id: &str) {
    for row in session.rows.iter().filter(|r| is_part_of(&r.id, id)) {
        if let Some(existing) = session.history_rows.iter_mut().find(|h| h.id == row.id) {
            *existing = row.clone();
        }
    }
}

fn append_assistant_chunk(session: &mut Session, id: &str, delta: &str, seq: Option<u64>) {
    let has_base = session.rows.iter().any(|r| r.id == id);
    if !delta.is_empty() || !has_base {
        if let Some(last) = session
            .rows
            .last_mut()
            .filter(|r| r.kind == "assistant" && is_part_of(&r.id, id))
        {
            last.text.push_str(delta);
        } else {
            let row_id = if has_base {
                format!("{id}:part:{}", session.rows.len())
            } else {
                id.to_owned()
            };
            if let Some(sq) = seq {
                session.row_seqs.entry(row_id.clone()).or_insert(sq);
            }
            session.rows.push(Row {
                id: row_id,
                kind: "assistant".into(),
                text: delta.to_owned(),
                reasoning: String::new(),
                finalized: false,
            });
        }
    }
}

fn finalize_assistant_rows(session: &mut Session, id: &str, reasoning: &str) {
    if !reasoning.is_empty() {
        if let Some(first) = session.rows.iter_mut().find(|r| r.id == id) {
            if let Some(suffix) = reasoning.strip_prefix(first.reasoning.as_str()) {
                if !suffix.is_empty() {
                    first.reasoning.push_str(suffix);
                }
            } else {
                first.reasoning.clear();
                first.reasoning.push_str(reasoning);
            }
        }
    }
    for row in session.rows.iter_mut().filter(|r| is_part_of(&r.id, id)) {
        row.finalized = true;
    }
    update_existing_history_rows(session, id);
}

fn assistant(
    session: &mut Session,
    id: &str,
    text: &str,
    reasoning: &str,
    finalized: bool,
    seq: Option<u64>,
) {
    let mut replace_single = false;
    let mut delta_start = 0usize;
    let mut skip_text_update = false;

    if let Some(prev) = session.texts.get_mut(id) {
        if let Some(suffix) = text.strip_prefix(prev.as_str()) {
            delta_start = prev.len();
            if !suffix.is_empty() {
                prev.push_str(suffix);
            }
        } else if !finalized && prev.starts_with(text) {
            skip_text_update = true;
        } else {
            prev.clear();
            prev.push_str(text);
            replace_single = true;
        }
    } else {
        session.texts.insert(id.to_owned(), text.to_owned());
    }

    if !skip_text_update {
        if replace_single {
            let matching = session
                .rows
                .iter()
                .filter(|r| is_part_of(&r.id, id))
                .count();
            if matching == 1 {
                if let Some(row) = session.rows.iter_mut().find(|r| is_part_of(&r.id, id)) {
                    row.text.clear();
                    row.text.push_str(text);
                }
            } else {
                append_assistant_chunk(session, id, text, seq);
            }
        } else {
            let delta = &text[delta_start..];
            append_assistant_chunk(session, id, delta, seq);
        }
    }

    if !reasoning.is_empty() {
        if let Some(first) = session.rows.iter_mut().find(|r| r.id == id) {
            if let Some(suffix) = reasoning.strip_prefix(first.reasoning.as_str()) {
                if !suffix.is_empty() {
                    first.reasoning.push_str(suffix);
                }
            } else {
                first.reasoning.clear();
                first.reasoning.push_str(reasoning);
            }
        }
    }

    if finalized {
        for row in session.rows.iter_mut().filter(|r| is_part_of(&r.id, id)) {
            row.finalized = true;
        }
        update_existing_history_rows(session, id);
    }
}

fn apply_message_part(session: &mut Session, d: &Value, seq: Option<u64>) {
    let id = s(d, "message_id");
    if id.is_empty() || is_message_finalized(session, &id) {
        return;
    }
    let kind = d["kind"].as_str().unwrap_or("");
    let chunk = d["text"].as_str().unwrap_or("");
    if chunk.is_empty() {
        return;
    }
    match kind {
        "text" => {
            let step_id = d["step_id"].as_str().unwrap_or("");
            let need_sep = if !step_id.is_empty() {
                let changed = session
                    .part_last_step
                    .get(&id)
                    .is_some_and(|prev| prev != step_id);
                if changed || !session.part_last_step.contains_key(&id) {
                    session.part_last_step.insert(id.clone(), step_id.to_owned());
                }
                changed
            } else {
                false
            };

            let (prev_part_len, new_part_len, sep_used) = {
                let part_buf = session.part_texts.entry(id.clone()).or_default();
                let prev_len = part_buf.len();
                let sep = need_sep && !part_buf.is_empty() && !part_buf.ends_with('\n');
                if sep {
                    part_buf.push('\n');
                }
                part_buf.push_str(chunk);
                (prev_len, part_buf.len(), sep)
            };

            let rendered_len = session.texts.get(&id).map_or(0, String::len);
            if rendered_len == prev_part_len {
                if let Some(rendered) = session.texts.get_mut(&id) {
                    if sep_used {
                        rendered.push('\n');
                    }
                    rendered.push_str(chunk);
                } else {
                    let mut initial = String::with_capacity(new_part_len - prev_part_len);
                    if sep_used {
                        initial.push('\n');
                    }
                    initial.push_str(chunk);
                    session.texts.insert(id.clone(), initial);
                }
                let continuing_last = session
                    .rows
                    .last()
                    .is_some_and(|r| r.kind == "assistant" && is_part_of(&r.id, &id));
                if continuing_last && sep_used {
                    append_assistant_chunk(session, &id, "\n", seq);
                }
                append_assistant_chunk(session, &id, chunk, seq);
            } else if rendered_len < new_part_len {
                let uncovered = session.part_texts.get(&id).and_then(|part_buf| {
                    if let Some(rendered) = session.texts.get(&id) {
                        part_buf.strip_prefix(rendered.as_str()).map(str::to_owned)
                    } else {
                        Some(part_buf.clone())
                    }
                });
                if let Some(tail) = uncovered {
                    if !tail.is_empty() {
                        if let Some(rendered) = session.texts.get_mut(&id) {
                            rendered.push_str(&tail);
                        } else {
                            session.texts.insert(id.clone(), tail.clone());
                        }
                        append_assistant_chunk(session, &id, &tail, seq);
                    }
                }
            }
        }
        "reasoning" => {
            let (prev_part_len, new_part_len) = {
                let part_buf = session.part_reasonings.entry(id.clone()).or_default();
                let prev_len = part_buf.len();
                part_buf.push_str(chunk);
                (prev_len, part_buf.len())
            };

            if !session.rows.iter().any(|r| r.id == id) {
                append_assistant_chunk(session, &id, "", seq);
            }
            let suffix = session
                .rows
                .iter()
                .find(|r| r.id == id)
                .and_then(|first| {
                    if first.reasoning.len() == prev_part_len {
                        Some(chunk.to_owned())
                    } else if first.reasoning.len() < new_part_len {
                        session
                            .part_reasonings
                            .get(&id)
                            .and_then(|part_buf| part_buf.strip_prefix(first.reasoning.as_str()))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    } else {
                        None
                    }
                });
            if let Some(s) = suffix {
                if let Some(first) = session.rows.iter_mut().find(|r| r.id == id) {
                    first.reasoning.push_str(&s);
                }
            }
        }
        _ => {}
    }
}

fn apply_context_activated(session: &mut Session, d: &Value) {
    sync_history_rows(session);
    let reason = d["reason"].as_str().unwrap_or("");
    let cut = parse_seq(d.get("through_seq"));

    if let Some(ids) = d["active_message_ids"].as_array() {
        let active_set: HashSet<&str> = ids.iter().filter_map(Value::as_str).collect();
        if reason == "skeletal_handoff" {
            for row in &session.rows {
                if row.kind != "tool" {
                    let base = base_message_id(&row.id);
                    if !active_set.contains(base) {
                        session.folded_message_ids.insert(base.to_owned());
                    }
                }
            }
            return;
        }

        let last_active_idx = session
            .history_rows
            .iter()
            .enumerate()
            .rev()
            .find(|(_, row)| {
                if row.kind == "tool" {
                    return false;
                }
                let base = base_message_id(&row.id);
                active_set.contains(base)
                    || (session.folded_message_ids.contains(base)
                        && cut.is_none_or(|c| {
                            session.row_seqs.get(&row.id).copied().unwrap_or(0) <= c
                        }))
            })
            .map(|(idx, _)| idx);

        let mut next_rows = Vec::new();
        for (idx, row) in session.history_rows.iter().enumerate() {
            let row_seq = session.row_seqs.get(&row.id).copied();
            let within_cut = cut.is_none_or(|c| row_seq.unwrap_or(0) <= c);
            if row.kind == "tool" {
                let keep_tool = if let Some(c) = cut {
                    row_seq.is_some_and(|sq| sq <= c)
                } else {
                    last_active_idx.is_some_and(|last| idx <= last)
                };
                if keep_tool {
                    next_rows.push(row.clone());
                }
                continue;
            }
            let base = base_message_id(&row.id);
            let keep_msg = active_set.contains(base)
                || (session.folded_message_ids.contains(base) && within_cut)
                || (reason == "rewind_squash" && row.kind == "user" && within_cut);
            if keep_msg {
                next_rows.push(row.clone());
            }
        }
        session.rows = next_rows;
        prune_message_caches(session);
    } else if reason != "skeletal_handoff" {
        if let Some(c) = cut {
            session
                .rows
                .retain(|row| session.row_seqs.get(&row.id).copied().unwrap_or(0) <= c);
            prune_message_caches(session);
        }
    }
}

fn prune_message_caches(session: &mut Session) {
    let kept: HashSet<String> = session
        .rows
        .iter()
        .filter(|r| r.kind != "tool")
        .map(|r| base_message_id(&r.id).to_owned())
        .collect();
    session.texts.retain(|id, _| kept.contains(id));
    session.part_texts.retain(|id, _| kept.contains(id));
    session.part_reasonings.retain(|id, _| kept.contains(id));
    session.part_last_step.retain(|id, _| kept.contains(id));
}

fn upsert(
    session: &mut Session,
    id: &str,
    kind: &str,
    text: &str,
    reasoning: &str,
    finalized: bool,
    seq: Option<u64>,
) {
    if let Some(sq) = seq {
        session.row_seqs.entry(id.to_owned()).or_insert(sq);
    }
    if let Some(row) = session.rows.iter_mut().find(|r| r.id == id) {
        if kind == "system_notification" || row.kind.is_empty() {
            row.kind = kind.into();
        }
        row.text.clear();
        row.text.push_str(text);
        if !reasoning.is_empty() {
            row.reasoning.clear();
            row.reasoning.push_str(reasoning);
        }
        row.finalized |= finalized;
    } else {
        session.rows.push(Row {
            id: id.into(),
            kind: kind.into(),
            text: text.into(),
            reasoning: reasoning.into(),
            finalized,
        });
    }
}

pub(super) fn s(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_owned()
}
