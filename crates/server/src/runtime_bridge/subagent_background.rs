//! Durable admission and independent cancellation for background subagents.
use super::*;
use harness_store::job_notifications::settle_background_subagent_in_tx;
pub(super) use harness_store::job_notifications::BackgroundSubagentJob as Job;

pub(super) fn failure_reason(raw: &str, model: Option<&str>, timed_out: bool, interrupted: bool) -> String {
    let lower = raw.to_ascii_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|marker| lower.contains(marker));
    let excerpt = raw.chars().take(160).collect::<String>().replace(['\r', '\n', '\t'], " ");
    let refused = harness_types::StopClass::is_safety_error(raw) || has(&["reasoning_extraction"]);
    if !interrupted && !timed_out && refused {
        let aup = lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "aup");
        let tag = if lower.contains("reasoning_extraction") {
            "reasoning_extraction"
        } else {
            lower
                .split_once("details:")
                .and_then(|(_, rest)| rest.trim_start().strip_prefix('['))
                .and_then(|rest| rest.split_once(']'))
                .map(|(tag, _)| tag)
                .filter(|tag| {
                    !tag.is_empty()
                        && tag.len() <= 40
                        && tag.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                })
                .unwrap_or(if aup { "AUP" } else { "未提供" })
        };
        let model = model.filter(|s| !s.trim().is_empty()).unwrap_or("未知");
        return format!("上游安全过滤误报（模型 {model} 拦截，细节标签 {tag}，与任务内容不一定相关）：{excerpt}");
    }
    let category = if interrupted {
        "被中断"
    } else if timed_out {
        "超时"
    } else if has(&["cancelled", "canceled", "interrupted", "已取消", "中断"]) {
        "被中断"
    } else if has(&["timeout", "timed out", "deadline exceeded", "超时"]) {
        "超时"
    } else if has(&["connection refused", "connection reset", "econnrefused", "econnreset", "broken pipe"]) {
        "传输错误"
    } else if has(&[
        "denied",
        "forbidden",
        "unauthorized",
        "permission",
        "auth required",
        "refused",
        "rejected",
        "rate limit",
        "status 401",
        "status 403",
        "status 429",
        "被拒",
        "权限",
    ]) {
        "被拒"
    } else if has(&["transport", "connection", "broken pipe", "socket", "network", "eof", "传输", "连接"]) {
        "传输错误"
    } else {
        "模型报错"
    };
    format!("{category}：{}", if excerpt.trim().is_empty() { "无更多错误详情" } else { &excerpt })
}

