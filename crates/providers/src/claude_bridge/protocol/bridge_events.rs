//! What the bridge itself reports: its states, its warnings, a new window, the end of a turn.

use harness_types::BackendEvent;
use serde_json::Value;

use super::{captured, classify_claude_error, ClaudeStreamParser, Events, TailStripGuard, BATCH_BOUNDARY_END};

impl ClaudeStreamParser {
    pub(super) fn on_bridge_event(&mut self, frame: &Value, out: &mut Events) {
        self.note_session(&frame["session_id"]);
        let (name, data) = (frame["event"].as_str().unwrap_or(""), &frame["data"]);
        match name {
            "state_changed" => {
                let state = data["to"].as_str().or_else(|| frame["state"].as_str()).filter(|state| !state.is_empty());
                out.extend(state.map(|state| Ok(BackendEvent::StateChanged { state: state.to_owned() })));
            }
            "tail_strip_cache_check" => out.push(captured(name, data)),
            "warning" => self.on_warning(data, out),
            "window_usage" => self.usage_of_window(data, out),
            "window_handoff" => self.on_window_handoff(data, out),
            "stream_message" => self.on_message(data, out),
            "turn_completed" => self.on_turn_completed(data, out),
            "tail_stripped" => on_tail_stripped(data, out),
            "error" => on_error(data, out),
            _ => {}
        }
    }

    fn on_warning(&mut self, data: &Value, out: &mut Events) {
        let code = data["code"].as_str().unwrap_or("WARNING");
        let text = data["message"].as_str().unwrap_or("");
        match code {
            // Said once, not again for every turn of the cooldown.
            "TAIL_STRIP_CACHE_MISS_DEGRADED" if self.is_tail_strip_degraded() => return,
            "TAIL_STRIP_CACHE_MISS_DEGRADED" => {
                let guard = TailStripGuard::from_value(data.pointer("/details/tail_strip_guard"));
                self.set_tail_strip_guard(guard.unwrap_or(TailStripGuard::PERMANENT));
                self.tail_strip_degrade_reason = Some(text.to_owned());
            }
            "TAIL_STRIP_RESTORED" => {
                self.set_tail_strip_guard(TailStripGuard::RESTORED);
                self.tail_strip_degrade_reason = None;
            }
            _ => {}
        }
        out.push(warning(code, text));
    }

    /// The turn goes on in a new native session, to which no old anchor belongs.
    fn on_window_handoff(&mut self, data: &Value, out: &mut Events) {
        if data["session_id"].as_str().is_none_or(str::is_empty) {
            return;
        }
        self.note_session(&data["session_id"]);
        self.forget_anchors();
        out.push(captured("window_handoff", data));
    }

    fn on_turn_completed(&mut self, data: &Value, out: &mut Events) {
        self.note_session(&data["session_id"]);
        if let Some(uuid) = data["last_assistant_uuid"].as_str().filter(|uuid| !uuid.is_empty()) {
            self.note_assistant(uuid);
        }
        if let Some(anchor) = data["safe_rewind_anchor"].as_str().filter(|anchor| !anchor.is_empty()) {
            self.record_safe_anchor(anchor, out);
        }
        self.on_cache_check(data, out);
        self.usage_of_turn(&data["usage"], out);
        let (failed, text) = (data["is_error"] == true, data["result_text"].as_str());
        if !failed {
            self.text_of_result(text, out);
        }
        if self.emitted_finished {
            return;
        }
        let at_boundary = data["batch_boundary_end"] == true;
        if failed {
            self.fail(text.unwrap_or("Claude turn completed with is_error=true"), out);
        } else if self.pending_finished.is_none() || at_boundary {
            let reason =
                if at_boundary { BATCH_BOUNDARY_END } else { data["stop_reason"].as_str().unwrap_or("success") };
            self.finish(Some(reason), out);
        }
    }

    /// Whether the prefix cache survived the last strip of the tail.
    fn on_cache_check(&mut self, data: &Value, out: &mut Events) {
        let guard = TailStripGuard::from_value(data.get("tail_strip_guard"));
        let check = &data["cache_check"];
        if check["degrade"] == true {
            let reason = check["reason"].as_str().unwrap_or("post-strip cache_read degraded");
            if !self.is_tail_strip_degraded() {
                out.push(warning("TAIL_STRIP_CACHE_MISS_DEGRADED", reason));
            }
            self.set_tail_strip_guard(guard.unwrap_or(TailStripGuard::PERMANENT));
            self.tail_strip_degrade_reason = Some(reason.to_owned());
        }
        if let Some(guard) = guard {
            // The cooldown has to survive a new bridge process.
            self.set_tail_strip_guard(guard);
            if !guard.is_degraded() {
                self.tail_strip_degrade_reason = None;
            }
        }
    }
}

fn warning(code: &str, text: &str) -> super::Event {
    Ok(BackendEvent::Warning { message: format!("[{code}] {text}") })
}

fn on_tail_stripped(data: &Value, out: &mut Events) {
    out.push(captured("tail_stripped", data));
    if data["changed"] == true {
        let count = |key: &str| data[key].as_u64().unwrap_or(0);
        let state = format!("tail_stripped:{}:{}", count("strippedBlocks"), count("droppedEntries"));
        out.push(Ok(BackendEvent::StateChanged { state }));
    }
}

fn on_error(data: &Value, out: &mut Events) {
    let code = data["code"].as_str().unwrap_or("BRIDGE_ERROR");
    let text = data["message"].as_str().unwrap_or("Bridge error");
    out.push(match data["fatal"] == true {
        true => Err(classify_claude_error(&format!("[{code}] {text}"), true)),
        false => warning(code, text),
    });
}
