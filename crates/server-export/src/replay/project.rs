//! The form of a stored event that a client gets.

use super::*;
use harness_providers::claude_bridge::normalize_claude_model;
use harness_types::{Block, HarnessFeatures, Message, NoteTag, Provenance, Role};
use rusqlite::OptionalExtension;

/// The logical numbers of a session. The evidence of a note is checked against them.
///
/// Reading them walks the whole stream, which takes over 100 ms in a large session, and every answer with notes needs
/// them. So a replay reads them once.
pub(super) struct NoteSeqs {
    sid: String,
    through: u64,
    all: BTreeSet<u64>,
}

/// Cuts a finished message down until it fits into a page, and returns the size of the event.
///
/// A message that is too large must still be delivered, or the subscriber stays at the same place for ever. The reasoning
/// is cut first, then the text. The client reads both in full with message.content. If that is not enough, the optional
/// fields go.
pub fn bound_message(event: &mut Value) -> Result<usize> {
    const LIMIT: usize = PAGE_BYTES - 2048;
    const PREVIEW_CHARS: usize = 1024;
    let mut size = serde_json::to_vec(event)?.len();
    if event["type"] != "message.finalized" || !event["data"]["content_ref"].is_object() {
        return Ok(size);
    }
    for (field, flag) in [("reasoning", "reasoning_deferred"), ("text", "content_deferred")] {
        if size <= LIMIT {
            return Ok(size);
        }
        let Some(full) = event["data"][field].as_str() else { continue };
        let Some((end, _)) = full.char_indices().nth(PREVIEW_CHARS) else { continue };
        event["data"][field] = json!(full[..end]);
        event["data"][flag] = json!(true);
        size = serde_json::to_vec(event)?.len();
    }
    for field in ["note_diagnostics", "note_attribute_diagnostics", "parts", "notification", "attachments"] {
        if size <= LIMIT {
            break;
        }
        if event["data"].as_object_mut().and_then(|data| data.remove(field)).is_some() {
            size = serde_json::to_vec(event)?.len();
        }
    }
    Ok(size)
}

/// Model names that older versions wrote, as the bridge knows them now.
fn current_model_names(kind: &str, data: &mut Value) {
    if kind == "session.created" && data["backend"] == "claude-bridge" {
        if let Some(id) = data["model"].as_str() {
            data["model"] = json!(normalize_claude_model(id));
        }
    }
    for pointer in ["/explicit_model", "/patch/explicit_model"] {
        let Some(value) = data.pointer_mut(pointer) else { continue };
        if let Some(id) = value.as_str().and_then(|id| id.strip_prefix("claude-bridge/")) {
            *value = json!(format!("claude-bridge/{}", normalize_claude_model(id)));
        }
    }
}

fn joined<'a>(message: &'a Message, text: impl FnMut(&'a Block) -> Option<&'a str>) -> String {
    message.blocks.iter().filter_map(text).collect::<Vec<_>>().join("\n")
}

/// What a stored message says about its model, its tokens and who wrote it.
fn describe(message: &Message, data: &mut Value) {
    let native = |kind: &str| message.native_items.iter().rev().find(|item| item.kind == kind);
    if let Some(usage) = native("token_usage") {
        data["raw_thinking_tokens"] = usage.payload["reasoning_tokens"].clone();
        data["backend"] = json!(usage.backend);
    }
    data["reasoning"] = json!(joined(message, |block| match block {
        Block::Reasoning { text, .. } => Some(text),
        _ => None,
    }));
    if let Provenance::Model { model_id, .. } = &message.source {
        data["selected_model"] = json!(model_id);
    }
    if let Some(model) = native("actual_model").and_then(|item| item.payload["model"].as_str()) {
        data["actual_model"] = json!(model);
    }
    if let Some(item) = native("job_notification") {
        data["role"] = json!("system_notification");
        data["notification"] = item.payload.clone();
    } else if message.source == Provenance::CoreSynthetic
        && !message.blocks.is_empty()
        && message.blocks.iter().all(|block| matches!(block, Block::HarnessNote { .. }))
    {
        data["role"] = json!("harness_note");
    }
}

/// What is wrong with the attributes of a note, as codes that the page explains.
fn attribute_problems(note: &NoteTag) -> impl Iterator<Item = &'static str> {
    let kind = match note.kind.as_str() {
        "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice" => None,
        _ => Some("INVALID_NOTE_KIND"),
    };
    let status = match note.status.as_deref() {
        None | Some("todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence") => None,
        Some("completed") => Some("NORMALIZED_NOTE_STATUS"),
        Some(_) => Some("INVALID_NOTE_STATUS"),
    };
    kind.into_iter().chain(status)
}

impl Dispatcher {
    /// The numbers of a session up to `through`. The rows of a stream cover numbers that follow each other, so the part of
    /// the whole stream up to `through` is the same as a read up to there.
    fn note_seqs(&self, cache: &mut Option<NoteSeqs>, sid: &str, through: u64) -> Result<BTreeSet<u64>> {
        if !cache.as_ref().is_some_and(|known| known.sid == sid && known.through >= through) {
            let all = self.store.read_with(|c| part_packing::session_seqs(c, sid, u64::MAX))?;
            let covered = all.last().copied().unwrap_or(0);
            if covered < through {
                return Ok(self.store.read_with(|c| part_packing::session_seqs(c, sid, through))?);
            }
            *cache = Some(NoteSeqs { sid: sid.to_owned(), through: covered, all });
        }
        Ok(cache.as_ref().expect("note seqs cached").all.range(..=through).copied().collect())
    }

