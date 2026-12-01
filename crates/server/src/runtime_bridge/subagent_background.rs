//! Durable admission and independent cancellation for background subagents.
use super::*;
use harness_store::job_notifications::settle_background_subagent_in_tx;
pub(super) use harness_store::job_notifications::BackgroundSubagentJob as Job;

pub(super) fn finish(job: &Job, dispatcher: &Dispatcher, state: &str, event: Value, result: &ToolExecResult, now: i64) -> Result<bool> {
    let job = job.clone();
    let payload = json!({
        "version":1, "job_id":job.child, "job_kind":"subagent", "status":state,
        "origin_run_id":job.origin_run, "summary":format!("子代理 {}：{state}", job.child),
        "output": result.output, "applied_file_changes":result.applied_file_changes,
    });
    let state = state.to_owned();
    dispatcher.commit(move |store| store.write_with(move |tx, _| {
        settle_background_subagent_in_tx(tx, &job, &state, event, payload, now)
    }).map_err(Error::from))
}

pub(super) fn recover(dispatcher: &Dispatcher) -> Result<()> {
    dispatcher.commit(|store| store.write_with(|tx, _| {
        let jobs = {
            let mut stmt = tx.prepare("SELECT id,session_id,COALESCE(json_extract(spec_json,'$.origin_run_id'),parent_run_id),json_extract(spec_json,'$.child_id'),json_extract(spec_json,'$.call_id')
                FROM job WHERE kind='subagent' AND state='running' AND json_type(spec_json,'$.dispatch_seq')='integer'")?;
            let rows = stmt.query_map([], |r| Ok(Job {id:r.get(0)?,parent:r.get(1)?,origin_run:r.get(2)?,child:r.get(3)?,call:r.get(4)?}))?;
            rows.collect::<std::result::Result<Vec<_>,_>>()?
        };
        let now = auth::now_ms();
        for job in jobs {
            let reason = "宿主重启中断了后台子代理；可用此 subagent_id 续接。";
            let payload = json!({"version":1,"job_id":job.child,"job_kind":"subagent","status":"interrupted",
                "origin_run_id":job.origin_run,"summary":reason,"output":format!("{reason} [subagent_id: {}]",job.child)});
            settle_background_subagent_in_tx(tx, &job, "interrupted", json!({"call_id":job.call,"error":reason}), payload, now)?;
        }
        Ok(())
    }).map_err(Error::from))
}

#[derive(Clone)]
pub(super) struct LiveRun {
    pub parent: String,
    pub cancel: CancellationToken,
    pub done: CancellationToken,
    pub dispatch_seq: Option<u64>,
    pub readonly: bool,
}

impl ProviderRegistry {
    /// Lifecycle operations wait for the child to stop writing before the revert/delete commits.
    pub(super) async fn cancel_subagents(&self, parent: Option<&str>, cutoff: Option<u64>) -> bool {
        self.cancel_matching_subagents(parent, cutoff, false).await
    }

    pub(super) async fn cancel_writable_subagents(&self, parent: &str) -> bool {
        self.cancel_matching_subagents(Some(parent), None, true).await
    }

    async fn cancel_matching_subagents(&self, parent: Option<&str>, cutoff: Option<u64>, writable_only: bool) -> bool {
        let runs: Vec<_> = self.subagent_runs.lock().expect("subagent runs").values().filter(|run| {
            parent.is_none_or(|p| p == run.parent)
                && (!writable_only || !run.readonly)
                && cutoff.is_none_or(|seq| run.dispatch_seq.is_some_and(|start| start > seq))
        }).cloned().collect();
        for run in &runs { run.cancel.cancel(); }
        for run in &runs { run.done.cancelled().await; }
        !runs.is_empty()
    }
}

impl RuntimeService {
    pub fn session_stop_subagent(&self, params: Value) -> Result<Value> {
        let parent = params["session_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(Error::invalid)?;
        let child = params["subagent_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(Error::invalid)?;
        let runs = self.registry.subagent_runs.lock().expect("subagent runs");
        let requested = runs.get(child).is_some_and(|run| {
            if run.parent != parent { return false; }
            run.cancel.cancel();
            true
        });
        Ok(json!({"status":if requested { "requested" } else { "already_terminal" }}))
    }
}
