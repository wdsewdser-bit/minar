//! session.get: the state of one session with its context use, and on request its messages or its tower.

use super::*;

impl RuntimeService {
    pub fn session_get(&self, params: Value) -> Result<Value> {
        Ok(self.session_get_with_cache_activity(params)?.0)
    }

    pub(in crate::runtime_bridge) fn session_get_with_cache_activity(
        &self,
        params: Value,
    ) -> Result<(Value, Option<i64>)> {
        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let include = params.get("include").and_then(Value::as_str).unwrap_or("summary");
        if include != "summary" && include != "timeline" && include != "tower" {
            return Err(Error::invalid());
        }
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100).min(500);

        let sid_q = session_id.clone();
        let mut resp: Value = self
            .store
            .read_with(move |c| {
                let mut q = c.prepare(
                    "SELECT s.id, s.workspace_id, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id,
                            s.current_thinking, s.features_json, s.state, s.created_at_ms, s.updated_at_ms, st.last_seq, json_extract(s.policy_json,'$.policy_id'),
                            COALESCE((SELECT e.at_ms FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), s.updated_at_ms) AS last_active_at_ms,
                            (SELECT COUNT(*) FROM session ch WHERE ch.parent_session_id = s.id AND ch.state <> 'deleted') AS subagent_count,
                            COALESCE(json_type(s.settings_json,'$.ultra')='true',0) AS ultra,
                            json_extract(s.settings_json,'$.origin') AS origin
                     FROM session s JOIN stream st ON st.id = s.id
                     WHERE s.id = ?1 AND s.state <> 'deleted'",
                )?;
                let mut r = q.query([&sid_q])?;
                Ok(if let Some(row) = r.next()? {
                    let features: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
                    let state: String = row.get(9)?;
                    let last_seq: i64 = row.get(12)?;
                    let subagent_count: i64 = row.get(15)?;
                    Some(json!({
                        "summary": {
                            "session_id": row.get::<_, String>(0)?,
                            "workspace_id": row.get::<_, String>(1)?,
                            "title": row.get::<_, String>(2)?,
                            "baseline_tier": row.get::<_, String>(3)?,
                            "active_tier": row.get::<_, String>(4)?,
                            "backend": row.get::<_, String>(5)?,
                            "model": row.get::<_, String>(6)?,
                            "policy_id": row.get::<_,Option<String>>(13)?.unwrap_or_else(||"default".into()),
                            "thinking": row.get::<_, String>(7)?,
                            "features": features,
                            "archived": state == "archived",
                            "state": state,
                            "created_at_ms": row.get::<_, i64>(10)?,
                            "updated_at_ms": row.get::<_, i64>(11)?,
                            "last_active_at_ms": row.get::<_, i64>(14)?,
                            "subagent_count": subagent_count,
                            "ultra": row.get::<_, bool>(16)?,
                            "origin": row.get::<_, Option<String>>(17)?,
                        },
                        "view_revision": last_seq.to_string(),
                    }))
                } else {
                    None
                })
            })?
            .ok_or_else(Error::not_found)?;

