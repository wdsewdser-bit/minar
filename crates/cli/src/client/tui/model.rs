//! Terminal-independent event projection; the same baseline/event/live-block contract as chat/web.
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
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
        tabs.get(self.section_idx).copied().unwrap_or(super::super::settings::SettingsSection::All)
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
        self.section_idx = if self.section_idx == 0 { len - 1 } else { self.section_idx - 1 };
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
    pub fn directory(&mut self, list: &Value) {
        self.order.clear();
        for item in list["items"].as_array().into_iter().flatten() {
            let id = s(item, "session_id");
            self.order.push(id.clone());
            let session = self.sessions.entry(id.clone()).or_default();
            session.id = id;
            session.title = s(item, "title");
            session.model = s(item, "model");
            session.tier = s(item, "baseline_tier");
            session.archived = item["archived"] == true;
        }
        if self
            .selected
            .as_ref()
            .is_none_or(|id| !self.order.contains(id))
        {
            let next = self.order.first().cloned();
            self.switch_selected(next);
        }
    }
    pub fn event(&mut self, event: &Value) {
        let id = s(event, "event_id");
        if !id.is_empty() && !self.seen.insert(id) {
            return;
        }
        let sid = s(event, "stream_id");
        if sid == "global" {
            return;
        }
        let session = self.sessions.entry(sid.clone()).or_insert_with(|| Session {
            id: sid,
            ..Default::default()
        });
        let d = &event["data"];
        match event["type"].as_str().unwrap_or("") {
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
                upsert(
                    session,
                    &s(d, "message_id"),
                    "user",
                    &s(d, "text"),
                    "",
                    true,
                );
            }
            "message.finalized" if d["role"] == "assistant" => {
                let mut reasoning = s(d, "reasoning");
                if d["reasoning_deferred"] == true {
                    if !reasoning.is_empty() {
                        reasoning.push('\n');
                    }
                    reasoning.push_str("（思考内容过长，仅显示开头）");
                }
                assistant(
                    session,
                    &s(d, "message_id"),
                    &s(d, "text"),
                    &reasoning,
                    true,
                );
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
        if session
            .rows
            .iter()
            .any(|r| (r.id == id || r.id.starts_with(&format!("{id}:part:"))) && r.finalized)
        {
            return;
        }
        assistant(session, id, text, reasoning, false);
    }
    pub fn switch_selected(&mut self, next: Option<String>) {
        if self.selected == next {
            return;
        }
        if let Some(prev) = self.selected.as_ref() {
            if self.input.is_empty() {
                self.drafts.remove(prev);
            } else {
                self.drafts.insert(prev.clone(), (std::mem::take(&mut self.input), self.input_cursor));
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
        if self.input_cursor < self.input.len() { self.input.remove(self.input_cursor); }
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
fn assistant(session: &mut Session, id: &str, text: &str, reasoning: &str, finalized: bool) {
    let previous = session.texts.get(id).cloned().unwrap_or_default();
    let delta = text.strip_prefix(&previous).unwrap_or(text);
    let prefix = format!("{id}:part:");
    if !delta.is_empty() || !session.rows.iter().any(|r| r.id == id) {
        if let Some(last) = session
            .rows
            .last_mut()
            .filter(|r| r.kind == "assistant" && (r.id == id || r.id.starts_with(&prefix)))
        {
            last.text.push_str(delta);
        } else {
            let row_id = if session.rows.iter().any(|r| r.id == id) {
                format!("{prefix}{}", session.rows.len())
            } else {
                id.into()
            };
            session.rows.push(Row {
                id: row_id,
                kind: "assistant".into(),
                text: delta.into(),
                reasoning: String::new(),
                finalized: false,
            });
        }
    }
    if let Some(first) = session.rows.iter_mut().find(|r| r.id == id) {
        if !reasoning.is_empty() {
            first.reasoning = reasoning.into();
        }
    }
    if finalized {
        for row in session
            .rows
            .iter_mut()
            .filter(|r| r.id == id || r.id.starts_with(&prefix))
        {
            row.finalized = true;
        }
    }
    session.texts.insert(id.into(), text.into());
}
fn upsert(
    session: &mut Session,
    id: &str,
    kind: &str,
    text: &str,
    reasoning: &str,
    finalized: bool,
) {
    if let Some(row) = session.rows.iter_mut().find(|r| r.id == id) {
        row.text = text.into();
        if !reasoning.is_empty() {
            row.reasoning = reasoning.into();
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
