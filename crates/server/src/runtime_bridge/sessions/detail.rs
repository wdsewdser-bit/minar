//! session.get: the state of one session with its context use, and on request its messages or its tower.

use super::*;
use harness_runtime::ReconstructedSessionContext;
use rusqlite::OptionalExtension;

/// What a reply may weigh. The rest of a frame is for the envelope and the notes about what was cut.
const REPLY_BYTES: usize = harness_types::rpc::MAX_WS_FRAME_BYTES - 65_536;

impl RuntimeService {
    pub fn session_get(&self, params: Value) -> Result<Value> {
        Ok(self.session_get_with_cache_activity(params)?.0)
    }

    pub(in crate::runtime_bridge) fn session_get_with_cache_activity(
        &self,
        params: Value,
    ) -> Result<(Value, Option<i64>)> {
        let sid = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        let include = params.get("include").and_then(Value::as_str).unwrap_or("summary");
        // Lifetime polling never reconstructs the potentially huge active context.
        if include == "lifetime_usage" {
            let reply = self.store.read_with(|c| {
                let tx = c.unchecked_transaction()?;
                let cut: Option<u64> = tx.query_row(
                    "SELECT st.last_seq FROM session s JOIN stream st ON st.id=s.id WHERE s.id=?1 AND s.state<>'deleted'",
                    [sid], |r| r.get(0),
                ).optional()?;
                let cut = cut.ok_or_else(|| harness_store::StoreError::NotFound { entity: "session", id: sid.into() })?;
                Ok(json!({"view_revision":cut.to_string(),"lifetime_usage":lifetime_usage::read(&tx,sid)?}))
            })?;
            return Ok((reply, None));
        }
        if !matches!(include, "summary" | "timeline" | "tower") {
            return Err(Error::invalid());
        }
        let (mut summary, cut) = self.session_summary(sid)?;
        // Everything else is read as of the same event as the summary.
        summary[session_constraint::KEY] = json!(session_constraint::load(&self.store, sid, Some(cut))?);
        let context =
            harness_runtime::reconstruct_session_context_up_to(&self.store, &SessionId::new(sid), Some(cut), None)
                .map_err(runtime_rpc_error)?;
        let mut reply = json!({
            "view_revision": cut.to_string(),
            "context_usage": self.context_use(sid, &summary, cut, &context)?,
            "active_checkpoint_id": context.active_checkpoint_id,
            "auto_tier_selection": summary["auto_tier_selection"],
            "summary": summary,
        });
        if params["include_lifetime_usage"] == true {
            reply["lifetime_usage"] = self.store.read_with(|c| lifetime_usage::read(c, sid))?;
        }
        match include {
            "tower" => {
                reply["tower_summary"] = self.tower_summary(sid, &context)?;
                reply["checkpoints"] = json!(context.checkpoints);
            }
            "timeline" => {
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100).min(500) as usize;
                let first = context.window_messages.len().saturating_sub(limit);
                let shown = context.window_messages[first..].iter();
                reply["messages"] = shown.map(|m| self.timeline_message(sid, m)).collect::<Result<_>>()?;
            }
            _ => {}
        }
        fit_reply(&mut reply, REPLY_BYTES);
        Ok((reply, context.last_cache_activity_ms))
    }

    /// The row of a session as the page shows it, and the number of its last event.
    fn session_summary(&self, sid: &str) -> Result<(Value, u64)> {
        let found = self.store.read_with(|c| {
            let row = c
                .prepare_cached(
                    "SELECT s.id, s.workspace_id, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id,
                        s.current_thinking, s.features_json, s.state, s.created_at_ms, s.updated_at_ms, st.last_seq,
                        json_extract(s.policy_json,'$.policy_id'),
                        COALESCE((SELECT e.at_ms FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1),
                            s.updated_at_ms),
                        (SELECT COUNT(*) FROM session ch WHERE ch.parent_session_id = s.id AND ch.state <> 'deleted'),
                        COALESCE(json_type(s.settings_json,'$.ultra')='true',0),
                        json_extract(s.settings_json,'$.origin')
                 FROM session s JOIN stream st ON st.id = s.id
                 WHERE s.id = ?1 AND s.state <> 'deleted'",
                )?
                .query_row([sid], |row| {
                    let state: String = row.get(9)?;
                    let summary = json!({
                        "session_id": row.get::<_, String>(0)?,
                        "workspace_id": row.get::<_, String>(1)?,
                        "title": row.get::<_, String>(2)?,
                        "baseline_tier": row.get::<_, String>(3)?,
                        "active_tier": row.get::<_, String>(4)?,
                        "backend": row.get::<_, String>(5)?,
                        "model": row.get::<_, String>(6)?,
                        "policy_id": row.get::<_, Option<String>>(13)?.unwrap_or_else(|| "default".into()),
                        "thinking": row.get::<_, String>(7)?,
                        "archived": state == "archived",
                        "state": state,
                        "created_at_ms": row.get::<_, i64>(10)?,
                        "updated_at_ms": row.get::<_, i64>(11)?,
                        "last_active_at_ms": row.get::<_, i64>(14)?,
                        "subagent_count": row.get::<_, i64>(15)?,
                        "ultra": row.get::<_, bool>(16)?,
                        "origin": row.get::<_, Option<String>>(17)?,
                    });
                    Ok((summary, row.get::<_, String>(8)?, row.get::<_, i64>(12)?))
                })
                .optional()?;
            Ok(row)
        })?;
        let (mut summary, features, last_seq) = found.ok_or_else(Error::not_found)?;
        summary["features"] = serde_json::from_str(&features)?;
        summary["selection_status"] =
            json!(self.registry.selection_status(summary["backend"].as_str().unwrap_or_default()));
        summary["auto_tier_selection"] = json!(auto_selection::load(&self.store, sid));
        Ok((summary, last_seq as u64))
    }

    /// How full the context is: as the provider last reported it, or counted here.
    fn context_use(
        &self,
        sid: &str,
        summary: &Value,
        cut: u64,
        context: &ReconstructedSessionContext,
    ) -> Result<Value> {
        let backend = summary["backend"].as_str().unwrap_or("");
        let model = summary["model"].as_str().unwrap_or("");
        let window = &context.window_messages;
        let reported = context_usage::last_reported_usage(&self.store, sid, backend, model, Some(cut))?;
        let observed_at_ms = reported.map_or_else(|| summary["last_active_at_ms"].clone(), |(_, at_ms)| json!(at_ms));
        let stored = context.last_canonical_input_usage.as_ref().map(|usage| usage.total_input_tokens);
        let mut usage = if let Some(tokens) = reported.map(|(tokens, _)| tokens).or(stored.filter(|tokens| *tokens > 0))
        {
            self.registry.context_usage_value(backend, model, tokens, "reported_canonical")
        } else if context.completed_turns > 0 || window.iter().any(|m| m.role == Role::Assistant) {
            let estimated = context_usage::local_context_estimate(&self.store, sid, backend, model, Some(cut), window)?;
            self.registry.context_usage_value(backend, model, estimated, "local_estimated")
        } else {
            self.registry.empty_context_usage_value(backend, model)
        };
        usage["observed_at_ms"] = observed_at_ms;
        usage["epoch_no"] = json!(context.tower_state.epoch_no);
        Ok(usage)
    }

    fn tower_summary(&self, sid: &str, context: &ReconstructedSessionContext) -> Result<Value> {
        let features = self.load_features("session", sid)?;
        let tower = context.tower_state.clone();
        let mut engine = harness_runtime::TowerEngine::from_snapshot(ContextAssemblyConfig::default(), tower);
        let rendered = engine.rebuild_sealed_layer3(&features, &context.window_messages);
        Ok(build_tower_summary_value(&context.tower_state, json!(rendered), json!(engine.tower_budget())))
    }

    fn timeline_message(&self, sid: &str, m: &Message) -> Result<Value> {
        let last_item = |kind: &str| m.native_items.iter().rev().find(|item| item.kind == kind);
        let reasoning = m.blocks.iter().filter_map(|block| match block {
            Block::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let mut message = json!({
            "message_id": m.id,
            "role": m.role,
            "seq": m.seq.to_string(),
            "text": message_text(m),
            "complete": m.complete,
            "actual_model": last_item("actual_model").and_then(|item| item.payload["model"].as_str()),
            "selected_model": match &m.source {
                Provenance::Model { model_id, .. } => Some(model_id.as_str()),
                _ => None,
            },
            "backend": m.native_items.iter().find(|item| item.kind == "token_usage").map(|item| item.backend.as_str()),
            "raw_thinking_tokens": last_item("token_usage").and_then(|item| item.payload["reasoning_tokens"].as_u64()),
            "reasoning": reasoning.collect::<Vec<_>>().join("\n"),
        });
        // One indexed read per message. The batch cache of a replay would read the parts of the whole session.
        crate::message_projection::project_message(&self.store, sid, &mut message)?;
        Ok(message)
    }
}

/// Build a compact read-only projection of TowerStateSnapshot for session.get(include="tower").
/// Compacts `recent_skeletal_history` to lightweight metadata rows (preserving exact array
/// length for UI digests) and drops large internal-only fields like `legacy_prompt_prefix`,
/// preventing multi-megabyte sessions from exceeding MAX_WS_FRAME_BYTES (RESULT_TOO_LARGE).
fn build_tower_summary_value(tower: &harness_runtime::TowerStateSnapshot, projection: Value, budget: Value) -> Value {
    let recent_history: Vec<Value> = tower
        .recent_skeletal_history
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "seq": m.seq,
                "role": m.role,
                "is_pinned": m.is_pinned,
                "block_count": m.blocks.len(),
            })
        })
        .collect();
    let mut out = json!({
        "epoch_no": tower.epoch_no,
        "epoch_id": tower.epoch_id,
        "handoff_advice_level": tower.handoff_advice_level,
        "handoff_advice_prompt": tower.handoff_advice_prompt,
        "core_ledger_summary": tower.core_ledger_summary,
        "pinned_items": tower.pinned_items,
        "notes": tower.notes,
        "hot_files": tower.hot_files,
        "chapter_cards": tower.chapter_cards,
        "recent_skeletal_history": recent_history,
        "projection": projection,
        "budget": budget,
    });
    if let Some(ref h) = tower.last_prefix_blake3 {
        out["last_prefix_blake3"] = json!(h);
    }
    if let Some(ref h) = tower.last_canonical_blake3 {
        out["last_canonical_blake3"] = json!(h);
    }
    out
}