        // 用同一个 seq 切点投影摘要和记忆塔 / Project summary and tower at the same sequence cut.
        let cut = resp["view_revision"].as_str().ok_or_else(Error::internal).and_then(decimal)?;
        resp["summary"][session_constraint::KEY] =
            json!(session_constraint::load(&self.store, &session_id, Some(cut))?);
        let context = harness_runtime::reconstruct_session_context_up_to(
            &self.store,
            &SessionId::new(&session_id),
            Some(cut),
            None,
        )
        .map_err(runtime_rpc_error)?;
        let backend = resp["summary"]["backend"].as_str().unwrap_or("");
        let model = resp["summary"]["model"].as_str().unwrap_or("");
        let has_request =
            context.completed_turns > 0 || context.window_messages.iter().any(|m| m.role == Role::Assistant);
        let mut observed_at_ms = resp["summary"]["last_active_at_ms"].clone();
        resp["context_usage"] = if let Some((tokens, at_ms)) =
            context_usage::last_reported_usage(&self.store, &session_id, backend, model, Some(cut))?
        {
            observed_at_ms = json!(at_ms);
            self.registry.context_usage_value(backend, model, tokens, "reported_canonical")
        } else if let Some(usage) = context.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
            self.registry.context_usage_value(backend, model, usage.total_input_tokens, "reported_canonical")
        } else if has_request {
            let estimated = context_usage::local_context_estimate(
                &self.store,
                &session_id,
                backend,
                model,
                Some(cut),
                &context.window_messages,
            )?;
            self.registry.context_usage_value(backend, model, estimated, "local_estimated")
        } else {
            self.registry.empty_context_usage_value(backend, model)
        };
        resp["context_usage"]["observed_at_ms"] = observed_at_ms;
        resp["active_checkpoint_id"] = json!(context.active_checkpoint_id);
        if include == "tower" {
            let features = self.load_features("session", &session_id)?;
            let mut engine = harness_runtime::TowerEngine::from_snapshot(
                ContextAssemblyConfig::default(),
                context.tower_state.clone(),
            );
            let rendered = engine.rebuild_sealed_layer3(&features, &context.window_messages);
            resp["tower_summary"] =
                build_tower_summary_value(&context.tower_state, json!(rendered), json!(engine.tower_budget()));
            resp["checkpoints"] = json!(context.checkpoints);
        }
        if include == "timeline" {
            resp["messages"] = json!(context.window_messages.iter().rev().take(limit as usize).collect::<Vec<_>>().into_iter().rev().map(|m| json!({
                "message_id": m.id, "role": m.role, "seq": m.seq.to_string(), "text": message_text(m), "complete": m.complete,
                "actual_model":m.native_items.iter().rev().find(|i|i.kind=="actual_model").and_then(|i|i.payload["model"].as_str()),
                "selected_model":match &m.source {Provenance::Model{model_id,..}=>Some(model_id.as_str()),_=>None},
                "backend":m.native_items.iter().find(|i|i.kind=="token_usage").map(|i|i.backend.as_str()),
                "raw_thinking_tokens":m.native_items.iter().rev().find(|i|i.kind=="token_usage").and_then(|i|i.payload["reasoning_tokens"].as_u64()),
                "reasoning":m.blocks.iter().filter_map(|b|if let Block::Reasoning{text,..}=b {Some(text.as_str())}else{None}).collect::<Vec<_>>().join("\n")
            })).collect::<Vec<_>>());
        }

        if let Some(id) = resp["summary"]["backend"].as_str().map(str::to_owned) {
            resp["summary"]["selection_status"] = json!(self.registry.selection_status(&id));
        }
        if let Some(messages) = resp["messages"].as_array_mut() {
            for message in messages {
                crate::message_projection::project_message(&self.store, &session_id, message)?;
            }
        }
        resp["auto_tier_selection"] = json!(auto_selection::load(&self.store, &session_id));
        resp["summary"]["auto_tier_selection"] = resp["auto_tier_selection"].clone();
        fit_session_get_response_budget(&mut resp, harness_types::rpc::MAX_WS_FRAME_BYTES.saturating_sub(65_536));
        Ok((resp, context.last_cache_activity_ms))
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
            *s = truncate_utf8_with_suffix(
                s,
                max_str_bytes,
                "
... [truncated for RPC frame limit]",
            );
            truncated = true;
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                if let Value::String(s) = v {
                    if s.len() > max_str_bytes {
                        *s = truncate_utf8_with_suffix(
                            s,
                            max_str_bytes,
                            "
... [truncated for RPC frame limit]",
                        );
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

/// Ensure `session.get` replies always fit within the WebSocket RPC frame budget.
fn fit_session_get_response_budget(resp: &mut Value, max_bytes: usize) {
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
    // 5. Guard timeline responses with huge message text/reasoning as well.
    if serialized_len(resp) > max_bytes {
        let mut dropped = 0usize;
        let mut original_total = 0usize;
        if let Some(msgs) = resp.get_mut("messages").and_then(Value::as_array_mut) {
            original_total = msgs.len();
            for msg in msgs.iter_mut() {
                for field in ["reasoning", "text"] {
                    if let Some(s) = msg.get(field).and_then(Value::as_str).map(str::to_owned) {
                        if s.len() > 32_768 {
                            msg[field] = json!(truncate_utf8_with_suffix(
                                &s,
                                32_768,
                                "
... [truncated for RPC frame limit]"
                            ));
                        }
                    }
                }
            }
        }
        while serialized_len(resp) > max_bytes {
            let can_pop = resp.get("messages").and_then(Value::as_array).is_some_and(|a| a.len() > 1);
            if !can_pop {
                break;
            }
            if let Some(msgs) = resp.get_mut("messages").and_then(Value::as_array_mut) {
                msgs.remove(0);
                dropped += 1;
            }
        }
        if dropped > 0 {
            resp["messages_truncated"] = json!(true);
            resp["messages_total"] = json!(original_total);
        }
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
        fit_session_get_response_budget(&mut resp, harness_types::rpc::MAX_WS_FRAME_BYTES - 65_536);
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(
            serialized.len() < harness_types::rpc::MAX_WS_FRAME_BYTES,
            "expected < MAX_WS_FRAME_BYTES, got {}",
            serialized.len()
        );
        assert_eq!(resp["tower_summary"]["recent_skeletal_history"].as_array().unwrap().len(), 400);
        assert_eq!(resp["tower_summary"]["epoch_id"], "epoch-1");
    }
}
