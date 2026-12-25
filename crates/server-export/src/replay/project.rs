//! The form of a stored event that a client gets.

use super::*;

/// 校验笔记证据要用会话的全部逻辑序号。读一次要走完整条流，大会话上百毫秒，
/// 而回放里每条带笔记的助手消息都要用，所以一次回放只读一次。
/// Validating note evidence needs every logical seq of the session. Reading them walks the
/// whole stream, over a hundred milliseconds on a large session, and every replayed assistant
/// message with notes needs them, so one replay reads them once.
pub struct NoteSeqs {
    sid: String,
    through: u64,
    all: BTreeSet<u64>,
}

/// 单条超大消息也必须能送达，否则游标原地不动、整个订阅报废。先截思考，再截正文，
/// 全文由 message.content 分块读取；仍超限时丢弃可选字段。
/// A single oversized message must still be delivered or the cursor never advances. Defer
/// reasoning first, then text (both readable through message.content), then drop optional fields.
pub fn bound_message(event: &mut Value) -> Result<()> {
    const LIMIT: usize = PAGE_BYTES - 2048;
    const PREVIEW_CHARS: usize = 1024;
    if event["type"] != "message.finalized" || !event["data"]["content_ref"].is_object() {
        return Ok(());
    }
    for (field, flag) in [("reasoning", "reasoning_deferred"), ("text", "content_deferred")] {
        if serde_json::to_vec(event)?.len() <= LIMIT {
            return Ok(());
        }
        let Some(full) = event["data"][field].as_str() else { continue };
        if full.chars().nth(PREVIEW_CHARS).is_none() {
            continue;
        }
        let preview: String = full.chars().take(PREVIEW_CHARS).collect();
        event["data"][field] = json!(preview);
        event["data"][flag] = json!(true);
    }
    for field in ["note_diagnostics", "note_attribute_diagnostics", "parts", "notification", "attachments"] {
        if serde_json::to_vec(event)?.len() <= LIMIT {
            break;
        }
        if let Some(data) = event["data"].as_object_mut() {
            data.remove(field);
        }
    }
    Ok(())
}

/// Historical/reconnected clients get the persisted turn quota reading with the terminal event.
pub fn project_run_quota_end(store: &Store, event: &mut Value) {
    let (Some(sid), Some(run)) = (event["stream_id"].as_str(), event["run_id"].as_str()) else {
        return;
    };
    let raw: Option<String> = store
        .read_with(|c| {
            Ok(c.query_row("SELECT data_json FROM run_quota_end WHERE session_id=?1 AND run_id=?2", (sid, run), |r| {
                r.get(0)
            })
            .ok())
        })
        .ok()
        .flatten();
    if let Some(data) = raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        event["data"]["quota_reading"] = data;
    }
}

impl Dispatcher {
    /// 不可变 Blob 引用投影（在线与重连共用）/ Immutable blob projection shared by live and replay.
    /// 截至 through 的会话逻辑序号。缓存里是整条流的序号，取其中不超过 through 的部分，
    /// 与直接按 through 读出来的集合相同：各行覆盖的序号区间互不重叠且按序排列。
    /// The session's logical seqs up to `through`. The cache holds the whole stream; its part at
    /// or below `through` equals a direct read, because rows cover disjoint, ordered seq ranges.
    pub(super) fn note_seqs(&self, cache: &mut Option<NoteSeqs>, sid: &str, through: u64) -> Result<BTreeSet<u64>> {
        if !cache.as_ref().is_some_and(|c| c.sid == sid && c.through >= through) {
            let all = self.store.read_with(|c| part_packing::session_seqs(c, sid, u64::MAX))?;
            let covered = all.last().copied().unwrap_or(0);
            if covered < through {
                return Ok(self.store.read_with(|c| part_packing::session_seqs(c, sid, through))?);
            }
            *cache = Some(NoteSeqs { sid: sid.to_owned(), through: covered, all });
        }
        Ok(cache.as_ref().expect("note seqs cached").all.range(..=through).copied().collect())
    }

    pub fn project_event(&self, event: &mut Value) -> Result<()> {
        self.project_event_with(event, &mut None, None)
    }