const CUT_NOTE: &str = "\n... [truncated for RPC frame limit]";

fn truncate_utf8_with_suffix(s: &str, max_bytes: usize, suffix: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let keep = max_bytes.saturating_sub(suffix.len());
    let mut cut = keep.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&s[..cut]);
    out.push_str(suffix);
    out
}

fn serialized_len(v: &Value) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

fn trim_tower_projection_field(resp: &mut Value, max_str_bytes: usize) {
    let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(proj) = ts.get_mut("projection") else {
        return;
    };
    let mut truncated = false;
    match proj {
        Value::String(s) if s.len() > max_str_bytes => {
            *s = truncate_utf8_with_suffix(s, max_str_bytes, CUT_NOTE);
            truncated = true;
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                if let Value::String(s) = v {
                    if s.len() > max_str_bytes {
                        *s = truncate_utf8_with_suffix(s, max_str_bytes, CUT_NOTE);
                        truncated = true;
                    }
                }
            }
        }
        _ => {}
    }
    if truncated {
        ts.insert("projection_truncated".into(), json!(true));
    }
}

/// Cuts a reply down until it fits a frame: what the page needs least goes first.
fn fit_reply(resp: &mut Value, max_bytes: usize) {
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 1. Trim large tower_summary projection text if present.
    trim_tower_projection_field(resp, 65_536);
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 2. Cap recent_skeletal_history tail to 200 rows.
    if let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) {
        if let Some(arr) = ts.get_mut("recent_skeletal_history").and_then(Value::as_array_mut) {
            let total = arr.len();
            if total > 200 {
                arr.drain(..total - 200);
                ts.insert("recent_skeletal_history_total".into(), json!(total));
                ts.insert("truncated".into(), json!(true));
            }
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 3. Cap checkpoints tail to 200 rows.
    if let Some(cps) = resp.get_mut("checkpoints").and_then(Value::as_array_mut) {
        let total = cps.len();
        if total > 200 {
            cps.drain(..total - 200);
            resp["checkpoints_total"] = json!(total);
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 4. Trim tower_summary further if still oversized (e.g., thousands of notes/pins).
    trim_tower_projection_field(resp, 8_192);
    for key in ["recent_skeletal_history", "hot_files", "chapter_cards", "pinned_items", "notes"] {
        if serialized_len(resp) <= max_bytes {
            return;
        }
        if let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) {
            if let Some(arr) = ts.get_mut(key).and_then(Value::as_array_mut) {
                let total = arr.len();
                if total > 50 {
                    arr.drain(..total - 50);
                    ts.insert(format!("{key}_total"), json!(total));
                    ts.insert("truncated".into(), json!(true));
                }
            }
        }
    }
    // 5. A timeline with huge messages: cut each of them, then leave out the oldest.
    let total = serialized_len(resp);
    let Some(messages) = resp.get_mut("messages").and_then(Value::as_array_mut).filter(|_| total > max_bytes) else {
        return;
    };
    let mut over = total - max_bytes;
    for message in messages.iter_mut() {
        let before = serialized_len(message);
        for field in ["reasoning", "text"] {
            if let Some(text) = message[field].as_str().filter(|text| text.len() > 32_768) {
                message[field] = json!(truncate_utf8_with_suffix(text, 32_768, CUT_NOTE));
            }
        }
        over = over.saturating_sub(before.saturating_sub(serialized_len(message)));
    }
    let shown = messages.len();
    let mut dropped = 0;
    while over > 0 && dropped + 1 < shown {
        // With the comma after it.
        over = over.saturating_sub(serialized_len(&messages[dropped]) + 1);
        dropped += 1;
    }
    if dropped > 0 {
        messages.drain(..dropped);
        resp["messages_truncated"] = json!(true);
        resp["messages_total"] = json!(shown);
    }
}

#[cfg(test)]
mod tower_budget_tests {
    use super::*;
    use harness_types::{Block, Message, Provenance, Role};

    #[test]
    fn tower_summary_compacts_multimegabyte_skeletal_history_within_ws_limit() {
        let mut tower = harness_runtime::TowerStateSnapshot::default();
        let big_text = "x".repeat(6_000);
        for i in 0..400u64 {
            tower.recent_skeletal_history.push(Message {
                id: format!("m-{i}").into(),
                seq: i + 1,
                role: Role::Assistant,
                source: Provenance::Model { provider_id: "test".into(), model_id: "test".into(), tier: Tier::High },
                blocks: vec![Block::Text { text: big_text.clone() }],
                complete: true,
                is_pinned: i == 0,
                native_items: Vec::new(),
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                extracted_notes: Vec::new(),
            });
        }
        // Raw snapshot would exceed 2.4 MiB (> MAX_WS_FRAME_BYTES).
        assert!(serde_json::to_string(&tower).unwrap().len() > harness_types::rpc::MAX_WS_FRAME_BYTES);

        let mut resp = json!({
            "tower_summary": build_tower_summary_value(&tower, json!("rendered layer3"), json!({"used": 100})),
            "checkpoints": [],
        });
        fit_reply(&mut resp, REPLY_BYTES);
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(
            serialized.len() < harness_types::rpc::MAX_WS_FRAME_BYTES,
            "expected < MAX_WS_FRAME_BYTES, got {}",
            serialized.len()
        );
        assert_eq!(resp["tower_summary"]["recent_skeletal_history"].as_array().unwrap().len(), 400);
        assert_eq!(resp["tower_summary"]["epoch_id"], "epoch-1");
    }

    #[test]
    fn a_timeline_that_does_not_fit_a_frame_keeps_the_newest_messages() {
        let message =
            |n: usize| json!({ "message_id": n, "text": "x".repeat(40_000), "reasoning": "y".repeat(40_000) });
        let mut reply = json!({ "messages": (0..100).map(message).collect::<Vec<_>>() });
        fit_reply(&mut reply, REPLY_BYTES);

        assert!(serialized_len(&reply) <= harness_types::rpc::MAX_WS_FRAME_BYTES);
        let shown = reply["messages"].as_array().unwrap();
        assert_eq!(shown.last().unwrap()["message_id"], 99);
        let newest: Vec<_> = (100 - shown.len()..100).map(|n| json!(n)).collect();
        assert_eq!(shown.iter().map(|m| m["message_id"].clone()).collect::<Vec<_>>(), newest);
        assert_eq!((&reply["messages_truncated"], &reply["messages_total"]), (&json!(true), &json!(100)));
        assert!(shown[0]["text"].as_str().unwrap().ends_with(CUT_NOTE));
        // No more is left out than has to be.
        assert!(serialized_len(&reply) + serialized_len(&shown[0]) > REPLY_BYTES);
    }
}
