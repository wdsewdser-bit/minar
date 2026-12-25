//! What a child says to the session that dispatched it: a question that it waits for, or a message while it goes on.

use super::message::Message;
use super::*;

pub(in crate::runtime_bridge) const ASKED: &str =
    "Passed on. Your run ends here; the answer arrives as the next message.";
const TOLD: &str = "Passed on. Go on with your task; an answer, if there is one, arrives as a message.";
const NOT_A_CHILD: &str =
    "INVALID_ARGUMENT: ask_parent is for subagents, and you are the main session. Ask the user instead.";
/// A lead has no turn for notices: it reads the reports of its members between its own turns.
const PARENT_IS_A_LEAD: &str =
    "Your lead reads only what your runs end with. Use mode pause, or put this into your report.";
const UNREACHABLE: &str = "The session that dispatched you cannot be reached. Put this into your report.";

/// The name of a child, whether its parent is a child too, and the run of the parent that a message belongs to: a child
/// in the background belongs to the run that dispatched it, any other to the run its parent is in.
const SENDER_SQL: &str = "SELECT json_extract(c.settings_json,'$.subagent_name'), p.parent_session_id IS NOT NULL,
        COALESCE(
            (SELECT json_extract(j.spec_json,'$.origin_run_id') FROM job j
             WHERE j.session_id=p.id AND j.kind='subagent' AND j.state='running'
               AND json_extract(j.spec_json,'$.child_id')=c.id),
            (SELECT r.id FROM run r WHERE r.session_id=p.id ORDER BY r.started_at_ms DESC, r.rowid DESC LIMIT 1))
    FROM session c JOIN session p ON p.id=c.parent_session_id WHERE c.id=?1";

/// The text, and whether the child waits for the answer.
fn question(input: &Value) -> std::result::Result<(&str, bool), &'static str> {
    let known = |key: &String| matches!(key.as_str(), "text" | "mode" | "rationale");
    if input.as_object().is_some_and(|fields| !fields.keys().all(known)) {
        return Err("ask_parent accepts only text and mode");
    }
    let text = input["text"].as_str().map(str::trim).filter(|text| !text.is_empty());
    let text = text.ok_or("ask_parent requires a non-empty text")?;
    match (&input["mode"], input["mode"].as_str()) {
        (Value::Null, _) | (_, Some("pause")) => Ok((text, true)),
        (_, Some("continue")) => Ok((text, false)),
        _ => Err("mode must be pause or continue"),
    }
}

impl SessionToolRunner {
    /// Runs `ask_parent`. A pause ends the run through the note of its result, like a blocker, and the settlement makes
    /// the question the report of the child.
    pub(in crate::runtime_bridge) async fn ask_parent(self, call: CallId, input: Value) -> ToolExecResult {
        if !self.is_subagent {
            return ToolExecResult::failed(NOT_A_CHILD);
        }
        // Off the runtime worker: the card and the message are written to the database.
        off_worker(move || {
            let (text, waits) = match question(&input) {
                Ok(question) => question,
                Err(error) => return ToolExecResult::failed(format!("INVALID_ARGUMENT: {error}")),
            };
            let effect = self.effect_class("ask_parent", &input);
            let card = |state: &str, details: Value| self.tool_card(&call, "ask_parent", effect, state, details);
            let mode = if waits { "pause" } else { "continue" };
            card("running", json!({"started_at_ms": auth::now_ms(), "arguments": {"text": text, "mode": mode}}));
            let result = if waits {
                ToolExecResult::ok_readonly(ASKED).with_harness_note("ask_parent", text)
            } else {
                self.tell_parent(&call, text)
                    .map_or_else(ToolExecResult::failed, |()| ToolExecResult::ok_readonly(TOLD))
            };
            if result.is_error {
                card("failed", json!({"error": result.output}));
            } else {
                card("completed", json!({"output": result.output}));
            }
            result
        })
        .await
    }

    /// Gives the parent a message in a turn of its own, while the child goes on.
    fn tell_parent(&self, call: &CallId, text: &str) -> std::result::Result<(), String> {
        let registry = self.parent_registry.as_ref().and_then(std::sync::Weak::upgrade).ok_or(UNREACHABLE)?;
        let (child, parent) = (self.tool_event_session_id(), self.permission_session());
        let sender = self.store.read_with(|db| {
            Ok(db.query_row(SENDER_SQL, [child], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?, row.get::<_, Option<String>>(2)?))
            })?)
        });
        let (name, parent_is_a_child, origin_run) = sender.map_err(|error| error.to_string())?;
        if parent_is_a_child {
            return Err(PARENT_IS_A_LEAD.into());
        }
        let message = Message {
            id: Message::new_id(),
            call: call.to_string(),
            parent: parent.to_owned(),
            origin_run,
            child: child.to_owned(),
            name: name.unwrap_or_else(|| sessions::legacy_child_name(child)),
            text: text.to_owned(),
        };
        let excerpt: String = text.chars().take(200).collect();
        let summary = format!("Subagent {} reports (it goes on working): {excerpt}", message.name);
        message.notify_parent(&self.store, &registry, "reported", summary).map_err(|error| error.to_string())?;
        message.record(&self.dispatcher, "to_parent", "delivered", None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_has_a_text_and_one_of_two_modes() {
        assert_eq!(question(&json!({"text": " Which file? "})), Ok(("Which file?", true)));
        assert_eq!(question(&json!({"text": "x", "mode": null, "rationale": "why"})), Ok(("x", true)));
        assert_eq!(question(&json!({"text": "x", "mode": "pause"})), Ok(("x", true)));
        assert_eq!(question(&json!({"text": "x", "mode": "continue"})), Ok(("x", false)));
        for wrong in [
            json!({}),
            json!({"text": 42}),
            json!({"text": " "}),
            json!({"text": "x", "mode": "later"}),
            json!({"text": "x", "mode": 1}),
            json!({"text": "x", "to": "user"}),
        ] {
            assert!(question(&wrong).is_err(), "{wrong}");
        }
    }
}