    pub(super) fn project_event_with(
        &self,
        event: &mut Value,
        note_seqs: &mut Option<NoteSeqs>,
        mut batch_cache: Option<&mut message_projection::ProjectionBatchCache>,
    ) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or("").to_owned();
        prefetch_contract::project(&kind, &mut event["data"]);
        if kind == "session.created" && event["data"]["backend"] == "claude-bridge" {
            if let Some(id) = event["data"]["model"].as_str() {
                event["data"]["model"] = json!(harness_providers::claude_bridge::normalize_claude_model(id));
            }
        }
        for pointer in ["/data/explicit_model", "/data/patch/explicit_model"] {
            if let Some(id) =
                event.pointer(pointer).and_then(Value::as_str).and_then(|id| id.strip_prefix("claude-bridge/"))
            {
                let canonical =
                    format!("claude-bridge/{}", harness_providers::claude_bridge::normalize_claude_model(id));
                if let Some(value) = event.pointer_mut(pointer) {
                    *value = json!(canonical);
                }
            }
        }
        if let Some(id) = event["data"]["message_id"].as_str() {
            let canonical: Option<String> = match batch_cache.as_deref_mut() {
                Some(cache) => cache.resolve_alias(&self.store, id)?,
                None => self.store.read_with(|c| {
                    let mut q = c.prepare_cached("SELECT canonical_id FROM message_alias WHERE duplicate_id=?1")?;
                    let mut rows = q.query([id])?;
                    Ok(if let Some(r) = rows.next()? { Some(r.get(0)?) } else { None })
                })?,
            };
            if let Some(id) = canonical {
                event["data"]["message_id"] = json!(id);
            }
        }
        if kind == "input.enqueued" {
            message_projection::project_input(&self.store, &mut event["data"])?;
        }
        if kind == "run.finished" {
            project_run_quota_end(&self.store, event);
        }
        if kind == "message.finalized" {
            if let Some(hash) = event["data"]["content_ref"]["blake3"].as_str() {
                if let Some(bytes) = self.store.get_blob(hash)? {
                    if let Ok(message) = serde_json::from_slice::<harness_types::Message>(&bytes) {
                        if let Some(usage) = message.native_items.iter().rev().find(|i| i.kind == "token_usage") {
                            event["data"]["raw_thinking_tokens"] = usage.payload["reasoning_tokens"].clone();
                            event["data"]["backend"] = json!(usage.backend);
                        }
                        event["data"]["reasoning"] = json!(message
                            .blocks
                            .iter()
                            .filter_map(|b| if let harness_types::Block::Reasoning { text, .. } = b {
                                Some(text.as_str())
                            } else {
                                None
                            })
                            .collect::<Vec<_>>()
                            .join("\n"));
                        if let harness_types::Provenance::Model { model_id, .. } = &message.source {
                            event["data"]["selected_model"] = json!(model_id);
                        }
                        if let Some(model) = message
                            .native_items
                            .iter()
                            .rev()
                            .find(|i| i.kind == "actual_model")
                            .and_then(|i| i.payload["model"].as_str())
                        {
                            event["data"]["actual_model"] = json!(model);
                        }
                        if let Some(item) = message.native_items.iter().rev().find(|i| i.kind == "job_notification") {
                            event["data"]["role"] = json!("system_notification");
                            event["data"]["notification"] = item.payload.clone();
                        } else if message.source == harness_types::Provenance::CoreSynthetic
                            && !message.blocks.is_empty()
                            && message.blocks.iter().all(|b| matches!(b, harness_types::Block::HarnessNote { .. }))
                        {
                            event["data"]["role"] = json!("harness_note");
                        }
                        let text = message
                            .blocks
                            .iter()
                            .filter_map(|b| match b {
                                harness_types::Block::Text { text } => Some(text.as_str()),
                                harness_types::Block::SystemSquash { summary, .. } => Some(summary.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        if message.role == harness_types::Role::Assistant && !message.extracted_notes.is_empty() {
                            let sid = event["stream_id"].as_str().unwrap_or("");
                            let through = event["seq"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                            let valid = self.note_seqs(note_seqs, sid, through)?;
                            let parsed = harness_context::extract_notes_with_seqs(
                                &text,
                                &harness_types::HarnessFeatures::ultra_saver(),
                                &valid,
                            );
                            event["data"]["text"] = json!(parsed.cleaned_text);
                            event["data"]["note_diagnostics"] = json!(parsed.diagnostics);
                            let mut attrs = Vec::new();
                            for note in parsed.notes {
                                if !matches!(
                                    note.kind.as_str(),
                                    "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice"
                                ) {
                                    attrs.push("INVALID_NOTE_KIND");
                                }
                                if note.status.as_deref() == Some("completed") {
                                    attrs.push("NORMALIZED_NOTE_STATUS");
                                } else if note.status.as_deref().is_some_and(|s| {
                                    !matches!(
                                        s,
                                        "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence"
                                    )
                                }) {
                                    attrs.push("INVALID_NOTE_STATUS");
                                }
                            }
                            event["data"]["note_attribute_diagnostics"] = json!(attrs);
                        } else {
                            event["data"]["text"] = json!(text);
                        }
                    } else {
                        event["data"]["text"] = json!(text_decode::decode_text(&bytes));
                    }
                }
            }
        }
        if kind == "message.finalized" {
            let sid = event["stream_id"].as_str().unwrap_or("").to_owned();
            match batch_cache {
                Some(cache) => {
                    message_projection::project_message_cached(&self.store, &sid, &mut event["data"], cache)?
                }
                None => message_projection::project_message(&self.store, &sid, &mut event["data"])?,
            }
        }
        if kind == "context.activated" {
            if let Some(hash) = event["data"]["context_spec_ref"]["blake3"].as_str() {
                if let Some(bytes) = self.store.get_blob(hash)? {
                    let spec: harness_runtime::ContextSpecPayload = serde_json::from_slice(&bytes)?;
                    event["data"]["active_message_ids"] =
                        json!(spec.active_messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>());
                    if let Some(seq) = spec.through_seq {
                        event["data"]["through_seq"] = json!(seq.to_string());
                    }
                }
            }
        }
        Ok(())
    }
}