/// The call that answers a child.
pub(super) fn how_to_reply(child: &str) -> String {
    format!(r#"subagent(action: "send", names: ["{child}"], task: your answer)"#)
}

fn notification(job: &Job, event: &Value, output: &str, changes: usize) -> Value {
    let name =
        event["subagent_name"].as_str().map(str::to_owned).unwrap_or_else(|| sessions::legacy_child_name(&job.child));
    let task = event["task_summary"].as_str().filter(|s| !s.is_empty()).unwrap_or("未记录任务摘要");
    let status = event["status"].as_str().unwrap_or("failed");
    let error = event["failure_reason"].as_str();
    let (label, detail) = match status {
        "succeeded" => ("成功", output.trim().chars().take(200).collect::<String>()),
        "waiting" => ("在等你的回复", output.trim().chars().take(200).collect()),
        "interrupted" => ("已中断", error.unwrap_or("被中断：未记录具体原因").to_owned()),
        "paused" => ("被中断（未完成）", error.unwrap_or("换窗上限中断").to_owned()),
        _ => ("失败", error.unwrap_or("模型报错：未记录具体原因").to_owned()),
    };
    json!({
        "version":1, "job_id":job.child, "job_kind":"subagent", "status":status,
        "origin_run_id":job.origin_run, "summary":format!("子代理 {name}（{task}）{label}：{detail}"),
        "name":name, "child_id":job.child, "task_summary":task, "error":error,
        "output":output, "output_truncated":event["output_truncated"], "report_handle":event["report_handle"],
        "applied_file_changes":changes,
    })
}

pub(super) fn finish(
    job: &Job,
    dispatcher: &Dispatcher,
    state: &str,
    event: Value,
    output: &str,
    changes: usize,
    now: i64,
    exact: Option<harness_store::team::CheckTicket>,
) -> Result<bool> {
    let payload = notification(job, &event, output, changes);
    let job = job.clone();
    let state = state.to_owned();
    dispatcher.commit(move |store| {
        store
            .write_with(move |tx, _| {
                let Some(ticket) = &exact else {
                    return settle_background_subagent_in_tx(tx, &job, &state, event, payload, now);
                };
                tx.execute_batch("SAVEPOINT exact_team_settlement")?;
                harness_store::team::finish_check(tx, ticket, Some(0))?;
                let settled = settle_background_subagent_in_tx(tx, &job, &state, event, payload, now)?;
                if !settled {
                    tx.execute_batch("ROLLBACK TO exact_team_settlement")?;
                }
                tx.execute_batch("RELEASE exact_team_settlement")?;
                Ok(settled)
            })
            .map_err(Error::from)
    })
}

pub(super) fn recover(dispatcher: &Dispatcher) -> Result<()> {
    dispatcher.commit(|store| store.write_with(|tx, _| {
        let jobs = {
            let mut stmt = tx.prepare("SELECT j.id,j.session_id,COALESCE(json_extract(j.spec_json,'$.origin_run_id'),j.parent_run_id),
                json_extract(j.spec_json,'$.child_id'),json_extract(j.spec_json,'$.call_id'),s.settings_json,
                json_extract(j.spec_json,'$.usage_request_key'),
                COALESCE(json_extract(j.spec_json,'$.provider_id'),s.backend_id),
                COALESCE(json_extract(j.spec_json,'$.model_id'),s.model_id),
                COALESCE(json_extract(j.spec_json,'$.tier'),s.active_tier)
                FROM job j LEFT JOIN session s ON s.id=json_extract(j.spec_json,'$.child_id')
                WHERE j.kind='subagent' AND j.state='running' AND json_type(j.spec_json,'$.dispatch_seq')='integer'")?;
            let rows = stmt.query_map([], |r| Ok((Job {id:r.get(0)?,parent:r.get(1)?,origin_run:r.get(2)?,child:r.get(3)?,call:r.get(4)?,team:None}, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?, r.get::<_, Option<String>>(9)?)))?;
            rows.collect::<std::result::Result<Vec<_>,_>>()?
        };
        let now = auth::now_ms();
        for (job, settings, usage_request_key, provider, model, tier) in jobs {
            let settings: Value = settings.as_deref().and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or(Value::Null);
            let task = settings["task_summary"].as_str().map(str::to_owned)
                .unwrap_or_else(|| subagent::task_summary(settings["brief"].as_str().unwrap_or("")));
            let reason = "宿主重启中断了后台子代理；可用名称或 ID 续接。";
            let event = json!({"call_id":job.call,"usage_request_key":usage_request_key,"status":"interrupted","error":reason,
                "provider":provider,"model":model,"tier":tier,
                "subagent_name":settings["subagent_name"],"task_summary":task,"failure_reason":failure_reason(reason, None, false, true)});
            let payload = notification(&job, &event, reason, 0);
            settle_background_subagent_in_tx(tx, &job, "interrupted", event, payload, now)?;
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
    pub hot: Option<Arc<subagent::api::OwnedChild>>,
    /// When this process started or took over the run.
    pub started_ms: i64,
    /// Only for a child whose CLI reads input at the start of a turn: starts its next turn.
    pub next_turn: Option<tokio::sync::mpsc::UnboundedSender<subagent::message::NextTurnInput>>,
}

impl ProviderRegistry {
    fn residents_of_job(store: &Store, lead_job: &str) -> Vec<String> {
        store
            .read_with(|db| {
                let mut q = db.prepare("SELECT child FROM team_card WHERE resident_owner_job=?1")?;
                let rows = q.query_map([lead_job], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap_or_else(|err| {
                eprintln!("could not read residents of lead job {lead_job}: {err}");
                Vec::new()
            })
    }

    pub(super) async fn stop_residents(&self, store: &Store, lead_job: &str) {
        let ids = Self::residents_of_job(store, lead_job);
        let runs: Vec<_> = {
            let live = self.subagent_runs.lock().expect("subagent runs");
            ids.iter().filter_map(|id| live.get(id).cloned()).collect()
        };
        let _ = Self::stop_live_children(runs).await;
    }

    async fn stop_live_children(runs: Vec<LiveRun>) -> Result<bool> {
        for run in &runs {
            run.cancel.cancel();
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            for run in &runs {
                run.done.cancelled().await;
            }
        })
        .await
        .map_err(|_| {
            eprintln!(
                "subagent cancellation deadline: {} still stopping",
                runs.iter().filter(|r| !r.done.is_cancelled()).count()
            );
            Error::rpc(-32006, "SUBAGENT_STOP_TIMEOUT")
        })?;
        Ok(!runs.is_empty())
    }

    /// Lifecycle operations wait for the child to stop writing before the revert/delete commits.
    pub(super) async fn cancel_subagents(&self, parent: Option<&str>, cutoff: Option<u64>) -> Result<bool> {
        self.cancel_matching_subagents(parent, cutoff, false).await
    }

    pub(super) async fn cancel_writable_subagents(&self, parent: &str) -> Result<bool> {
        self.cancel_matching_subagents(Some(parent), None, true).await
    }

    pub(super) fn has_live_subagents(&self, parent: &str) -> bool {
        !self.matching_subagents(Some(parent), None, false).is_empty()
    }

    async fn cancel_matching_subagents(
        &self,
        parent: Option<&str>,
        cutoff: Option<u64>,
        writable_only: bool,
    ) -> Result<bool> {
        let stopped = Self::stop_live_children(self.matching_subagents(parent, cutoff, writable_only)).await;
        self.messages_to_ended_children_settle().await;
        stopped
    }

    /// What became of a message to a child is written a moment after the child has ended.
    async fn messages_to_ended_children_settle(&self) {
        let unsettled = || {
            let running = self.subagent_runs.lock().expect("subagent runs");
            self.child_messages.lock().expect("child messages").iter().any(|child| !running.contains_key(child))
        };
        while unsettled() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn matching_subagents(&self, parent: Option<&str>, cutoff: Option<u64>, writable_only: bool) -> Vec<LiveRun> {
        // A lead may have finished its own turn before a background member.
        let owned_leads = parent
            .and_then(|parent| {
                let store = self.store.lock().expect("store").clone()?;
                store
                    .read_with(|db| {
                        let mut q = db.prepare(
                            "SELECT c.child FROM team_card c JOIN job j ON j.id=c.job_id
                    WHERE j.session_id=?1 AND c.kind='lead'
                    AND (?2 IS NULL OR json_extract(j.spec_json,'$.dispatch_seq')>?2)",
                        )?;
                        let rows = q.query_map((parent, cutoff), |r| r.get::<_, String>(0))?;
                        Ok(rows.collect::<std::result::Result<std::collections::HashSet<_>, _>>()?)
                    })
                    .ok()
            })
            .unwrap_or_default();
        let live = self.subagent_runs.lock().expect("subagent runs");
        let selected: std::collections::HashSet<_> = live
            .iter()
            .filter_map(|(id, run)| {
                (parent.is_none_or(|p| p == run.parent)
                    && (!writable_only || !run.readonly)
                    && cutoff.is_none_or(|seq| run.dispatch_seq.is_some_and(|start| start > seq)))
                .then_some(id.as_str())
            })
            .collect();
        // Bridge children can hold edits after their lead receives Stop or a rewind.
        // The tree only gained one layer; cancel descendants before waiting for either run.
        live.iter()
            .filter(|(id, run)| {
                selected.contains(id.as_str())
                    || ((selected.contains(run.parent.as_str()) || owned_leads.contains(&run.parent))
                        && (!writable_only || !run.readonly))
            })
            .map(|(_, run)| run.clone())
            .collect()
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn stuck_child_stop_deadline() {
    let cancel = CancellationToken::new();
    let run = LiveRun {
        parent: "p".into(),
        cancel: cancel.clone(),
        done: CancellationToken::new(),
        dispatch_seq: None,
        readonly: false,
        hot: None,
        started_ms: 0,
        next_turn: None,
    };
    assert_eq!(ProviderRegistry::stop_live_children(vec![run]).await.unwrap_err().message, "SUBAGENT_STOP_TIMEOUT");
    assert!(cancel.is_cancelled());
}

/// Asks a child of `parent` to stop, and the members of a lead with it. The answer says whether there was anything to
/// stop; it does not wait for the end.
pub(super) fn request_stop(
    registry: &ProviderRegistry,
    store: &Store,
    dispatcher: &Dispatcher,
    parent: &str,
    child: &str,
) -> Result<bool> {
    let is_owned_lead = store.read_with(|db| {
        Ok(harness_store::team::kind_for_card(db, child)? == Some(harness_store::team::TeamKind::Lead)
            && harness_store::team::owner_for_card(db, child)?.as_deref() == Some(parent))
    })?;
    // Stop also closes residents of a submitted lead whose actor already
    // exited. These standby residents have no process or keeper to stop.
    let detached = if is_owned_lead {
        let child = child.to_owned();
        let parent = parent.to_owned();
        store.write_with(move |tx, _| {
            Ok(tx.execute(
                "UPDATE team_card SET resident_owner_job=NULL WHERE resident_owner_job=(
                SELECT job_id FROM team_cards WHERE child=?1 AND owner=?2 AND kind='lead'
                  AND state IN ('succeeded','failed','uncertain') AND card_state<>'accepted')",
                (&child, &parent),
            )? > 0)
        })?
    } else {
        false
    };
    let runs = registry.subagent_runs.lock().expect("subagent runs");
    let mut requested = runs.get(child).is_some_and(|run| {
        if run.parent != parent {
            return false;
        }
        run.cancel.cancel();
        true
    });
    if is_owned_lead {
        for member in runs.values().filter(|member| member.parent == child) {
            member.cancel.cancel();
            requested = true;
        }
    }
    drop(runs);
    // A child that waits for an answer has no run, but its daemons go on.
    requested |= registry.end_daemons_dispatched_by(store, parent, Some(child), None)?;
    if detached {
        observe_event(dispatcher, parent, "team.changed", None, json!({}), None, auth::now_ms());
        requested = true;
    }
    Ok(requested)
}

impl RuntimeService {
    pub fn session_stop_subagent(&self, params: Value) -> Result<Value> {
        let parent = params["session_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(Error::invalid)?;
        let child = params["subagent_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(Error::invalid)?;
        let requested = request_stop(&self.registry, &self.store, &self.dispatcher, parent, child)?;
        Ok(json!({"status":if requested { "requested" } else { "already_terminal" }}))
    }
}
