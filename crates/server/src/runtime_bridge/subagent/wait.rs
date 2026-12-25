//! Waiting for subagents that already run.

use super::*;

/// The children that the caller means, by name or ID.
pub(super) fn child_names(input: &Value) -> std::result::Result<Vec<String>, String> {
    match input.get("names") {
        None => Ok(Vec::new()),
        Some(names) => serde_json::from_value(names.clone())
            .map_err(|_| "INVALID_ARGUMENT: names must be an array of child names".to_owned()),
    }
}

pub(super) fn find_child<'a>(children: &'a [Value], name: &str) -> std::result::Result<&'a Value, String> {
    let named = |child: &&Value| {
        child["child_id"] == *name || child["name"].as_str().is_some_and(|known| known.eq_ignore_ascii_case(name))
    };
    children.iter().find(named).ok_or_else(|| format!("INVALID_ARGUMENT: unknown child {name}"))
}

impl SessionToolRunner {
    pub(in crate::runtime_bridge) fn child_wait_runner(&self, enabled: bool) -> Option<Self> {
        (enabled && (!self.is_subagent || self.api_child.as_ref().is_some_and(|child| child.team_lead)))
            .then(|| self.clone())
    }

    pub(in crate::runtime_bridge) async fn child_results(
        &self,
        input: &Value,
        cancel: &CancellationToken,
        keeper: Option<(&keeper_run_code::KeeperCallback<'_>, &SessionRunCodeHost)>,
    ) -> std::result::Result<(Value, usize), String> {
        let waiting = input["action"] == "wait";
        let names = if waiting { child_names(input)? } else { Vec::new() };
        let any = match input.get("mode").filter(|_| waiting) {
            None => true,
            Some(v) if v == "any" => true,
            Some(v) if v == "all" => false,
            _ => return Err("INVALID_ARGUMENT: mode must be any or all".into()),
        };
        const MAX_WAIT_TIMEOUT_MS: u64 = 3_600_000;
        let timeout = match input.get("timeout_ms") {
            None => 30_000,
            Some(v) => v
                .as_u64()
                .ok_or("INVALID_ARGUMENT: timeout_ms must be a non-negative integer")?
                .min(MAX_WAIT_TIMEOUT_MS),
        };
        let start = tokio::time::Instant::now();
        let registry = self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade);
        let (mut selected, timeout) = keeper
            .and_then(|(k, _)| k.child_selection())
            .map(|(sel, ms)| (sel, ms.min(MAX_WAIT_TIMEOUT_MS)))
            .unwrap_or_else(|| (Vec::new(), timeout));
        let mut drift_backoff_ms = 20u64;
        loop {
            if cancel.is_cancelled() {
                return Err("CANCELLED".into());
            }
            let (store, runs, parent) = (self.store.clone(), registry.clone(), self.session_id.clone());
            let mut children = off_worker(move || sessions::list_subagents(&store, runs.as_deref(), &parent, None))
                .await
                .map_err(|e| e.to_string())?;
            if waiting {
                // Freeze the default set so old, already delivered reports cannot satisfy a new wait-any.
                if selected.is_empty() {
                    for name in &names {
                        let child = find_child(&children, name)?;
                        if child["status"] == "running" || child["result_pending"] == true {
                            selected.push(child["child_id"].clone());
                        }
                    }
                    if names.is_empty() {
                        selected.extend(
                            children
                                .iter()
                                .filter(|c| c["status"] == "running" || c["result_pending"] == true)
                                .map(|c| c["child_id"].clone()),
                        );
                    }
                }
                children.retain(|c| selected.contains(&c["child_id"]));
            }
            let running = children.iter().filter(|c| c["status"] == "running").count();
            let ready = running == 0 || (any && running < children.len());
            let remaining = Duration::from_millis(timeout).saturating_sub(start.elapsed());
            if waiting && !ready && !remaining.is_zero() {
                // The completion is persisted before the live slot is removed. If the
                // child finished during the snapshot (or DB has a stale running row not in
                // memory), wait with bounded backoff instead of spinning 100% CPU on SQLite.
                let done = registry
                    .as_ref()
                    .map(|registry| {
                        let live = registry.subagent_runs.lock().expect("subagent runs");
                        children
                            .iter()
                            .filter(|c| c["status"] == "running")
                            .filter_map(|c| live.get(c["child_id"].as_str()?).map(|run| run.done.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if done.len() != running {
                    let poll_delay = remaining.min(Duration::from_millis(drift_backoff_ms));
                    drift_backoff_ms = (drift_backoff_ms.saturating_mul(2)).min(500);
                    if done.is_empty() {
                        tokio::select! {
                            _ = cancel.cancelled() => (),
                            _ = tokio::time::sleep(poll_delay) => (),
                        }
                    } else {
                        tokio::select! {
                            _ = cancel.cancelled() => (),
                            _ = tokio::time::sleep(poll_delay) => (),
                            _ = futures_util::future::select_all(done.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin)) => (),
                        }
                    }
                    continue;
                }
                drift_backoff_ms = 20;
                let wait = async {
                    tokio::select! {
                        _ = cancel.cancelled() => (),
                        _ = tokio::time::sleep(remaining) => (),
                        _ = futures_util::future::select_all(done.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin)) => (),
                    }
                };
                if let Some((k, host)) = keeper {
                    k.wait_children(host, &selected, remaining, wait).await?;
                } else {
                    wait.await;
                }
                continue;
            }
            let mut receipts = Vec::new();
            let mut items = Vec::new();
            for child in children {
                let mut item = json!({"name":child["name"], "child_id":child["child_id"], "status":child["status"],
                    "task_summary":child["task_summary"], "last_activity_at_ms":child["last_activity_at_ms"],
                    "failure_reason":child["failure_reason"], "resumable":child["resumable"]});
                if (waiting || child["result_pending"] == true)
                    && child["status"] != "running"
                    && !child["report"].is_null()
                {
                    item["report"] = child["report"].clone();
                    if let Some(id) = child["receipt_id"].as_str() {
                        receipts.push((id.to_owned(), child["changes"].as_u64().unwrap_or(0) as usize));
                    }
                }
                items.push(item);
            }
            let mut result = json!({"items":items});
            if waiting {
                result["timed_out"] = json!(!ready);
            }
            let changes = if receipts.is_empty() {
                0
            } else {
                let store = self.store.clone();
                let delivered = off_worker(move || {
                    store.write_with(move |tx, _| {
                        let mut changes = 0;
                        for (id, count) in receipts {
                            if harness_store::mark_job_notification_delivered_in_tx(tx, &id, auth::now_ms())? {
                                changes += count;
                            }
                        }
                        Ok(changes)
                    })
                });
                delivered.await.map_err(|e| e.to_string())?
            };
            return Ok((result, changes));
        }
    }

    pub(in crate::runtime_bridge) fn hot_child_wait_ref(&self, call: &CallId) -> Option<Value> {
        // Only explicitly supervised foreground calls can outlive their HTTP waiter.
        if !self.hot_child_replies.lock().unwrap().contains_key(call.as_str()) {
            return None;
        }
        let registry = self.subagent_registry.as_ref()?.upgrade()?;
        registry
            .hot_foreground_id(&self.session_id, call)
            .map(|child| json!({"kind":"child","call_id":call,"child_id":child}))
    }

    pub(in crate::runtime_bridge) fn restore_hot_child_wait(
        &self,
        call: &CallId,
        wait: &Value,
    ) -> std::result::Result<(), String> {
        if wait["kind"] != "child"
            || wait["call_id"] != call.as_str()
            || !self.hot_child_replies.lock().unwrap().contains_key(call.as_str())
        {
            return Err("no original child wait for this callback".into());
        }
        Ok(())
    }

    pub(super) async fn foreground_child_wait(
        &self,
        call: CallId,
        input: Value,
        cancel: CancellationToken,
    ) -> ToolExecResult {
        let (tx, mut rx, fresh) = {
            let mut replies = self.hot_child_replies.lock().unwrap();
            match replies.entry(call.to_string()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    e.insert(tx.clone());
                    (tx, rx, true)
                }
                std::collections::hash_map::Entry::Occupied(e) => (e.get().clone(), e.get().subscribe(), false),
            }
        };
        if fresh {
            let parent = self.clone();
            let id = call.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let result = parent.execute_subagent(id, input, cancel).await;
                tx.send_replace(Some(result));
            });
        }
        let completed = async { rx.wait_for(Option::is_some).await.ok().and_then(|v| v.clone()) };
        tokio::pin!(completed);
        let result = tokio::select! {
            result=&mut completed=>result,
            _=cancel.cancelled()=>{
                if let Some(reg)=self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade) {
                    if let Some(id)=reg.hot_foreground_id(&self.session_id,&call) {
                        if let Some(run)=reg.subagent_runs.lock().unwrap().get(&id) {run.cancel.cancel();}
                    }
                }
                completed.await
            }
        };
        self.hot_child_replies.lock().unwrap().remove(call.as_str());
        result.unwrap_or_else(|| subagent_error("child result was not available; dispatch was not repeated"))
    }
}