    /// One event that is not part of a page.
    pub fn project_event(&self, event: &mut Value) -> Result<()> {
        let renamed = message_projection::renamed_messages(&self.store, std::slice::from_ref(event))?;
        self.project_event_with(event, &renamed, &mut None)
    }

    pub(super) fn project_event_with(
        &self,
        event: &mut Value,
        renamed: &HashMap<String, String>,
        note_seqs: &mut Option<NoteSeqs>,
    ) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or("").to_owned();
        let data = &mut event["data"];
        prefetch_contract::project(&kind, data);
        current_model_names(&kind, data);
        if let Some(id) = data["message_id"].as_str().and_then(|id| renamed.get(id)) {
            data["message_id"] = json!(id);
        }
        match kind.as_str() {
            "input.enqueued" => message_projection::project_input(&self.store, data),
            "context.activated" => self.load_active_messages(data),
            "run.finished" => self.load_quota_reading(event),
            "message.finalized" => {
                self.load_message(event, note_seqs)?;
                let session = event["stream_id"].as_str().unwrap_or("").to_owned();
                message_projection::project_message(&self.store, &session, &mut event["data"])
            }
            _ => Ok(()),
        }
    }

    /// The body of a message is a blob. The event has only its hash.
    fn load_message(&self, event: &mut Value, note_seqs: &mut Option<NoteSeqs>) -> Result<()> {
        let Some(hash) = event["data"]["content_ref"]["blake3"].as_str() else { return Ok(()) };
        let Some(bytes) = self.store.get_blob(hash)? else { return Ok(()) };
        let Ok(message) = serde_json::from_slice::<Message>(&bytes) else {
            event["data"]["text"] = json!(text_decode::decode_text(&bytes));
            return Ok(());
        };
        describe(&message, &mut event["data"]);
        let text = joined(&message, |block| match block {
            Block::Text { text } | Block::SystemSquash { summary: text, .. } => Some(text),
            _ => None,
        });
        if message.role != Role::Assistant || message.extracted_notes.is_empty() {
            event["data"]["text"] = json!(text);
            return Ok(());
        }
        let session = event["stream_id"].as_str().unwrap_or("");
        let through = event["seq"].as_str().and_then(|seq| seq.parse().ok()).unwrap_or(0);
        let known = self.note_seqs(note_seqs, session, through)?;
        let parsed = harness_context::extract_notes_with_seqs(&text, &HarnessFeatures::ultra_saver(), &known);
        let data = &mut event["data"];
        data["text"] = json!(parsed.cleaned_text);
        data["note_diagnostics"] = json!(parsed.diagnostics);
        data["note_attribute_diagnostics"] =
            json!(parsed.notes.iter().flat_map(attribute_problems).collect::<Vec<_>>());
        Ok(())
    }

    /// The reading of the quota at the end of a run. It comes after the event, so it is stored on its own.
    fn load_quota_reading(&self, event: &mut Value) -> Result<()> {
        let (Some(session), Some(run)) = (event["stream_id"].as_str(), event["run_id"].as_str()) else {
            return Ok(());
        };
        let reading: Option<String> = self.store.read_with(|c| {
            let mut statement =
                c.prepare_cached("SELECT data_json FROM run_quota_end WHERE session_id=?1 AND run_id=?2")?;
            Ok(statement.query_row((session, run), |row| row.get(0)).optional()?)
        })?;
        if let Some(reading) = reading.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) {
            event["data"]["quota_reading"] = reading;
        }
        Ok(())
    }

    fn load_active_messages(&self, data: &mut Value) -> Result<()> {
        let Some(hash) = data["context_spec_ref"]["blake3"].as_str() else { return Ok(()) };
        let Some(bytes) = self.store.get_blob(hash)? else { return Ok(()) };
        let spec: harness_runtime::ContextSpecPayload = serde_json::from_slice(&bytes)?;
        let active: Vec<&str> = spec.active_messages.iter().map(|message| message.id.as_str()).collect();
        data["active_message_ids"] = json!(active);
        if let Some(seq) = spec.through_seq {
            data["through_seq"] = json!(seq.to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_cut_until_it_fits_and_its_size_is_known() {
        let long = "长".repeat(PAGE_BYTES / 3);
        let names: Vec<_> = (0..9000).map(|n| json!({"name": format!("attachment number {n}.txt")})).collect();
        let cut = |data: Value| {
            let mut event = json!({"type": "message.finalized", "data": data});
            let size = bound_message(&mut event).unwrap();
            assert_eq!(size, event.to_string().len());
            (size, event["data"].take())
        };
        let (_, short) = cut(json!({"content_ref": {}, "text": "short", "attachments": []}));
        assert_eq!(short, json!({"content_ref": {}, "text": "short", "attachments": []}));

        let (_, thought) = cut(json!({"content_ref": {}, "text": "short", "reasoning": long}));
        assert_eq!((&thought["text"], &thought["reasoning_deferred"]), (&json!("short"), &json!(true)));
        assert_eq!(thought["reasoning"].as_str().unwrap().chars().count(), 1024);

        let (size, full) = cut(json!({"content_ref": {}, "text": long, "reasoning": long, "attachments": names}));
        assert!(size < PAGE_BYTES);
        assert_eq!((&full["content_deferred"], full.get("attachments")), (&json!(true), None));

        // Without a stored body the client could not read the rest, so nothing is cut.
        let (size, inline) = cut(json!({"text": long}));
        assert!(size > PAGE_BYTES && inline.get("content_deferred").is_none());
    }
}
