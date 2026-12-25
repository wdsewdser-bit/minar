//! The events of the log, applied to the sessions.

use super::{message_id, seq, Session, State, GLOBAL, NOTICE};
use crate::client::string;
use serde_json::Value;

impl State {
    /// Applies an event. Returns false when it came before: the log and the live stream can both carry it.
    pub fn event(&mut self, event: &Value) -> bool {
        let id = string(event, "event_id");
        if !id.is_empty() && !self.seen.insert(id) {
            return false;
        }
        let stream = event["stream_id"].as_str().unwrap_or("");
        let data = &event["data"];
        match event["type"].as_str().unwrap_or("") {
            "session.deleted" => {
                let deleted = data["session_id"].as_str().filter(|id| !id.is_empty()).unwrap_or(stream);
                if !matches!(deleted, "" | GLOBAL) {
                    self.remove_session(deleted);
                }
            }
            "session.listed" if stream == GLOBAL => self.list_session(data),
            _ if stream == GLOBAL => {}
            kind => self.session(stream).event(kind, event),
        }
        true
    }

    fn list_session(&mut self, data: &Value) {
        let id = string(data, "session_id");
        if id.is_empty() || id == GLOBAL {
            return;
        }
        let session = self.session(&id);
        if session.title.is_empty() {
            session.title = string(data, "title");
        }
        if !self.order.contains(&id) {
            self.order.insert(0, id);
        }
    }
}

impl Session {
    fn event(&mut self, kind: &str, event: &Value) {
        let data = &event["data"];
        let seq = seq(&event["seq"]);
        match kind {
            "session.created" => {
                self.title = string(data, "title");
                self.model = string(data, "model");
                self.thinking = string(data, "thinking");
                self.tier = string(data, "baseline_tier");
            }
            "session.changed" => self.change(&data["patch"]),
            "run.started" => {
                self.run = Some(string(data, "run_id"));
                self.model = string(data, "model");
                self.thinking = string(data, "thinking");
                self.tier = string(data, "tier");
            }
            "run.finished" => {
                if self.run.as_deref() == event["run_id"].as_str().or_else(|| data["run_id"].as_str()) {
                    self.run = None;
                }
            }
            "input.enqueued" => {
                let kind = if data["role"] == NOTICE { NOTICE } else { "user" };
                self.set_row(&message_id(data), kind, &string(data, "text"), true, seq);
            }
            "message.part" => self.message_part(data, seq),
            "message.finalized" => self.message_finalized(data, seq),
            "tool.state" => {
                let text = format!("{} [{}]", string(data, "name"), string(data, "state"));
                self.set_row(&format!("tool:{}", string(data, "call_id")), "tool", &text, false, seq);
            }
            "permission.requested" => {
                self.approvals.insert(string(data, "permission_id"), data.clone());
            }
            "permission.resolved" => {
                self.approvals.remove(&string(data, "permission_id"));
            }
            "context.activated" => self.activate_context(data),
            _ => {}
        }
    }

    fn change(&mut self, patch: &Value) {
        for (field, target) in [
            ("title", &mut self.title),
            ("thinking", &mut self.thinking),
            ("baseline_tier", &mut self.tier),
            ("explicit_model", &mut self.model),
        ] {
            if let Some(value) = patch[field].as_str() {
                value.clone_into(target);
            }
        }
        if let Some(archived) = patch["archived"].as_bool() {
            self.archived = archived;
        }
    }

    fn message_finalized(&mut self, data: &Value, seq: Option<u64>) {
        let id = message_id(data);
        let text = string(data, "text");
        match data["role"].as_str().unwrap_or("") {
            role @ ("user" | NOTICE) => self.set_row(&id, role, &text, true, seq),
            "assistant" => {
                let mut reasoning = string(data, "reasoning");
                if data["reasoning_deferred"] == true {
                    if !reasoning.is_empty() {
                        reasoning.push('\n');
                    }
                    reasoning.push_str("(long reasoning, only its start is shown)");
                }
                // The start of a long text is no reason to take back what is already on the screen.
                if data["content_deferred"] != true || self.shown_length(&id) <= text.len() {
                    self.set_text(&id, &text, true, seq);
                }
                self.set_reasoning(&id, &reasoning);
                self.finish_message(&id);
            }
            _ => {}
        }
    }
}
