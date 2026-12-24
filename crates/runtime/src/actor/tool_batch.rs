//! Runs the tool calls of a step and books their results.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// 将工具执行产生的热文件变更合并到在线工作集并单事务落盘（不触发 Layer 3 重建，保持回合内前缀稳定）。
    /// Merge tool-produced hot-file entries into online state and persist in one tx without rebuilding Layer 3.
    pub(super) async fn record_tool_hot_files(&mut self, files: Vec<HotFileEntry>) {
        if files.is_empty() {
            return;
        }
        let Some(engine) = self.tower_engine.as_mut() else {
            return;
        };
        let touch_seq = self.next_msg_seq.max(1);
        let mut hot_files = engine.state().hot_files.clone();
        let mut merged_batch: Vec<HotFileEntry> = Vec::new();
        for mut file in files {
            if file.last_touched_seq == 0 {
                file.last_touched_seq = touch_seq;
            }
            let merged = TowerEngine::merge_hot_file_entry(&mut hot_files, file);
            TowerEngine::apply_hot_file_event(&mut merged_batch, merged);
        }
        let store = Arc::clone(&self.store);
        let session = self.session_id.clone();
        let stored =
            tokio::task::spawn_blocking(move || execute_store_upsert_hot_files(&store, &session, &merged_batch))
                .await
                .unwrap_or_else(|err| Err(RuntimeError::Store(err.to_string())));
        if let Err(err) = stored {
            eprintln!("persist tool hot files failed: {err}");
            return;
        }
        engine.state_mut().hot_files = hot_files;
    }
}

pub(super) async fn run_tool_call<T: ToolRunner>(
    runner: Arc<T>,
    run_id: &RunId,
    call_id: CallId,
    name: String,
    input: Value,
    token: CancellationToken,
    control: Arc<crate::TurnInputControl>,
) -> ToolExecResult {
    if let Some(error) = harness_types::invalid_tool_arguments(&input) {
        return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error) };
    }
    runner.execute_in_turn_controlled(run_id, call_id, name, input, token, control).await
}

/// What a call did counts, however its batch or turn ended.
pub(super) fn book_tool_effects(turn: &mut ActiveTurn, res: &mut ToolExecResult, hot_files: &mut Vec<HotFileEntry>) {
    turn.applied_file_changes += res.applied_file_changes;
    if let Some(status) = res.preflight_status {
        turn.preflight_status = Some(status);
    }
    for file in std::mem::take(&mut res.hot_files) {
        TowerEngine::merge_hot_file_entry(hot_files, file);
    }
}

/// Keep the output for the turn's outcome and return the block that answers the call.
pub(super) fn record_tool_result(
    turn: &mut ActiveTurn,
    call: CollectedToolCall,
    res: ToolExecResult,
    slump_escalation: Option<SlumpEscalation>,
) -> Block {
    turn.tool_outputs.push(ToolOutputRecord {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        output: res.output.clone(),
        is_error: res.is_error,
        slump_escalation,
    });
    Block::ToolResult {
        content: model_tool_text(&call.name, res.output),
        call_id: call.call_id,
        is_error: res.is_error,
        images: res.images,
        artifact_ref: None,
    }
}

#[test]
fn partial_receipt_prunes_only_delivered_child() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO job_notification(id,session_id,kind,payload,created_at,delivered_at) VALUES ('a','s','job.subagent','{}',1,2),('b','s','job.subagent','{}',1,NULL);")?;
        Ok(())
    }).unwrap();
    let mut req = TurnRequest::new("A</task-notification>\nB</task-notification>\nhint");
    req.job_notification_ids = vec!["a".into(), "b".into()];
    req.job_notification_meta = Some(
        serde_json::json!({"kind":"job.subagent","jobs":[{"summary":"A"},{"summary":"B","applied_file_changes":2}]}),
    );
    prune_read_reports(&store, "s", &mut req).unwrap();
    assert_eq!(req.job_notification_ids, vec!["b"]);
    assert_eq!(req.user_input, "B</task-notification>\nhint");
    assert_eq!(req.job_notification_meta.unwrap()["applied_file_changes"], 2);
}

pub(super) fn prune_read_reports(store: &Store, sid: &str, request: &mut TurnRequest) -> Result<(), RuntimeError> {
    let ids = &mut request.job_notification_ids;
    let Some(meta) = request.job_notification_meta.as_mut().filter(|m| m["kind"] == "job.subagent" && ids.len() > 1)
    else {
        return Ok(());
    };
    let keep = store.read_with(|c| harness_store::job_notifications::pending_receipt_indices(c, sid, ids))?;
    if keep.len() == ids.len() {
        return Ok(());
    }
    if keep.is_empty() {
        return Err(RuntimeError::JobWakeDeferred);
    }
    // Field bodies are escaped; only the renderer emits the closing delimiter.
    let parts: Vec<_> = request.user_input.split_inclusive("</task-notification>\n").collect();
    let jobs = meta["jobs"]
        .as_array()
        .filter(|jobs| jobs.len() == ids.len() && parts.len() >= ids.len())
        .ok_or(RuntimeError::JobWakeDeferred)?;
    let mut prompt: String = keep.iter().map(|&i| parts[i]).collect();
    prompt.push_str(&parts[ids.len()..].concat());
    let kept: Vec<_> = keep.iter().map(|&i| jobs[i].clone()).collect();
    *ids = keep.iter().map(|&i| ids[i].clone()).collect();
    let mut next = kept[0].clone();
    next["kind"] = meta["kind"].clone();
    next["created_at"] = meta["created_at"].clone();
    next["id"] = serde_json::json!(ids[0]);
    next["summary"] =
        serde_json::json!(kept.iter().filter_map(|j| j["summary"].as_str()).collect::<Vec<_>>().join(" · "));
    next["applied_file_changes"] = serde_json::json!(kept
        .iter()
        .fold(0u64, |n, j| n.saturating_add(j["applied_file_changes"].as_u64().unwrap_or_default())));
    if kept.len() > 1 {
        next["jobs"] = Value::Array(kept);
    }
    *meta = next;
    request.user_content = vec![Block::Text { text: prompt.clone() }];
    request.user_input = prompt;
    Ok(())
}
