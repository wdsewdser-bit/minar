//! Deliver the durable job-notification queue through the owning session actor.

use super::*;
use crate::agy_mcp::window::{AutoHandoff, AUTO_WAKE_KIND, AUTO_WAKE_PROMPT, AUTO_WAKE_VALID};
use harness_store::JobNotificationRecord;
use harness_types::{
    tiers::{ModelSelector, OverrideDuration},
    JobNotificationPayload, MessageId,
};
use rusqlite::OptionalExtension;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicU32;
use tokio::sync::mpsc;

impl RuntimeService {
    pub(super) fn resume_pending_job_notifications(&self) -> Result<()> {
        let sessions: BTreeSet<_> =
            self.store.list_undelivered_job_notifications(None)?.into_iter().map(|row| row.session_id).collect();
        for sid in sessions {
            if sessions::is_api_child(&self.store, &sid)? {
                continue;
            }
            if let Err(error) = self.ensure_session(&sid) {
                // Leave the rows pending. Opening the session later also wakes its worker.
                eprintln!("could not resume job notifications for {sid}: {error}");
            }
        }
        Ok(())
    }
}

/// Idle and busy listeners share the admission gate and in-flight receipts.
/// Dropping the session stops delivery; uncommitted rows survive shutdown/restart.
pub(super) struct NotificationWorker {
    task: tokio::task::JoinHandle<()>,
    busy_task: tokio::task::JoinHandle<()>,
    urgent_task: tokio::task::JoinHandle<()>,
    urgent: mpsc::Sender<()>,
    inflight: Arc<Mutex<BTreeSet<String>>>,
    #[cfg(test)]
    pub(super) rounds: tokio::sync::watch::Receiver<u64>,
}

impl Drop for NotificationWorker {
    fn drop(&mut self) {
        self.task.abort();
        self.busy_task.abort();
        self.urgent_task.abort();
    }
}

type Reply = oneshot::Receiver<std::result::Result<harness_runtime::TurnOutcome, RuntimeError>>;

/// Notices carried by a run adopted in a hot switch, held in flight until that run ends.
#[derive(Default)]
pub(super) struct CarriedNotices {
    inflight: Arc<Mutex<BTreeSet<String>>>,
    ids: Vec<String>,
}

impl CarriedNotices {
    /// Release the notices once the adopted run has replied.
    pub(super) fn until(self, reply: Reply) -> Reply {
        if self.ids.is_empty() {
            return reply;
        }
        let (tx, settled) = oneshot::channel();
        tokio::spawn(async move {
            let outcome = reply.await;
            drop(self);
            if let Ok(outcome) = outcome {
                let _ = tx.send(outcome);
            }
        });
        settled
    }
}

impl Drop for CarriedNotices {
    fn drop(&mut self) {
        let mut inflight = self.inflight.lock().unwrap();
        for id in &self.ids {
            inflight.remove(id);
        }
    }
}

/// Shared delivery state of one session's notification worker.
struct Drain {
    hot_drain: Arc<AtomicBool>,
    store: Store,
    dispatcher: Dispatcher,
    registry: Arc<ProviderRegistry>,
    submissions: Arc<Mutex<HashMap<String, usize>>>,
    update_gate: Arc<tokio::sync::Mutex<()>>,
    rewinding: Arc<Mutex<std::collections::HashSet<String>>>,
    sid: String,
    handle: SessionActorHandle,
    jobs: harness_tools::JobRegistry,
    features: Arc<Mutex<HarnessFeatures>>,
    /// Notification IDs admitted by either loop, or carried by an adopted run, and not yet settled.
    inflight: Arc<Mutex<BTreeSet<String>>>,
    /// A delayed re-wake for a skipped resume cue is pending (at most one per session).
    retry_armed: Arc<AtomicBool>,
    retry_attempt: AtomicU32,
}

/// Resume cues are retried until this long after creation.
const RETRY_WINDOW_MS: i64 = 30 * 60_000;

pub(super) fn backoff(attempt: u32, base_ms: u64, cap_ms: u64) -> Duration {
    Duration::from_millis(base_ms.saturating_mul(1u64 << attempt.min(16)).min(cap_ms))
}

/// 1s, 2s, 4s ... capped at 30s (shortened under test).
fn retry_delay(attempt: u32) -> Duration {
    if cfg!(test) {
        backoff(attempt, 20, 100)
    } else {
        backoff(attempt, 1_000, 30_000)
    }
}

/// Best-effort diagnosis of why admission declined a resume cue, for the server log.
fn admission_skip_reason(store: &Store, sid: &str, row: &JobNotificationRecord) -> String {
    let diag = || -> Result<String> {
        if store.read_with(|c| harness_store::job_notifications::job_wakes_paused(c, sid))? {
            return Ok("job_wake_paused".into());
        }
        if row.kind == "deploy.continue" {
            let source =
                serde_json::from_str::<Value>(&row.payload)?["source_run"].as_str().unwrap_or_default().to_owned();
            let (terminal, state, later): (Option<i64>, Option<String>, i64) = store.read_with(|c| Ok((
                c.query_row("SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished'", (sid, &source), |r| r.get(0))?,
                c.query_row("SELECT state FROM session WHERE id=?1", [sid], |r| r.get(0)).ok(),
                c.query_row("SELECT COUNT(*) FROM event WHERE stream_id=?1 AND type IN ('run.started','input.uncertain')
                    AND seq>COALESCE((SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished'),1<<60)", (sid, &source), |r| r.get(0))?,
            )))?;
            if terminal.is_none() {
                return Ok("terminal_missing".into());
            }
            let state = state.unwrap_or_default();
            if state != "idle" || later > 0 {
                return Ok(format!("not_fresh(state={state})"));
            }
        }
        Ok("route_or_quota_blocked".into())
    };
    diag().unwrap_or_else(|e| format!("unknown({e})"))
}

/// Which pending notices one delivery round may admit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The actor reported idle: everything pending.
    All,
    /// Steer-delivered notices (quota.wrap), also while a turn is running.
    Urgent,
    /// A job finished while a turn is running: only notices that follow its next tool boundary.
    Running,
}

const MID_WORK_NOTICE_HINT: &str =
    "If this arrived while other work was in progress, take it into account and continue that work.\n";

/// Why this version can never turn the notice into a turn.
fn unreadable(row: &JobNotificationRecord) -> Option<serde_json::Error> {
    if row.kind == AUTO_WAKE_KIND {
        if let Err(error) = serde_json::from_str::<AutoHandoff>(&row.payload) {
            return Some(error);
        }
    }
    serde_json::from_str::<JobNotificationPayload>(&row.payload).err()
}

/// Left in the queue, such a notice would end every round before the later ones.
fn settle_unreadable(dispatcher: &Dispatcher, row: &JobNotificationRecord, error: &serde_json::Error) {
    let (id, sid, now) = (row.id.clone(), row.session_id.clone(), auth::now_ms());
    let message = format!("notification {id} ({}) cannot be read: {error}", row.kind);
    eprintln!("{message}; session={sid}");
    let payload = json!({"code": "NOTIFICATION_UNREADABLE", "scope": "job.notification", "session_id": sid,
        "message_key": message, "retryable": false, "terminal": false});
    let settled = dispatcher.commit(move |store| {
        store.write_with(move |tx, _| {
            if harness_store::mark_job_notification_delivered_in_tx(tx, &id, now)? {
                let event = harness_store::event_log::NewEvent {
                    event_id: &format!("evt_jnotif_unreadable_{id}"),
                    stream_id: &sid,
                    kind: "error.recorded",
                    at_ms: now,
                    operation_id: None,
                    run_id: None,
                    payload: &payload,
                };
                harness_store::event_log::append_in_tx(tx, &event)?;
            }
            Ok(())
        })?;
        Ok(())
    });
    if let Err(error) = settled {
        eprintln!("could not settle notification {}: {error}", row.id);
    }
}

/// Completions, including child results, may follow the current tool batch.
pub(super) fn delivers_at_tool_boundary(kind: &str) -> bool {
    kind == "daemon" || kind.starts_with("job.")
}

impl Drain {
    fn new(
        svc: &RuntimeService,
        sid: String,
        handle: SessionActorHandle,
        jobs: harness_tools::JobRegistry,
        features: Arc<Mutex<HarnessFeatures>>,
    ) -> Self {
        Self {
            hot_drain: svc.hot_drain.clone(),
            store: svc.store.clone(),
            dispatcher: svc.dispatcher.clone(),
            registry: Arc::clone(&svc.registry),
            submissions: Arc::clone(&svc.pending_submissions),
            update_gate: Arc::clone(&svc.update_gate),
            rewinding: Arc::clone(&svc.rewinding),
            sid,
            handle,
            jobs,
            features,
            inflight: Default::default(),
            retry_armed: Default::default(),
            retry_attempt: AtomicU32::new(0),
        }
    }

    /// The undelivered notices this scope may admit, oldest first.
    fn pending(&self, scope: Scope) -> Result<Vec<JobNotificationRecord>> {
        let (store, sid) = (&self.store, &self.sid);
        let mut rows = self.jobs.with_keeper_wait_jobs(|waiting| {
            let mut rows = store.list_undelivered_job_notifications(Some(sid))?;
            // The keeper queues completion before updating the wait's watch channel.
            // Give an active (or transferred) wait first use of its result.
            rows.retain(|row| row.kind != "daemon" || !waiting(&row.id));
            Ok::<_, harness_store::StoreError>(rows)
        })?;
        // 模型已经用 job wait 或 status 读到结果、又没有文件改动要做检查点的通知：直接结清，不为它开回合。
        // A result the model already read with job wait or status, with no file changes to checkpoint, is settled without a turn.
        // A notice that does not state its file changes (a job lost to a restart) is still delivered.
        let seen: Vec<String> = {
            let inflight = self.inflight.lock().unwrap();
            rows.iter()
                .filter(|row| {
                    matches!(row.kind.as_str(), "job.bridge" | "daemon")
                        && !inflight.contains(&row.id)
                        && serde_json::from_str::<Value>(&row.payload).is_ok_and(|payload| {
                            payload["result_read"] == true
                                && (row.kind == "daemon" || payload["applied_file_changes"].as_u64() == Some(0))
                        })
                })
                .map(|row| row.id.clone())
                .collect()
        };
        if !seen.is_empty() {
            let (ids, now) = (seen.clone(), auth::now_ms());
            store.write_with(move |tx, _| {
                for id in &ids {
                    harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?;
                }
                Ok(())
            })?;
            rows.retain(|row| !seen.contains(&row.id));
        }
        rows.retain(|row| match scope {
            Scope::All => true,
            Scope::Urgent => notification_policy(&row.kind).is_some(),
            Scope::Running => delivers_at_tool_boundary(&row.kind),
        });
        rows.retain(|row| {
            let payload = serde_json::from_str::<Value>(&row.payload).unwrap_or(Value::Null);
            // A result the running turn already read does not cut that turn short.
            !(scope == Scope::Running && payload["result_read"] == true) && payload["deferred_until_user"] != true
        });
        // A quota-owned pause lets only quota.* cues wake (or ride along); job/daemon notices stay held.
        if self.store.read_with(|conn| harness_store::job_notifications::job_wake_pause_quota_owned(conn, &self.sid))? {
            rows.retain(|row| row.kind.starts_with("quota."));
        }
        // Last: a held notice is still delivered with the next user turn, which reads less of it.
        rows.retain(|row| match unreadable(row) {
            Some(error) => {
                settle_unreadable(&self.dispatcher, row, &error);
                false
            }
            None => true,
        });
        Ok(rows)
    }

    async fn round(&self, scope: Scope) -> Result<()> {
        let (store, sid) = (&self.store, &self.sid);
        if store.read_with(|conn| harness_store::job_notifications::job_wakes_paused_for_quota(conn, sid))? {
            return Ok(());
        }
        // Coalesce bursts and give an active wait first use of its child report.
        let mut rows = self.pending(scope)?;
        if rows.iter().any(|row| row.kind == "job.bridge" || (scope == Scope::Running && row.kind == "job.subagent")) {
            tokio::time::sleep(Duration::from_millis(120)).await;
            rows = self.pending(scope)?;
        }
        let mut groups = Vec::new();
        let mut finished = Vec::new();
        let mut saw_subagent = false;
        for row in rows {
            match row.kind.as_str() {
                // 结束的命令和守护进程合成一条通知、一个回合；逐条送会让积压的每一条各开一轮。
                // Finished commands and daemons share one notice and one turn; one turn each turns a backlog into as many turns.
                kind if kind != "job.subagent" && delivers_at_tool_boundary(kind) => finished.push(row),
                // Keep the position of the first subagent result, but rescan all
                // subagent results when that batch is ready to be admitted.
                "job.subagent" if saw_subagent => {}
                "job.subagent" => {
                    saw_subagent = true;
                    groups.push(vec![row]);
                }
                "quota.resume" | "deploy.continue" => groups.insert(0, vec![row]),
                _ => groups.push(vec![row]),
            }
        }
        if !finished.is_empty() {
            groups.push(finished);
        }
        // A hot-deploy or quota resume cue can be woken before its actor is idle or its source terminal is durable.
        // Nothing else is guaranteed to wake the worker again, so retry such a cue for a bounded time.
        let mut retry = false;
        for rows in groups {
            let cue = matches!(rows[0].kind.as_str(), "quota.resume" | "deploy.continue");
            let resumable = cue && auth::now_ms() - rows[0].created_at < RETRY_WINDOW_MS;
            let (cue_id, cue_kind) = (rows[0].id.clone(), rows[0].kind.clone());
            let skipped = |reason: &str| {
                if cue {
                    eprintln!("job wake skipped: session={sid} notification={cue_id} kind={cue_kind} reason={reason}");
                }
            };
            let gate = self.update_gate.lock().await;
            if self.hot_drain.load(Ordering::Acquire) || self.rewinding.lock().unwrap().contains(sid) {
                skipped(if self.hot_drain.load(Ordering::Acquire) { "hot_drain" } else { "rewinding" });
                break;
            }
            let rows: Vec<_> = if rows[0].kind == "quota.resume" {
                if !self.handle.ready_for_job_wake().await.map_err(runtime_rpc_error)? {
                    skipped("not_ready");
                    retry |= resumable;
                    continue;
                }
                let children: BTreeSet<_> = store
                    .pending_subagent_notifications(sid, auth::now_ms())?
                    .into_iter()
                    .map(|child| child.id)
                    .collect();
                let inflight = self.inflight.lock().unwrap().clone();
                let pending = self.pending(Scope::All)?;
                let Some(resume) =
                    pending.iter().find(|row| row.id == rows[0].id && !inflight.contains(&row.id)).cloned()
                else {
                    skipped("inflight_or_gone");
                    continue;
                };
                std::iter::once(resume)
                    .chain(pending.into_iter().filter(|row| {
                        !inflight.contains(&row.id)
                            && ((row.kind != "job.subagent" && delivers_at_tool_boundary(&row.kind))
                                || children.contains(&row.id))
                    }))
                    .collect()
            } else if rows[0].kind == "deploy.continue" {
                if !self.handle.ready_for_job_wake().await.map_err(runtime_rpc_error)? {
                    skipped("not_ready");
                    retry |= resumable;
                    continue;
                }
                let payload: Value = serde_json::from_str(&rows[0].payload)?;
                if self.registry.chatgpt.current_account_key().as_deref() != payload["account"].as_str() {
                    let id = rows[0].id.clone();
                    store.write_with(move |tx, _| {
                        harness_store::mark_job_notification_delivered_in_tx(tx, &id, auth::now_ms()).map(|_| ())
                    })?;
                    skipped("account_mismatch");
                    continue;
                }
                if self.inflight.lock().unwrap().contains(&rows[0].id) {
                    skipped("inflight");
                    continue;
                }
                rows
            } else if rows[0].kind == "job.subagent" {
                let children = store.pending_subagent_notifications(sid, auth::now_ms())?;
                let inflight = self.inflight.lock().unwrap();
                children.into_iter().filter(|row| !inflight.contains(&row.id)).collect()
            } else if delivers_at_tool_boundary(&rows[0].kind) {
                // Take the batch now: notices that arrived while earlier groups were delivered join it.
                let inflight = self.inflight.lock().unwrap().clone();
                self.pending(scope)?
                    .into_iter()
                    .filter(|row| {
                        row.kind != "job.subagent"
                            && delivers_at_tool_boundary(&row.kind)
                            && !inflight.contains(&row.id)
                    })
                    .collect()
            } else {
                let pending_ids: BTreeSet<_> =
                    store.list_undelivered_job_notifications(Some(sid))?.into_iter().map(|row| row.id).collect();
                let inflight = self.inflight.lock().unwrap();
                rows.into_iter().filter(|row| pending_ids.contains(&row.id) && !inflight.contains(&row.id)).collect()
            };
            if rows.is_empty() {
                continue;
            }
            let route = if rows[0].kind.starts_with("quota.") {
                let payload: Value = serde_json::from_str(&rows[0].payload)?;
                if quota_automation::stale_chatgpt_wrap(&self.registry, &payload) {
                    dismiss_rotated_quota_wrap(&self.dispatcher, sid, &rows[0].id, auth::now_ms())?;
                    continue;
                }
                if !quota_automation::route_matches(&self.registry, &payload) {
                    continue;
                }
                let text = |key: &str| payload[key].as_str().map(str::to_owned);
                if rows[0].kind == "quota.resume" {
                    // Keep the depleted account for trigger validation, but guard
                    // admission on the receiving actor's own configured route.
                    quota_automation::notification_session_route(store, sid)?.and_then(|(provider, model)| {
                        quota_automation::current_account(&self.registry, &provider, &model)
                            .map(|account| (account, provider, model))
                    })
                } else {
                    text("quota_account").map(|account| {
                        (account, text("provider_id").unwrap_or_default(), text("model_id").unwrap_or_default())
                    })
                }
            } else {
                let route = quota_automation::notification_session_route(store, sid)?.and_then(|(provider, model)| {
                    quota_automation::current_account(&self.registry, &provider, &model)
                        .map(|account| (account, provider, model))
                });
                if let Some((account, provider, model)) = &route {
                    if delivers_at_tool_boundary(&rows[0].kind)
                        && quota_automation::hold_shared_job_wake(store, sid, account, provider, model)?
                    {
                        continue;
                    }
                }
                route
            };
            let available = store.read_with(|c| {
                Ok(c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state NOT IN ('archived','deleted'))",
                    [sid],
                    |r| r.get::<_, bool>(0),
                )?)
            })?;
            if !available {
                break;
            }
            let pending = turns::PendingSubmission::new(Arc::clone(&self.submissions), sid.clone());
            let Some(request) = accept_notifications(store, &self.dispatcher, &rows, route)? else {
                if cue {
                    skipped(&admission_skip_reason(store, sid, &rows[0]));
                }
                retry |= resumable;
                continue;
            };
            let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
            self.inflight.lock().unwrap().extend(ids.iter().cloned());
            let kind = rows[0].kind.clone();
            let lead_id = rows[0].id.clone();
            let continuation = request.input_id.clone().filter(|_| kind == AUTO_WAKE_KIND);
            let submitted = submit_notification(&self.handle, request, &kind, gate).await;
            let settled = async {
                let mut outcome = match submitted? {
                    SubmitOutcome::Turn(outcome) => outcome,
                    SubmitOutcome::Settled => return Ok(()),
                    SubmitOutcome::Deferred => {
                        if kind == "job.subagent" {
                            dismiss_read_subagent_notification(&self.dispatcher, sid, &lead_id, &ids, auth::now_ms())?;
                        }
                        return Ok(());
                    }
                };
                let run_id = outcome.run_id.as_str().to_owned();
                let features = self.features.lock().expect("features").clone();
                turns::finalize_turn_outcome(
                    &self.dispatcher,
                    store,
                    &self.registry,
                    sid,
                    &run_id,
                    &features,
                    &mut outcome,
                    pending,
                    true,
                    None,
                )?;
                if let Some(input) = continuation {
                    turns::consider_auto_handoff(
                        &self.registry,
                        store,
                        &self.dispatcher,
                        &self.update_gate,
                        &self.rewinding,
                        sid,
                        &run_id,
                        &input,
                        &outcome,
                    )
                    .await;
                }
                Ok::<_, Error>(())
            }
            .await;
            {
                let mut inflight = self.inflight.lock().unwrap();
                for id in &ids {
                    inflight.remove(id);
                }
            }
            settled?;
            if store.read_with(|conn| harness_store::job_notifications::job_wakes_paused_for_quota(conn, sid))? {
                break;
            }
        }
        if retry {
            self.arm_retry();
        } else if scope == Scope::All {
            // The other scopes never see a cue, so they cannot tell that none waits.
            self.retry_attempt.store(0, Ordering::Release);
        }
        Ok(())
    }

    fn arm_retry(&self) {
        if !self.retry_armed.swap(true, Ordering::AcqRel) {
            // One pending retry per session; each skipped or failed round backs off further.
            let delay = retry_delay(self.retry_attempt.fetch_add(1, Ordering::AcqRel));
            let (jobs, armed) = (self.jobs.clone(), Arc::clone(&self.retry_armed));
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                armed.store(false, Ordering::Release);
                jobs.wake_notifications();
            });
        }
    }
}

impl NotificationWorker {
    /// Wait for cancellation to release the worker's store and actor references.
    pub(super) async fn shutdown(mut self) {
        self.task.abort();
        self.busy_task.abort();
        self.urgent_task.abort();
        let _ = (&mut self.task).await;
        let _ = (&mut self.busy_task).await;
        let _ = (&mut self.urgent_task).await;
    }

    /// A run adopted in a hot switch already carries these notices, and they stay undelivered until
    /// it ends. Queued again, they would end that run early and then start no turn of their own.
    pub(super) fn carry(&self, ids: &[String]) -> CarriedNotices {
        self.inflight.lock().unwrap().extend(ids.iter().cloned());
        CarriedNotices { inflight: Arc::clone(&self.inflight), ids: ids.to_vec() }
    }

    /// Deliver steer-policy notices (quota.wrap) now, even while a long turn is running.
    pub(super) fn wake_urgent(&self) {
        let _ = self.urgent.try_send(());
    }

    pub(super) fn spawn(
        svc: &RuntimeService,
        sid: String,
        handle: SessionActorHandle,
        jobs: harness_tools::JobRegistry,
        features: Arc<Mutex<HarnessFeatures>>,
        mut wake: mpsc::Receiver<()>,
        mut busy_wake: mpsc::Receiver<()>,
    ) -> Self {
        let drain = Arc::new(Drain::new(svc, sid, handle, jobs, features));
        let inflight = Arc::clone(&drain.inflight);
        #[cfg(test)]
        let (round_tx, rounds) = tokio::sync::watch::channel(0);
        let main = Arc::clone(&drain);
        let task = tokio::spawn(async move {
            while wake.recv().await.is_some() {
                if let Err(error) = main.round(Scope::All).await {
                    eprintln!("job notification delivery for {} failed: {error}", main.sid);
                    main.arm_retry();
                }
                // Tests count completed idle drains; a mid-turn round only queues notices.
                #[cfg(test)]
                round_tx.send_modify(|n| *n += 1);
            }
        });
        // The idle listener awaits its own notification turn's reply. Keep listening
        // during that turn, including when the busy listener itself owns a turn.
        let busy = Arc::clone(&drain);
        let busy_task = tokio::spawn(async move {
            let mut rounds = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    msg = busy_wake.recv() => {
                        if msg.is_none() { break; }
                        let busy = Arc::clone(&busy);
                        rounds.spawn(async move {
                            if let Err(error) = busy.round(Scope::Running).await {
                                eprintln!("busy notification delivery for {} failed: {error}", busy.sid);
                            }
                        });
                    }
                    _ = rounds.join_next(), if !rounds.is_empty() => {}
                }
            }
        });
        let (urgent, mut urgent_rx) = mpsc::channel(1);
        let urgent_task = tokio::spawn(async move {
            while urgent_rx.recv().await.is_some() {
                if let Err(error) = drain.round(Scope::Urgent).await {
                    eprintln!("urgent notification delivery for {} failed: {error}", drain.sid);
                }
            }
        });
        Self {
            task,
            busy_task,
            urgent_task,
            urgent,
            inflight,
            #[cfg(test)]
            rounds,
        }
    }
}

/// A persisted native job has no process owner after service restart.
pub(super) fn recover_bridge_jobs(store: &Store, dispatcher: &Dispatcher) -> Result<()> {
    let interrupted_ids: Vec<String> = store.write_with(|tx, _| {
        let jobs = {
            let mut query = tx.prepare("SELECT j.id,j.session_id,j.parent_run_id,j.kind,json_extract(j.spec_json,'$.command') FROM job j JOIN session s ON s.id=j.session_id WHERE j.state IN ('queued','running') AND json_extract(j.spec_json,'$.bridge_background')=1 AND s.state<>'deleted'")?;
            let rows = query.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?)))?;
            rows.collect::<std::result::Result<Vec<_>,_>>()?
        };
        let now = auth::now_ms();
        let mut ids = Vec::with_capacity(jobs.len());
        for (id, sid, run, kind, command) in &jobs {
            let payload = json!({"version":1,"job_id":id,"job_kind":kind,"status":"interrupted","command":command,
                "origin_run_id":run,"attribution":"pending","summary":"The service restarted while the background job was running. No final output is available."});
            tx.execute("UPDATE job SET state='uncertain',result_json=?2,updated_at_ms=?3 WHERE id=?1", (id,payload.to_string(),now))?;
            harness_store::enqueue_job_notification_in_tx(tx,&format!("notif-job-{id}"),sid,"job.bridge",&payload.to_string(),now)?;
            ids.push(id.clone());
        }
        Ok(ids)
    })?;
    // A crash after the row and notification commit may have skipped the UI event.
    // Reconcile from the durable outcome; this never starts or reattaches a process.
    // Use a watermark + per-session indexed scan instead of N correlated NOT EXISTS subqueries
    // so large databases never scan all historical job.changed events on every startup.
    const RECONCILE_WATERMARK_KEY: &str = "bridge_job_reconciled_at_ms";
    let interrupted_set: std::collections::HashSet<String> = interrupted_ids.into_iter().collect();
    let (missing, max_seen_ms) = store.read_with(move |conn| {
        let watermark: i64 = conn
            .query_row("SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?1", [RECONCILE_WATERMARK_KEY], |r| {
                r.get(0)
            })
            .unwrap_or(i64::MIN);
        let mut query = conn.prepare(
            "SELECT j.id,j.session_id,j.parent_run_id,j.kind,j.result_json,j.updated_at_ms
             FROM job j JOIN session s ON s.id=j.session_id
             WHERE j.state NOT IN ('queued','running') AND j.result_json IS NOT NULL
               AND json_extract(j.spec_json,'$.bridge_background')=1 AND s.state<>'deleted'
               AND j.updated_at_ms >= ?1",
        )?;
        let rows = query.query_map([watermark], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        let candidates: Vec<_> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        let mut max_seen = watermark;
        let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, (_, sid, _, _, _, updated_at)) in candidates.iter().enumerate() {
            if *updated_at > max_seen {
                max_seen = *updated_at;
            }
            by_session.entry(sid.clone()).or_default().push(idx);
        }
        // Single indexed scan per affected session via `(stream_id, type, seq)`.
        let mut evt_stmt = conn.prepare_cached(
            "SELECT json_extract(payload_json,'$.job_id'), json_extract(payload_json,'$.state')
             FROM event
             WHERE stream_id=?1 AND type='job.changed'
               AND json_extract(payload_json,'$.background')=1",
        )?;
        let mut missing = Vec::new();
        for (sid, indices) in by_session {
            let mut present: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
            let mut erows = evt_stmt.query([&sid])?;
            while let Some(r) = erows.next()? {
                if let (Ok(Some(jid)), Ok(Some(st))) = (r.get::<_, Option<String>>(0), r.get::<_, Option<String>>(1)) {
                    present.insert((jid, st));
                }
            }
            for idx in indices {
                let item = &candidates[idx];
                let status =
                    serde_json::from_str::<Value>(&item.4).ok().and_then(|v| v["status"].as_str().map(str::to_owned));
                let already_present = status.as_ref().is_some_and(|st| present.contains(&(item.0.clone(), st.clone())));
                if !already_present || interrupted_set.contains(&item.0) && !already_present {
                    missing.push(item.clone());
                }
            }
        }
        Ok((missing, max_seen))
    })?;
    for (id, sid, run, kind, data, at_ms) in missing {
        let result: Value = serde_json::from_str(&data)?;
        append_observed_event(
            dispatcher,
            &sid,
            "job.changed",
            Some(&run),
            json!({
                "job_id":id,"kind":kind,"state":result["status"],"background":true,"origin_run_id":run,
                "command_summary":result["command"],"output_summary":result["summary"],"exit_code":result["exit_code"],
                "output_refs":result.get("output_refs").cloned().unwrap_or_else(|| json!([])),
            }),
            Some(format!("ev-job-recovered-{id}")),
            at_ms,
        );
    }
    if max_seen_ms > i64::MIN {
        let next_watermark = max_seen_ms.saturating_add(1);
        let _ = store.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES(?1,?2)
                 ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                (RECONCILE_WATERMARK_KEY, next_watermark.to_string()),
            )?;
            Ok(())
        });
    }
    Ok(())
}

/// 额度收尾通知以插话（Steer）送达：在当前回合的步边界结束后立即开新回合，而不是等长回合自然结束。
/// The quota wrap-up notice is delivered as a steer at the next step boundary, not after the turn ends.
pub(super) fn notification_policy(kind: &str) -> Option<harness_runtime::InputPolicy> {
    (kind == "quota.wrap").then_some(harness_runtime::InputPolicy::Steer)
}

/// Admits a notification turn, releases the admission gate, then waits for its outcome.
/// Distinguishes an independent turn outcome from an in-flight injection or a deferred wake.
pub(super) enum SubmitOutcome {
    Turn(harness_runtime::TurnOutcome),
    Settled,
    Deferred,
}

pub(super) async fn submit_notification<G>(
    handle: &SessionActorHandle,
    request: TurnRequest,
    kind: &str,
    gate: G,
) -> Result<SubmitOutcome> {
    use harness_runtime::InputDisposition;
    let Some(policy) = notification_policy(kind) else {
        let reply = handle.submit_turn_channel(request).await.map_err(runtime_rpc_error)?;
        drop(gate);
        return notification_outcome(reply.await.map_err(|_| Error::internal())?);
    };
    let prepared = request.clone();
    let (disposition, prepare, reply) = handle.admit_turn(request, policy).await.map_err(runtime_rpc_error)?;
    drop(gate);
    match disposition.await {
        Ok(InputDisposition::Prepare) => {
            if prepare.send(prepared).is_err() {
                return Err(Error::internal());
            }
        }
        Ok(InputDisposition::Injected | InputDisposition::Uncertain) => return Ok(SubmitOutcome::Settled),
        Err(_) => {}
    }
    notification_outcome(reply.await.map_err(|_| Error::internal())?)
}

fn notification_outcome(
    outcome: std::result::Result<harness_runtime::TurnOutcome, RuntimeError>,
) -> Result<SubmitOutcome> {
    match outcome {
        Err(RuntimeError::JobWakeDeferred) => Ok(SubmitOutcome::Deferred),
        other => Ok(SubmitOutcome::Turn(other.map_err(runtime_rpc_error)?)),
    }
}

/// Settle a queued subagent notification card when every underlying child report was
/// already read/acknowledged (e.g. via subagent wait/list) before its wake turn started.
/// Keeps the card intact if any report is still pending (e.g. deferred by quota pause).
pub(super) fn dismiss_read_subagent_notification(
    dispatcher: &Dispatcher,
    sid: &str,
    lead_id: &str,
    ids: &[String],
    now: i64,
) -> Result<()> {
    let input_id = format!("jinp_{lead_id}");
    let payload = json!({
        "input_id": input_id,
        "message_id": format!("jmsg_{lead_id}"),
        "reason": "subagent_already_read",
    })
    .to_string();
    let (sid, lead_id, ids) = (sid.to_owned(), lead_id.to_owned(), ids.to_vec());
    dispatcher.commit(move |s| s.write_with(move |tx, _| {
        if !harness_store::job_notifications::pending_receipt_indices(tx, &sid, &ids)?.is_empty() {
            return Ok(());
        }
        let inserted = tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             SELECT ?1,s.id,s.last_seq+1,'input.cancelled',1,?4,?5
             FROM stream s JOIN event queued ON queued.stream_id=s.id AND queued.event_id=?3
             WHERE s.id=?2 AND NOT EXISTS (
                 SELECT 1 FROM event e INDEXED BY event_stream_type_seq
                 WHERE e.stream_id=s.id AND e.type IN ('run.started','input.delivered','input.uncertain') AND e.seq>queued.seq
                 AND (json_extract(e.payload_json,'$.input_id')=?6
                      OR EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.input_ids') WHERE value=?6)))
             ON CONFLICT(event_id) DO NOTHING",
            (format!("evt_jnotif_read_{lead_id}"), &sid, format!("evt_jnotif_{lead_id}"), now, payload, input_id),
        )?;
        if inserted != 0 { tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [&sid])?; }
        Ok(())
    }).map_err(Error::from))
}

/// Settle a wrap for an account we no longer use, including any queue card
/// already published by the worker. Do not retract a notification that started a turn.
pub(super) fn dismiss_rotated_quota_wrap(dispatcher: &Dispatcher, sid: &str, id: &str, now: i64) -> Result<()> {
    let input_id = format!("jinp_{id}");
    let payload = json!({"input_id": input_id, "message_id": format!("jmsg_{id}"),
        "reason": "quota_account_switched"})
    .to_string();
    let (sid, id) = (sid.to_owned(), id.to_owned());
    dispatcher.commit(move |s| s.write_with(move |tx, _| {
        if !harness_store::mark_job_notification_delivered_in_tx(tx, &id, now)? { return Ok(()); }
        let inserted = tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             SELECT ?1,s.id,s.last_seq+1,'input.cancelled',1,?4,?5
             FROM stream s JOIN event queued ON queued.stream_id=s.id AND queued.event_id=?3
             WHERE s.id=?2 AND NOT EXISTS (
                 SELECT 1 FROM event e INDEXED BY event_stream_type_seq
                 WHERE e.stream_id=s.id AND e.type IN ('run.started','input.delivered','input.uncertain') AND e.seq>queued.seq
                 AND (json_extract(e.payload_json,'$.input_id')=?6
                      OR EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.input_ids') WHERE value=?6)))",
            (format!("evt_jnotif_rotated_{id}"), &sid, format!("evt_jnotif_{id}"), now, payload, input_id),
        )?;
        if inserted != 0 { tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [&sid])?; }
        Ok(())
    }).map_err(Error::from))
}

fn borrow_route(route: &Option<(String, String, String)>) -> Option<(&str, &str, &str)> {
    route.as_ref().map(|(account, provider, model)| (account.as_str(), provider.as_str(), model.as_str()))
}

#[cfg(test)]
pub(super) fn accept_notification(
    store: &Store,
    dispatcher: &Dispatcher,
    row: &JobNotificationRecord,
) -> Result<Option<TurnRequest>> {
    accept_notifications(store, dispatcher, std::slice::from_ref(row), None)
}

/// A live Ultra lead has its own actor and no root wake worker. Turn its direct
/// member receipts into the same ordinary notification input, without rerouting it.
pub(super) fn accept_lead_notifications(
    store: &Store,
    dispatcher: &Dispatcher,
    registry: &ProviderRegistry,
    sid: &str,
    provider: &str,
    model: &str,
    rows: &[JobNotificationRecord],
) -> Result<Option<TurnRequest>> {
    let route = quota_automation::current_account(registry, provider, model)
        .map(|account| (account, provider.to_owned(), model.to_owned()));
    if let Some((account, provider, model)) = &route {
        if quota_automation::hold_shared_job_wake(store, sid, account, provider, model)? {
            return Ok(None);
        }
    }
    accept_notifications(store, dispatcher, rows, route)
}

fn accept_notifications(
    store: &Store,
    dispatcher: &Dispatcher,
    rows: &[JobNotificationRecord],
    route: Option<(String, String, String)>,
) -> Result<Option<TurnRequest>> {
    let row = &rows[0];
    let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
    if route.is_some()
        && !store.read_with(|c| {
            harness_store::job_notifications::job_wake_allowed(
                c,
                &row.session_id,
                &ids,
                borrow_route(&route),
                row.kind == "quota.resume",
                auth::now_ms(),
            )
        })?
    {
        return Ok(None);
    }
    let mut prompt = String::new();
    let mut notifications = Vec::new();
    let mut summaries = Vec::new();
    let mut changes = 0u64;
    for completion in rows {
        let payload: JobNotificationPayload = serde_json::from_str(&completion.payload)?;
        let raw: Value = serde_json::from_str(&completion.payload)?;
        changes = changes.saturating_add(raw["applied_file_changes"].as_u64().unwrap_or(0));
        let summary = payload
            .summary
            .clone()
            .unwrap_or_else(|| format!("后台作业 {} 已结束，状态：{}。", payload.job_id, payload.status));
        prompt.push_str("<task-notification>\n");
        let mut field = |tag: &str, value: &str| {
            let value = value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            prompt.push_str(&format!("<{tag}>{value}</{tag}>\n"));
        };
        field("task-id", &payload.job_id);
        field("task-type", &payload.job_kind);
        field("status", &payload.status);
        if let Some(command) = &payload.command {
            field("command", command);
        }
        if let Some(code) = payload.exit_code {
            field("exit-code", &code.to_string());
        }
        if let Some(port) = payload.port {
            field("port", &port.to_string());
        }
        if let Some(error) = &payload.error {
            field("error", error);
        }
        field("summary", &summary);
        if completion.kind == "job.subagent" {
            if let Some(result) = raw["output"].as_str() {
                field("result", result);
            }
        }
        if completion.kind == "job.bridge" && payload.output_refs.as_ref().is_some_and(|refs| !refs.is_empty()) {
            field("output-access", &format!("job(action: wait, job_id: {}) returns full output", payload.job_id));
        }
        prompt.push_str("</task-notification>\n");
        summaries.push(summary);
        notifications.push(raw);
    }
    // Such a notice may arrive at a tool boundary of unfinished work rather than after it.
    if delivers_at_tool_boundary(&row.kind) {
        prompt.push_str(MID_WORK_NOTICE_HINT);
    }
    let auto_handoff =
        (row.kind == AUTO_WAKE_KIND).then(|| serde_json::from_str::<AutoHandoff>(&row.payload)).transpose()?;
    if auto_handoff.is_some() {
        prompt = AUTO_WAKE_PROMPT.to_owned();
    }
    let summary = summaries.join(" · ");
    let blocks = vec![Block::Text { text: prompt.clone() }];
    let content_ref = store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
    let input_id = format!("jinp_{}", row.id);
    let message_id = MessageId::new(format!("jmsg_{}", row.id));
    let event_id = format!("evt_jnotif_{}", row.id);
    let mut notification = notifications[0].clone();
    notification["applied_file_changes"] = json!(changes);
    if notifications.len() > 1 {
        notification["jobs"] = json!(notifications);
    }
    notification["id"] = json!(row.id);
    notification["kind"] = json!(row.kind);
    notification["created_at"] = json!(row.created_at);
    notification["summary"] = json!(summary);
    let event = json!({
        "input_id": input_id,
        "message_id": message_id,
        "role": "system_notification",
        "display_text": summary,
        "content_ref": content_ref,
        "model_content_ref": content_ref,
        "requested_delivery": if notification_policy(&row.kind) == Some(harness_runtime::InputPolicy::Steer) { "steer" } else { "queue" },
        "notification": notification,
    });
    let sid = row.session_id.clone();
    let receipt_ids = ids.clone();
    let message_id_tx = message_id.clone();
    let now = auth::now_ms();
    let quota = row.kind.starts_with("quota.");
    let is_resume = row.kind == "quota.resume";
    let expires = (quota && !is_resume).then(|| notification["reset_at_ms"].as_i64()).flatten();
    let admission_route = route.clone();
    let auto_check = auto_handoff.clone();
    let deploy_resume =
        (row.kind == "deploy.continue").then(|| notification["source_run"].as_str().unwrap_or_default().to_owned());
    let deploy_resume_check = deploy_resume.clone();
    let handoff = (is_resume && notification["persistent_handoff"].is_object()).then(|| notification.clone());
    let accepted = dispatcher.commit(move |s| s.write_with(move |tx, _| {
        if !harness_store::job_notifications::job_wake_allowed(tx, &sid, &ids, borrow_route(&admission_route), is_resume, now)? {
            return Ok(false);
        }
        if let Some(source) = &deploy_resume_check {
            let terminal: Option<(i64, String)> = tx.query_row(
                "SELECT seq,COALESCE(json_extract(payload_json,'$.reason'),'') FROM event
                 WHERE stream_id=?1 AND run_id=?2 AND type='run.finished' ORDER BY seq DESC LIMIT 1",
                (&sid, source), |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?;
            let Some((seq, reason)) = terminal else { return Ok(false); };
            let fresh: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1
                AND state='idle' AND parent_session_id IS NULL AND backend_id='chatgpt' AND model_id=?3
                AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND
                    (type IN ('run.started','input.uncertain') OR (type='input.enqueued' AND
                    COALESCE(json_extract(payload_json,'$.role'),'user')<>'system_notification'))))
                ", (&sid,seq,harness_providers::chatgpt::persistent::MODEL), |r| r.get(0))?;
            // A parked run whose terminal landed as batch_boundary (the new actor was busy, so the finish
            // was not committed as hot_deploy_continued) still owes its continuation turn.
            if !matches!(reason.as_str(), "hot_deploy_continued" | "batch_boundary") || !fresh {
                for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
                return Ok(false);
            }
        }
        if let Some(wake) = &auto_check {
            if !tx.query_row(AUTO_WAKE_VALID, wake.guard_params(&sid, None), |row| row.get::<_,bool>(0))? {
                for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
                return Ok(false);
            }
        }
        if quota && !tx.query_row(quota_automation::ENABLED, [], |r| r.get::<_,bool>(0))? { return Ok(false); }
        if expires.is_some_and(|reset| now >= reset) {
            for id in &ids { harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?; }
            return Ok(false);
        }
        if let Some(payload) = &handoff {
            if !quota_automation::persistent::admit(tx, &sid, payload)? { return Ok(false); }
        }
        // A restart after the card was written reuses the same input and message IDs.
        let inserted = tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             SELECT ?1,id,last_seq+1,'input.enqueued',1,?3,?4 FROM stream WHERE id=?2
             ON CONFLICT(event_id) DO NOTHING",
            (&event_id, &sid, now, event.to_string()),
        )?;
        if inserted != 0 {
            let seq: i64 = tx.query_row(
                "UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
                [&sid], |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,is_pinned,complete,source_event_id)
                 VALUES (?1,?2,'user',?3,?4,?5,0,1,?6)",
                (message_id_tx.as_str(), &sid, seq, &content_ref.blake3,
                 summary.chars().take(160).collect::<String>(), &event_id),
            )?;
        }
        Ok(true)
    }).map_err(Error::from))?;
    if !accepted {
        return Ok(None);
    }
    let mut request = TurnRequest::new(prompt).with_input_id(input_id).with_content(blocks);
    if deploy_resume.is_some() || (is_resume && notification["persistent_handoff"].is_object()) {
        request.override_selector = Some(ModelSelector {
            tier: None,
            explicit_model: Some(format!("chatgpt/{}", harness_providers::chatgpt::persistent::MODEL)),
            thinking: Some(ThinkingLevel::Persistent),
            duration: OverrideDuration::Turn,
        });
    }
    if quota && !is_resume {
        if let (Some(provider), Some(model)) = (notification["provider_id"].as_str(), notification["model_id"].as_str())
        {
            let native = provider == "chatgpt"
                && model == harness_providers::chatgpt::persistent::MODEL
                && store.read_with(|db| {
                    Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM session
                    WHERE id=?1 AND backend_id=?2 AND model_id=?3 AND current_thinking='persistent')",
                        (&row.session_id, provider, model),
                        |r| r.get::<_, bool>(0),
                    )?)
                })?;
            request.override_selector = Some(ModelSelector {
                tier: None,
                explicit_model: Some(format!("{provider}/{model}")),
                thinking: native.then_some(ThinkingLevel::Persistent),
                duration: OverrideDuration::Turn,
            });
        }
    }
    if let Some(wake) = auto_handoff {
        request.override_selector = Some(ModelSelector {
            tier: None,
            explicit_model: Some(format!("{}/{}", wake.provider_id, wake.model_id)),
            thinking: None,
            duration: OverrideDuration::Turn,
        });
    }
    request.accepted_message_id = Some(message_id);
    request.job_notification_meta = Some(notification);
    request.job_notification_ids = receipt_ids;
    request.job_notification_route = route;
    Ok(Some(request))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;
    use harness_runtime::actor::SessionActorState;
    use harness_tools::{JobKind, JobRegistry, JobState};
    use harness_types::TokenUsage;
    use tokio::sync::watch;

    // A recovery trigger carries the exhausted member's account and route, not
    // a model override for the actor that consumes the notification.
    #[harness_fixture_test::test]
    async fn quota_resume_does_not_override_the_receiving_session() {
        let f = Fixture::new();
        let sid = f.create();
        let payload = json!({"job_id":"foreign-resume","job_kind":"quota.resume","status":"ready",
            "quota_account":"gpt:member-account","provider_id":"chatgpt","model_id":"member-model"});
        f.service
            .store
            .enqueue_job_notification("foreign-resume", &sid, "quota.resume", &payload.to_string(), auth::now_ms())
            .unwrap();
        let pending = f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap();
        let req = accept_notification(&f.service.store, &f.service.dispatcher, &pending[0]).unwrap().unwrap();
        assert!(req.override_selector.is_none(), "recovery must let the receiver route its own turn");
        f.shutdown().await;
    }

    fn worker_state(svc: &RuntimeService, sid: &str) -> (JobRegistry, watch::Receiver<u64>) {
        let sessions = svc.sessions.lock().unwrap();
        let st = &sessions[sid];
        let jobs = st.session_tool_runner.gateway.lock().unwrap().jobs().clone();
        (jobs, st._job_notifications.rounds.clone())
    }

    async fn wait_round(rounds: &mut watch::Receiver<u64>, round: u64) {
        tokio::time::timeout(Duration::from_secs(10), rounds.wait_for(|n| *n >= round))
            .await
            .expect("job wake did not drain the queue")
            .unwrap();
    }

    /// Wait until the notice is queued behind the running turn, whose request is out by then.
    async fn queued_behind_the_run(f: &Fixture, sid: &str, handle: &SessionActorHandle) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.events(sid, "input.enqueued").is_empty()
                || handle.snapshot().await.unwrap().pending_turns != 1
                || f.model.requests.lock().unwrap().is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the notice was not queued while the turn was running");
        assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Running);
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    }

    fn script_reply(f: &Fixture) {
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta { text: "The background job completed.".into() }]);
    }

    fn script_metered_reply(f: &Fixture) {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "The background job completed.".into() },
            ModelEvent::Usage {
                usage: TokenUsage { input_tokens: 96, output_tokens: 17, cache_read_tokens: 32, ..Default::default() },
            },
        ]);
    }

    fn seed_origin(f: &Fixture, sid: &str, run: &str) {
        append_internal_event(
            &f.service.dispatcher,
            sid,
            "run.started",
            Some(run),
            json!({"tier":"med"}),
            None,
            auth::now_ms(),
        )
        .unwrap();
        append_internal_event(
            &f.service.dispatcher,
            sid,
            "run.finished",
            Some(run),
            json!({"status":"succeeded"}),
            None,
            auth::now_ms(),
        )
        .unwrap();
    }

    fn insert_subagent_job(f: &Fixture, sid: &str, id: &str, child: &str, at: i64) {
        let job = harness_store::job_notifications::BackgroundSubagentJob {
            team: None,
            id: id.into(),
            parent: sid.into(),
            child: child.into(),
            origin_run: "origin".into(),
            call: id.into(),
        };
        f.service
            .store
            .write_with(move |tx, _| {
                job.insert(tx, at)?;
                Ok(())
            })
            .unwrap();
    }

    fn enqueue_subagent_result(f: &Fixture, sid: &str, job: &str, child: &str, output: &str, deferred: bool, at: i64) {
        let payload = json!({"job_id":child,"job_kind":"subagent","child_id":child,
            "status":if deferred || job == "old" { "failed" } else { "succeeded" },
            "summary":output,"output":output,"deferred_until_user":deferred});
        assert!(f
            .service
            .store
            .enqueue_job_notification(&format!("notif-subagent-{job}"), sid, "job.subagent", &payload.to_string(), at)
            .unwrap());
    }

    /// Left in the queue, a notice nobody can read ends every round before the later ones.
    #[harness_fixture_test::test]
    async fn an_unreadable_notice_is_recorded_and_the_later_ones_go_on() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        script_reply(&f);
        let store = &f.service.store;
        let no_text = r#"{"job_id":7}"#;
        let broken = [
            ("deploy.continue", no_text),
            ("quota.resume", no_text),
            ("quota.wrap", no_text),
            ("job.subagent", no_text),
            ("job.bridge", no_text),
            (AUTO_WAKE_KIND, r#"{"job_id":"no route"}"#),
        ];
        for (at, (kind, payload)) in (1..).zip(broken) {
            store.enqueue_job_notification(&format!("broken-{kind}"), &sid, kind, payload, at).unwrap();
        }
        let whole = json!({"job_id": "whole", "status": "succeeded", "summary": "WHOLE"}).to_string();
        store.enqueue_job_notification("whole", &sid, "job.bridge", &whole, 9).unwrap();
        jobs.wake_notifications();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the notice behind the unreadable ones was not delivered");
        let requests = f.model.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert!(serde_json::to_string(&requests[0].messages).unwrap().contains("WHOLE"));
        let errors: Vec<_> = f.events(&sid, "error.recorded").iter().map(|e| e["message_key"].to_string()).collect();
        assert_eq!(errors.len(), broken.len(), "{errors:?}");
        for (kind, _) in broken {
            assert!(errors.iter().any(|error| error.contains(&format!("broken-{kind}"))), "{kind}: {errors:?}");
        }
        f.shutdown().await;
    }

    /// Only a full round knows whether a cue still waits: the other listeners never see one.
    #[harness_fixture_test::test]
    async fn rounds_of_the_other_listeners_do_not_restart_the_retry_delay() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        let drain = Drain::new(&f.service, sid, handle, jobs, Default::default());
        drain.retry_attempt.store(3, Ordering::Release);
        for (scope, attempt) in [(Scope::Running, 3), (Scope::Urgent, 3), (Scope::All, 0)] {
            drain.round(scope).await.unwrap();
            assert_eq!(drain.retry_attempt.load(Ordering::Acquire), attempt);
        }
        drop(drain);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn subagent_completion_reaches_tool_boundary_inside_a_notification_turn() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("notice-read"),
                name: "read".into(),
                input: json!({"path":"missing"}),
            }],
            vec![ModelEvent::TextDelta { text: "second result handled".into() }],
        ]);
        enqueue_subagent_result(&f, &sid, "one", "one", "FIRST_NOTICE", false, 1);
        jobs.wake_notifications();
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            enqueue_subagent_result(&f, &sid, "two", "two", "SECOND_NOTICE", false, 2);
            jobs.wake_notifications();
            while handle.snapshot().await.unwrap().pending_turns != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            release.notify_one();
            while !f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let text = serde_json::to_string(&requests[1].messages).unwrap();
        assert!(text.find("notice-read").unwrap() < text.find("SECOND_NOTICE").unwrap());
        drop(requests);
        assert_eq!(f.events(&sid, "input.enqueued").len(), 2);
        f.shutdown().await;
    }

    /// A native run asks at each batch boundary whether to end for a queued input. A child report it
    /// has already read must not end it: that notice is cancelled and nothing would start the next run.
    #[harness_fixture_test::test]
    async fn native_batch_boundary_forgets_a_child_report_already_read() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        script_reply(&f);
        let busy = handle.submit_turn_channel(TurnRequest::new("long turn")).await.unwrap();
        enqueue_subagent_result(&f, &sid, "read", "child-read", "READ_REPORT", false, 1);
        jobs.wake_notifications();
        tokio::time::timeout(Duration::from_secs(10), async {
            while handle.snapshot().await.unwrap().pending_turns != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child report was not queued behind the running turn");

        let mcp = f.service.registry.agy_mcp();
        let control = Arc::new(harness_runtime::TurnInputControl::default());
        control.enqueue(false);
        mcp.bind_bridge_turn(
            &sid,
            "native-run".into(),
            &CancellationToken::new(),
            CancellationToken::new(),
            Some(("boundary-token".into(), control)),
        );
        mcp.input_waiting("boundary-token").await;
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1, "an unread report still ends the run");

        f.service
            .store
            .write_with(|tx, _| harness_store::mark_job_notification_delivered_in_tx(tx, "notif-subagent-read", 2))
            .unwrap();
        mcp.input_waiting("boundary-token").await;
        let snapshot = handle.snapshot().await.unwrap();
        assert_eq!(snapshot.pending_turns, 0, "a read report must not end the run");
        assert_eq!(snapshot.state, SessionActorState::Running);
        release.notify_one();
        assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn long_turn_coalesces_fresh_subagent_results_and_skips_superseded_failure() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        script_reply(&f);
        script_reply(&f);
        let busy = handle.submit_turn_channel(TurnRequest::new("long turn")).await.unwrap();
        insert_subagent_job(&f, &sid, "old", "child-a", 1);
        enqueue_subagent_result(&f, &sid, "old", "child-a", "STALE_403", false, 2);
        jobs.wake_notifications();
        // A continuation may be running even though it has not emitted a result.
        insert_subagent_job(&f, &sid, "new", "child-a", 3);
        for (id, child, result) in [("fresh-b", "child-b", "FRESH_B"), ("fresh-c", "child-c", "FRESH_C")] {
            insert_subagent_job(&f, &sid, id, child, 3);
            enqueue_subagent_result(&f, &sid, id, child, result, false, 4);
            jobs.wake_notifications();
        }
        assert!(f.events(&sid, "input.enqueued").is_empty());
        release.notify_one();
        assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
        wait_round(&mut rounds, 1).await;
        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 2);
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let blocks = serde_json::to_string(&requests[1].messages).unwrap();
        assert!(blocks.contains("FRESH_B") && blocks.contains("FRESH_C"));
        assert!(!blocks.contains("STALE_403"));
        drop(requests);
        let old = f.service.store.get_job_notification("notif-subagent-old").unwrap().unwrap();
        assert!(old.delivered_at.is_some());
        assert_eq!(serde_json::from_str::<Value>(&old.payload).unwrap()["superseded"], true);
        assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn deferred_retry_after_quota_failure_skips_superseded_cards_without_replay() {
        let f = Fixture::new();
        let sid = f.create();
        for (id, child, text) in [("old", "child-a", "STALE_QUOTA"), ("valid", "child-b", "CURRENT_QUOTA")] {
            insert_subagent_job(&f, &sid, id, child, 1);
            enqueue_subagent_result(&f, &sid, id, child, text, false, 2);
            let row = f.service.store.get_job_notification(&format!("notif-subagent-{id}")).unwrap().unwrap();
            assert!(accept_notification(&f.service.store, &f.service.dispatcher, &row).unwrap().is_some());
        }
        // The quota recovery path parks the previously attempted cards without a receipt.
        let parked_sid = sid.clone();
        f.service.store.write_with(move |tx,_| {
            tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true')) WHERE session_id=?1",[&parked_sid])?;
            Ok(())
        }).unwrap();
        insert_subagent_job(&f, &sid, "new", "child-a", 3);
        submit_deferred_results_turn(&f, &sid, "post-quota").await;
        let notes = latest_deferred_notes(&f);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("CURRENT_QUOTA"));
        submit_deferred_results_turn(&f, &sid, "after-receipt").await;
        assert!(latest_deferred_notes(&f).is_empty());
        assert_eq!(f.events(&sid, "input.enqueued").iter().filter(|e| e["role"] == "system_notification").count(), 2);
        assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn bridge_completions_coalesce_and_recovery_emits_interrupted() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "origin");
        script_reply(&f);
        let ids: Vec<_> = ["cargo", "npm"]
            .into_iter()
            .map(|name| {
                let id = jobs.register_bridge_job(JobKind::Exec, name.into(), CancelToken::new(), "origin");
                assert!(jobs.promote(&id).unwrap());
                id
            })
            .collect();
        for id in &ids {
            let output = f.service.store.put_blob(b"complete build output", "text/plain").unwrap();
            jobs.finish_job_with_result(
                id,
                JobState::Succeeded,
                Some(0),
                vec![output],
                None,
                Some("complete build output".into()),
                0,
            );
        }
        wait_round(&mut rounds, 1).await;
        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 2);
        for id in &ids {
            assert!(f
                .service
                .store
                .get_job_notification(&format!("notif-job-{id}"))
                .unwrap()
                .unwrap()
                .delivered_at
                .is_some());
        }
        assert!(f.model.requests.lock().unwrap()[0].messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::Text {text} if text.contains("job(action: wait") && text.contains("complete build output")))));
        let interrupted =
            jobs.register_bridge_job(JobKind::RunCode, "lost process".into(), CancelToken::new(), "origin");
        assert!(jobs.promote(&interrupted).unwrap());
        script_reply(&f);
        let restarted = f.restart();
        let (_, mut restarted_rounds) = worker_state(&restarted, &sid);
        wait_round(&mut restarted_rounds, 1).await;
        recover_bridge_jobs(&f.service.store, &f.service.dispatcher).unwrap();
        let receipt = f.service.store.get_job_notification(&format!("notif-job-{interrupted}")).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["status"], "interrupted");
        assert!(receipt.delivered_at.is_some());
        assert_eq!(f.events(&sid, "job.changed").iter().filter(|e| e["state"] == "interrupted").count(), 1);
        f.shutdown().await;
    }

    /// A command that ends while a turn runs is queued at once; it does not wait for an idle actor.
    #[harness_fixture_test::test]
    async fn native_completion_is_queued_while_the_turn_runs() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "detached-origin");
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        script_reply(&f);
        script_reply(&f);
        let busy = handle.submit_turn_channel(TurnRequest::new("another user turn")).await.unwrap();
        let id =
            jobs.register_bridge_job(JobKind::Exec, "busy completion".into(), CancelToken::new(), "detached-origin");
        assert!(jobs.promote(&id).unwrap());
        jobs.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
        queued_behind_the_run(&f, &sid, &handle).await;
        assert_eq!(f.events(&sid, "input.enqueued")[0]["role"], "system_notification");
        release.notify_one();
        assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
        wait_round(&mut rounds, 1).await;
        assert_eq!(f.model.requests.lock().unwrap().len(), 2);
        assert!(f
            .service
            .store
            .get_job_notification(&format!("notif-job-{id}"))
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some());
        f.shutdown().await;
    }

    /// The run does not go on to its next model step with a finished command still waiting behind it.
    #[harness_fixture_test::test]
    async fn a_finished_command_is_delivered_after_the_current_tool_batch() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "detached-origin");
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("read-missing"),
                name: "read".into(),
                input: json!({"path":"missing-file"}),
            }],
            vec![ModelEvent::TextDelta { text: "notice handled".into() }],
            vec![ModelEvent::TextDelta { text: "LATER_STEP_OF_THE_FIRST_RUN".into() }],
        ]);
        let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
        let id =
            jobs.register_bridge_job(JobKind::Exec, "mid-run completion".into(), CancelToken::new(), "detached-origin");
        assert!(jobs.promote(&id).unwrap());
        jobs.finish_job_with_result(
            &id,
            JobState::Succeeded,
            Some(0),
            vec![],
            None,
            Some("MID_RUN_COMMAND_OUTPUT".into()),
            0,
        );
        queued_behind_the_run(&f, &sid, &handle).await;
        release.notify_one();
        let first = first.await.unwrap().unwrap();
        assert_eq!(first.status, RunStatus::Succeeded);
        assert_eq!(first.tool_outputs.len(), 1, "the tool batch in flight was completed first");
        assert!(
            first.events.iter().any(|event| matches!(event,
            PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")),
            "{:?}",
            first.events
        );
        wait_round(&mut rounds, 1).await;
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the first run must not request another model step before the notice");
        let sent = serde_json::to_string(&requests[1].messages).unwrap();
        let (tool_at, notice_at) = (
            sent.find("read-missing").expect("tool batch kept in context"),
            sent.find("MID_RUN_COMMAND_OUTPUT").expect("notice delivered"),
        );
        assert!(tool_at < notice_at, "the notice follows the finished tool batch");
        assert!(sent.contains("continue that work"), "the model is told it may be mid-task");
        drop(requests);
        f.shutdown().await;
    }

    /// The turn that read a job's result with job wait is not cut short by that job's notice,
    /// and a job that changed no files gets no notice turn afterwards either.
    #[harness_fixture_test::test]
    async fn a_result_read_by_job_wait_is_not_delivered_mid_run() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "detached-origin");
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("read-missing"),
                name: "read".into(),
                input: json!({"path":"missing-file"}),
            }],
            vec![ModelEvent::TextDelta { text: "FIRST_RUN_WENT_ON".into() }],
        ]);
        let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
        let id = jobs.register_bridge_job(JobKind::Exec, "read mid-run".into(), CancelToken::new(), "detached-origin");
        assert!(jobs.promote(&id).unwrap());
        jobs.finish_job_with_result(
            &id,
            JobState::Succeeded,
            Some(0),
            vec![],
            None,
            Some("READ_COMMAND_OUTPUT".into()),
            0,
        );
        let read = crate::agy_mcp::jobs::control(
            Some(&f.service.store),
            &sid,
            &jobs,
            &json!({"job_id":id,"action":"wait"}),
            CancellationToken::new(),
        )
        .await;
        assert!(read.output.contains("READ_COMMAND_OUTPUT"), "{}", read.output);
        // Longer than the delivery round's debounce.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            f.events(&sid, "input.enqueued").is_empty(),
            "a read result must not be queued behind the running turn"
        );
        release.notify_one();
        let first = tokio::time::timeout(Duration::from_secs(10), first).await.expect("first run").unwrap().unwrap();
        assert!(
            !first.events.iter().any(|event| matches!(event,
            PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")),
            "{:?}",
            first.events
        );
        wait_round(&mut rounds, 1).await;
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "the first run went on to its next step; the read result gets no turn of its own"
        );
        assert!(!serde_json::to_string(&requests[1].messages).unwrap().contains("READ_COMMAND_OUTPUT"));
        drop(requests);
        // 没有文件改动要记：空闲后直接结清，不再补发。 / No file changes to checkpoint: settled once idle, not delivered again.
        assert!(f
            .service
            .store
            .get_job_notification(&format!("notif-job-{id}"))
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some());
        assert!(f.events(&sid, "input.enqueued").iter().all(|event| event["role"] != "system_notification"));
        f.shutdown().await;
    }

    /// A blocked job wait returns at once when a hot drain begins (and for waits started during
    /// the drain); the job keeps running and is not cancelled.
    #[harness_fixture_test::test]
    async fn job_wait_returns_early_on_hot_drain_and_keeps_the_job_running() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, _rounds) = worker_state(&f.service, &sid);
        jobs.attach_hot_drain(harness_tools::HotDrainSignal {
            flag: f.service.hot_drain.clone(),
            started: f.service.hot_drain_started.clone(),
        });
        seed_origin(&f, &sid, "detached-origin");
        let token = CancelToken::new();
        let id = jobs.register_bridge_job(JobKind::Exec, "long job".into(), token.clone(), "detached-origin");
        assert!(jobs.promote(&id).unwrap());
        let wait = |jobs: JobRegistry, store: Store, sid: String, id: harness_types::JobId| {
            tokio::spawn(async move {
                crate::agy_mcp::jobs::control(
                    Some(&store),
                    &sid,
                    &jobs,
                    &json!({"job_id":id,"action":"wait","wait_ms":600000}),
                    CancellationToken::new(),
                )
                .await
            })
        };
        let blocked = wait(jobs.clone(), f.service.store.clone(), sid.clone(), id.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!blocked.is_finished(), "wait must block while no drain is running");
        f.service.hot_drain.store(true, Ordering::Release);
        f.service.hot_drain_started.notify_waiters();
        let early =
            tokio::time::timeout(Duration::from_secs(2), blocked).await.expect("wait returns on drain").unwrap();
        assert!(!early.is_error, "{}", early.output);
        let value: Value = serde_json::from_str(&early.output).unwrap();
        assert_eq!(value["hot_update"], true, "{value}");
        assert_eq!(value["wait_interrupted"], true);
        assert_eq!(value["job"]["state"], "running", "{value}");
        assert!(value["reason"].as_str().unwrap().contains("still running"));
        // A wait that starts after the drain began also returns immediately.
        let late = tokio::time::timeout(
            Duration::from_secs(2),
            wait(jobs.clone(), f.service.store.clone(), sid.clone(), id.clone()),
        )
        .await
        .expect("late wait returns")
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&late.output).unwrap()["hot_update"], true);
        assert!(!token.is_cancelled(), "the job must not be cancelled");
        assert!(!jobs.is_settled(&id));
        f.service.hot_drain.store(false, Ordering::Release);
        f.service.hot_drain_notify.notify_waiters();
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn hot_keeper_daemon_terminal_wait_settles_notice_without_waking_owner() {
        use harness_process::keeper::*;
        use harness_tools::{jobs::KeeperJobWait, DaemonStartOptions};

        // The fixture replaces only the keeper wire: daemon lifecycle, durable
        // notification, top-level wait, and the notification drain are real.
        #[derive(Default)]
        struct Keeper(AtomicBool);
        impl KeeperProcesses for Keeper {
            fn spawn(&self, _: SpawnProcess) -> std::io::Result<ProcessStatus> {
                self.status("")
            }
            fn status(&self, _: &str) -> std::io::Result<ProcessStatus> {
                let exited = self.0.load(Ordering::Acquire);
                Ok(ProcessStatus {
                    pid: 42,
                    running: !exited,
                    exit_code: exited.then_some(0),
                    timed_out: false,
                    endpoint: None,
                })
            }
            fn read(&self, _: &str, _: OutputStream, offset: u64) -> std::io::Result<OutputChunk> {
                Ok(OutputChunk { start: offset, end: offset, data: vec![], eof: self.0.load(Ordering::Acquire) })
            }
            fn stop(&self, id: &str) -> std::io::Result<ProcessStatus> {
                self.0.store(true, Ordering::Release);
                self.status(id)
            }
            fn forget(&self, _: &str) -> std::io::Result<()> {
                Ok(())
            }
        }

        let f = Fixture::new();
        let keeper = Arc::new(Keeper::default());
        f.service.registry.set_keeper_processes(keeper.clone()).unwrap();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        let status = runner
            .gateway
            .lock()
            .unwrap()
            .daemon_start("keeper-test", "echo done", DaemonStartOptions::default())
            .unwrap();
        let id = status.job_id.unwrap();
        let call = CallId::new("keeper-retry");
        let mut args = json!({"job_id":id,"action":"wait","wait_ms":1});
        let timed = crate::agy_mcp::jobs::control_keyed_in_turn(
            Some(&f.service.store),
            &sid,
            &jobs,
            &args,
            CancellationToken::new(),
            None,
            Some(&call),
        )
        .await;
        assert_eq!(serde_json::from_str::<Value>(&timed.output).unwrap()["wait_timed_out"], true);
        assert!(f.service.store.get_job_notification(&id).unwrap().is_none());

        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("read-missing"),
                name: "read".into(),
                input: json!({"path":"missing-file"}),
            }],
            vec![ModelEvent::TextDelta { text: "DAEMON_WAIT_DID_NOT_INTERRUPT".into() }],
        ]);
        let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
        // Reattach the timed-out wait. Let the daemon finish before the adapter retries.
        jobs.restore_keeper_wait(&call, KeeperJobWait { job_id: id.clone(), deadline_ms: Some(1), finished: None });
        keeper.0.store(true, Ordering::Release);
        let drain = Drain {
            hot_drain: f.service.hot_drain.clone(),
            store: f.service.store.clone(),
            dispatcher: f.service.dispatcher.clone(),
            registry: f.service.registry.clone(),
            submissions: f.service.pending_submissions.clone(),
            update_gate: f.service.update_gate.clone(),
            rewinding: f.service.rewinding.clone(),
            sid: sid.clone(),
            handle: handle.clone(),
            jobs: jobs.clone(),
            features: runner.features.clone(),
            inflight: Default::default(),
            retry_armed: Default::default(),
            retry_attempt: Default::default(),
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while jobs.keeper_daemon(&id).unwrap().borrow().state == harness_types::events::DaemonState::Running {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture daemon did not finish");
        assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none());
        assert!(drain.pending(Scope::Running).unwrap().is_empty(), "completion must wait for the adapter to claim it");
        assert!(drain.pending(Scope::All).unwrap().is_empty());

        args["wait_ms"] = json!(1000);
        let done = crate::agy_mcp::jobs::control_keyed_in_turn(
            Some(&f.service.store),
            &sid,
            &jobs,
            &args,
            CancellationToken::new(),
            None,
            Some(&call),
        )
        .await;
        let output: Value = serde_json::from_str(&done.output).unwrap();
        assert_eq!(output["job"]["exit_code"], 0);
        assert!(output.get("wait_timed_out").is_none());
        let notice = f.service.store.get_job_notification(&id).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&notice.payload).unwrap()["result_read"], true);
        assert!(drain.pending(Scope::Running).unwrap().is_empty());
        assert!(drain.pending(Scope::All).unwrap().is_empty());
        assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_some());

        let before_idle = *rounds.borrow_and_update();
        release.notify_one();
        let first = first.await.unwrap().unwrap();
        assert!(!first.events.iter().any(|event| matches!(event,
            PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")));
        wait_round(&mut rounds, before_idle + 1).await;
        assert_eq!(f.model.requests.lock().unwrap().len(), 2, "two steps of the original turn, no wake turn");
        assert!(f.events(&sid, "input.enqueued").is_empty());
        drop(drain);
        drop(runner);
        f.shutdown().await;
    }

    /// Subagent results keep waiting for an idle actor: only command and daemon notices are queued mid-turn.
    #[test]
    fn commands_children_and_daemons_follow_the_tool_boundary() {
        for kind in ["job.bridge", "job.exec", "job.run_code", "daemon", "job.subagent"] {
            assert!(delivers_at_tool_boundary(kind), "{kind}");
        }
        for kind in ["quota.wrap", "quota.resume", AUTO_WAKE_KIND] {
            assert!(!delivers_at_tool_boundary(kind), "{kind}");
        }
    }

    #[harness_fixture_test::test]
    async fn revert_cancels_pending_origin_jobs_before_the_checkpoint_change() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        script_reply(&f);
        let outcome = handle
            .submit_turn_channel(TurnRequest::new("checkpoint before job"))
            .await
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.status, RunStatus::Succeeded);
        let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        script_reply(&f);
        let later = handle
            .submit_turn_channel(TurnRequest::new("context that will be reverted"))
            .await
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(later.status, RunStatus::Succeeded);
        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        let cancel = CancelToken::new();
        cancel.register_abort_hook(move || {
            let _ = cancelled_tx.send(());
        });
        let id =
            jobs.register_bridge_job(JobKind::Exec, "must settle before revert".into(), cancel, later.run_id.as_str());
        assert!(jobs.promote(&id).unwrap());
        let already_queued = "success-before-revert";
        let data = json!({"job_id":already_queued,"job_kind":"exec","status":"succeeded","origin_run_id":later.run_id});
        f.service
            .store
            .enqueue_job_notification(already_queued, &sid, "job.bridge", &data.to_string(), auth::now_ms())
            .unwrap();
        let completed_race = jobs.register_bridge_job(
            JobKind::Exec,
            "finishes during rewind".into(),
            CancelToken::new(),
            later.run_id.as_str(),
        );
        assert!(jobs.promote(&completed_race).unwrap());
        let (stopping_tx, stopping_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let exec_jobs = jobs.clone();
        let exec_id = id.clone();
        let race_id = completed_race.clone();
        let worker = tokio::spawn(async move {
            cancelled_rx.await.unwrap();
            let _ = stopping_tx.send(());
            finish_rx.await.unwrap();
            exec_jobs.finish_job(&exec_id, JobState::Cancelled, None, vec![], None);
            exec_jobs.finish_job(&race_id, JobState::Succeeded, Some(0), vec![], None);
        });
        let params = w11_review_tests::command(
            "revert-job-origin",
            json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"}),
        );
        let other = f
            .service
            .session_create(
                &f.admin,
                w11_review_tests::command("create-independent", json!({"workspace_id":"isolated"})),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(sid, other);
        let undo = f.service.session_context_mutate(&f.admin, "session.revert", params);
        let concurrent = async {
            stopping_rx.await.unwrap();
            let input = |id: &str, session: &str| {
                w11_review_tests::command(
                    id,
                    json!({"session_id":session,"skip_prefetch":true,"content":[{"type":"text","text":"independent submission"}]}),
                )
            };
            assert!(f.service.turn_send(&f.admin, input("same-blocked", &sid)).await.is_err());
            f.service.turn_send(&f.admin, input("other-not-blocked", &other)).await.unwrap();
            finish_tx.send(()).unwrap();
        };
        let (outcome, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(undo, concurrent) }).await.unwrap();
        outcome.unwrap();
        worker.await.unwrap();
        for job in [&id, &completed_race] {
            let notice = f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap();
            assert!(notice.delivered_at.is_some());
            assert_eq!(serde_json::from_str::<Value>(&notice.payload).unwrap()["withdrawn"], true);
        }
        assert_eq!(jobs.get(&id).unwrap().state, JobState::Cancelled);
        assert!(jobs.is_settled(&id));
        let withdrawn = f.service.store.get_job_notification(already_queued).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&withdrawn.payload).unwrap()["withdrawn"], true);
        assert!(f.events(&sid, "input.enqueued").iter().all(|event| event["role"] != "system_notification"));
        // The independent session's turn is settled by a detached task; let it release the store first.
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.service.pending_submissions.lock().unwrap().get(&other).is_some_and(|count| *count > 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the independent turn did not settle");
        f.shutdown().await;
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_bash_jobs_report_terminal_status_and_queued_cancel_does_not_wait_for_holder() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        seed_origin(&f, &sid, "bash-origin");
        let mcp = f.service.registry.agy_mcp();
        mcp.set_bridge_turn(&sid, "bash-origin".into(), &CancellationToken::new(), CancellationToken::new());
        let (url, token, _) = mcp.session_env(&sid).unwrap();
        let addr = url.trim_start_matches("http://").trim_end_matches("/mcp/tool");
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let invoke = |call: Value| {
            let token = &token;
            async move {
                let body = call.to_string();
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                stream.write_all(format!("POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                let mut raw = String::new();
                stream.read_to_string(&mut raw).await.unwrap();
                let reply: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(reply["ok"], true, "{reply}");
                serde_json::from_str::<Value>(reply["output"].as_str().unwrap()).unwrap()
            }
        };
        let start = |cmd: &str, shell: &str, ms: u64| {
            invoke(
                json!({"tool":"bash","arguments":{"cmd":cmd,"shell":shell,"background":true,"timeout_ms":ms,"rationale":"Exercise managed command completion and cancellation"}}),
            )
        };
        let action = |id: &str, action: &str| invoke(json!({"tool":"job","arguments":{"job_id":id,"action":action}}));
        let (sleep, sleep_queued, shell) = if cfg!(windows) {
            ("Start-Sleep -Seconds 30", "Start-Sleep -Seconds 31", "power_shell")
        } else {
            ("sleep 30", "sleep 31", "sh")
        };
        let timed = start(sleep, shell, 500).await;
        assert_eq!(action(timed["job_id"].as_str().unwrap(), "wait").await["job"]["state"], "timed_out");
        let nonzero =
            start(if cfg!(windows) { "exit /b 7" } else { "exit 7" }, if cfg!(windows) { "cmd" } else { "sh" }, 4000)
                .await;
        let result = action(nonzero["job_id"].as_str().unwrap(), "wait").await;
        assert_eq!(result["job"]["state"], "failed");
        assert_eq!(result["job"]["exit_code"], 7);
        let holder = start(sleep, shell, 60_000).await;
        let holder_id = holder["job_id"].as_str().unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            while runner.jobs.get(&harness_types::JobId::new(holder_id)).unwrap().pid.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(runner.gateway.try_lock().is_ok(), "Bash must release the gateway while its child exists");
        let queued = start(sleep_queued, shell, 60_000).await;
        let queued_id = queued["job_id"].as_str().unwrap();
        assert_eq!(action(queued_id, "cancel").await["cancellation_requested"], true);
        let result = tokio::time::timeout(Duration::from_secs(4), action(queued_id, "wait")).await.unwrap();
        assert_eq!(result["job"]["state"], "cancelled");
        assert!(result["job"]["pid"].is_null());
        assert_eq!(action(holder_id, "status").await["job"]["state"], "running");
        action(holder_id, "cancel").await;
        assert_eq!(action(holder_id, "wait").await["job"]["state"], "cancelled");
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn keeper_run_code_allows_foreground_batch_while_background_is_live() {
        use crate::agy_mcp::jobs;
        use harness_process::keeper::*;

        // Only the keeper wire is simulated. Leave the detached batch open after
        // its first write until the real foreground Node exchange has committed.
        #[derive(Default)]
        struct Keeper {
            written: tokio::sync::Notify,
            release: AtomicBool,
        }
        impl KeeperProcesses for Keeper {
            fn spawn(&self, _: SpawnProcess) -> std::io::Result<ProcessStatus> {
                self.status("")
            }
            fn status(&self, _: &str) -> std::io::Result<ProcessStatus> {
                Ok(ProcessStatus { pid: 42, running: true, exit_code: None, timed_out: false, endpoint: None })
            }
            fn read(&self, _: &str, _: OutputStream, offset: u64) -> std::io::Result<OutputChunk> {
                let mut frames = format!(
                    "{}\n{}\n",
                    json!({"type":"ready"}),
                    json!({
                        "type":"rpc_call", "call_id":"keeper-script", "req_id":"1", "tool":"h.write",
                        "args":{"path":"keeper.txt","content":"background"}
                    })
                );
                if self.release.load(Ordering::Acquire) {
                    frames
                        .push_str(&format!("{}\n", json!({"type":"exec_result","call_id":"keeper-script","ok":true})));
                }
                Ok(OutputChunk {
                    start: offset,
                    end: frames.len() as u64,
                    data: frames.as_bytes()[offset as usize..].to_vec(),
                    eof: false,
                })
            }
            fn write(&self, _: &str, bytes: &[u8]) -> std::io::Result<()> {
                let frame: Value = serde_json::from_slice(bytes).unwrap();
                if frame["type"] == "rpc_result" {
                    assert_eq!(frame["ok"], true, "{frame}");
                    self.written.notify_one();
                }
                Ok(())
            }
            fn stop(&self, id: &str) -> std::io::Result<ProcessStatus> {
                self.status(id)
            }
            fn forget(&self, _: &str) -> std::io::Result<()> {
                Ok(())
            }
        }

        let f = Fixture::new();
        let keeper = Arc::new(Keeper::default());
        f.service.registry.set_keeper_processes(keeper.clone()).unwrap();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        seed_origin(&f, &sid, "keeper-origin");
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let run = RunId::new("keeper-origin");
        let receipt = runner
            .execute_in_turn(
                &run,
                CallId::new("keeper-script"),
                "run_code".into(),
                json!({
                    "code":"await h.write('keeper.txt', 'background');", "background":true, "timeout_ms":20000,
                    "rationale":"Keep a detached script alive while a foreground batch commits",
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(!receipt.is_error, "{}", receipt.output);
        let receipt: Value = serde_json::from_str(&receipt.output).unwrap();
        let id = receipt["job_id"].as_str().unwrap();
        tokio::time::timeout(Duration::from_secs(5), keeper.written.notified()).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(6), runner.execute_in_turn(&run,
            CallId::new("front-script"), "run_code".into(), json!({
                "code":"await h.write('front.txt', 'foreground'); return 'done';", "background":false, "timeout_ms":3000,
                "rationale":"Check that the foreground owns an independent file batch",
            }), CancellationToken::new())).await.unwrap();
        assert_eq!(runner.jobs.get(&harness_types::JobId::new(id)).unwrap().state, JobState::Running);
        keeper.release.store(true, Ordering::Release);
        assert!(!result.is_error && result.output.contains("done"), "{}", result.output);
        assert_eq!(result.applied_file_changes, 1);
        let terminal = jobs::control(
            Some(&f.service.store),
            &sid,
            &runner.jobs,
            &json!({"job_id":id,"action":"wait","wait_ms":5000}),
            CancellationToken::new(),
        )
        .await;
        let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
        assert_eq!(terminal["job"]["state"], "succeeded", "{terminal}");
        let attributed: i64 = f.service.store.read_with(|c| Ok(c.query_row(
            "SELECT COUNT(*) FROM file_change WHERE json_extract(metadata_json,'$.bridge_job_id')=?1 AND path_key='keeper.txt'",
            [id], |row| row.get(0))?)).unwrap();
        assert_eq!(attributed, 1);
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn run_code_slot_timeout_identifies_holder_and_releases_script_lane() {
        use crate::agy_mcp::jobs;
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        seed_origin(&f, &sid, "slot-origin");
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let slot = runner.execution_slot.lock("job_id=slot-holder", None).await;
        let run = RunId::new("slot-origin");
        let strict = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_in_turn(
                &run,
                CallId::new("strict-wait"),
                "run_code".into(),
                json!({
                    "code":"return 'not executed';", "timeout_ms":50, "background":false,
                    "rationale":"Check that the execution slot wait respects the hard timeout",
                }),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        assert!(
            strict.is_error && strict.output.contains("TIMEOUT") && strict.output.contains("slot-holder"),
            "{}",
            strict.output
        );
        // Promotion needs a persisted origin. If it fails, do not await a
        // still-queued worker until the (much later) hard execution deadline.
        let refused = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_in_turn(
                &RunId::new("missing-origin"),
                CallId::new("failed-promotion"),
                "run_code".into(),
                json!({
                    "code":"return 'not executed';", "foreground_wait_ms":100, "timeout_ms":10000,
                    "rationale":"Report the slot owner when this turn cannot create a durable job",
                }),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        assert!(
            refused.is_error && refused.output.contains("TIMEOUT") && refused.output.contains("slot-holder"),
            "{}",
            refused.output
        );
        let promoted = runner
            .execute_in_turn(
                &run,
                CallId::new("soft-wait"),
                "run_code".into(),
                json!({
                    "code":"return 'released';", "foreground_wait_ms":150, "timeout_ms":5000,
                    "rationale":"Identify the current slot owner in the promotion receipt",
                }),
                CancellationToken::new(),
            )
            .await;
        drop(slot);
        let receipt: Value = serde_json::from_str(&promoted.output).unwrap();
        assert_eq!(receipt["blocked_by"], "job_id=slot-holder", "{receipt}");
        let terminal = jobs::control(
            Some(&f.service.store),
            &sid,
            &runner.jobs,
            &json!({"job_id":receipt["job_id"],"action":"wait","wait_ms":5000}),
            CancellationToken::new(),
        )
        .await;
        let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
        assert_eq!(terminal["job"]["state"], "succeeded", "{terminal}");
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn real_run_code_soft_wait_keeps_one_execution_and_hard_watchdog_still_wins() {
        use crate::agy_mcp::jobs::{self, TurnJobs};
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        seed_origin(&f, &sid, "script-origin");
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let parent = CancellationToken::new();
        let turn = TurnJobs::new("script-origin".into(), &parent);
        let (cmd, shell) = if cfg!(windows) {
            (
                "while (!(Test-Path release-script)) { Start-Sleep -Milliseconds 25 }; Write-Output same-script",
                "power_shell",
            )
        } else {
            ("while [ ! -f release-script ]; do sleep 0.025; done; echo same-script", "sh")
        };
        let mut args = json!({
            "code":format!("await h.write('script-once.txt','once'); console.log('live script output'); return await h.bash({}, {{shell: {}, timeout_ms:15000}});", json!(cmd), json!(shell)),
            "rationale":"Verify the same script survives foreground detachment", "foreground_wait_ms":600000, "timeout_ms":20000,
        });
        let launched = {
            let runner = runner.clone();
            tokio::spawn(async move {
                jobs::dispatch(
                    runner,
                    Some(&turn),
                    &CallId::new("soft-script"),
                    "run_code",
                    &mut args,
                    CancellationToken::new(),
                    Duration::from_secs(300),
                )
                .await
                .unwrap()
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            while !root.join("script-once.txt").is_file() && !launched.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(root.join("script-once.txt").is_file() && !launched.is_finished());
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(600001)).await;
        tokio::time::resume();
        let (receipt, detached) = tokio::time::timeout(Duration::from_secs(5), launched).await.unwrap().unwrap();
        assert!(detached && !receipt.is_error, "{}", receipt.output);
        let receipt: Value = serde_json::from_str(&receipt.output).unwrap();
        assert_eq!(receipt["detach_reason"], "foreground_timeout");
        let id = receipt["job_id"].as_str().unwrap();
        let queued = tokio::time::timeout(
            Duration::from_secs(2),
            runner.execute_in_turn(
                &RunId::new("script-origin"),
                CallId::new("lane-wait"),
                "run_code".into(),
                json!({
                    "code":"return 'not executed';", "background":false, "timeout_ms":50,
                    "rationale":"Report the managed script holding the resident Node lane",
                }),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        assert!(
            queued.is_error && queued.output.contains("TIMEOUT") && queued.output.contains(id),
            "{}",
            queued.output
        );
        // The write is attributed while the batch is still live, not only after commit.
        let attributed: i64 = f.service.store.read_with(|c| Ok(c.query_row(
            "SELECT COUNT(*) FROM file_change WHERE json_extract(metadata_json,'$.bridge_job_id')=?1 AND json_extract(metadata_json,'$.origin_run_id')='script-origin'",
            [id], |row| row.get(0))?)).unwrap();
        assert_eq!(attributed, 1);
        parent.cancel();
        std::fs::write(root.join("release-script"), "").unwrap();
        let query = json!({"job_id":id,"action":"wait"});
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
        )
        .await
        .unwrap();
        let result: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(result["job"]["state"], "succeeded");
        assert!(result["output"].as_str().unwrap().contains("same-script"));
        assert_eq!(std::fs::read_to_string(root.join("script-once.txt")).unwrap(), "once");
        let count: i64 = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM file_change WHERE path_key='script-once.txt'", [], |row| {
                    row.get(0)
                })?)
            })
            .unwrap();
        assert_eq!(count, 1, "the script must not be replayed after detachment");
        assert!(f.service.store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());

        let turn = TurnJobs::new("script-origin".into(), &CancellationToken::new());
        let strict = runner.execute_in_turn(&RunId::new("script-origin"), CallId::new("strict-script"), "run_code".into(), json!({
            "code":"try { await h.bash('echo not executed', {foreground_wait_ms:1}); return 'unexpected'; } catch (e) { return {code:e.code,message:e.message}; }",
            "timeout_ms":2000, "background":false, "rationale":"Verify strict run_code does not grant nested background capability",
        }), CancellationToken::new()).await;
        assert!(!strict.is_error, "{}", strict.output);
        let strict: Value = serde_json::from_str(&strict.output).unwrap();
        assert_eq!(strict["value"]["code"], "INVALID_ARGUMENT");
        assert!(strict["value"]["message"].as_str().unwrap().contains("omit both options"));
        assert!(strict.get("job_id").is_none());

        let mut hard_args = json!({"code":"while (true) {}", "timeout_ms":400, "foreground_wait_ms":10000,
            "rationale":"Verify the hard watchdog terminates a running script"});
        let (hard, detached) = tokio::time::timeout(
            Duration::from_secs(9),
            jobs::dispatch(
                runner.clone(),
                Some(&turn),
                &CallId::new("hard-first"),
                "run_code",
                &mut hard_args,
                CancellationToken::new(),
                Duration::from_secs(300),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!detached && hard.is_error && hard.output.contains("TIMEOUT"), "{}", hard.output);
        let explicit_args = json!({"code":"while (true) {}", "timeout_ms":400, "background":true,
            "rationale":"Verify detached jobs retain their hard watchdog"});
        let mut input = explicit_args;
        let (explicit, detached) = jobs::dispatch(
            runner.clone(),
            Some(&turn),
            &CallId::new("hard-detached"),
            "run_code",
            &mut input,
            CancellationToken::new(),
            Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(detached && !explicit.is_error, "{}", explicit.output);
        let explicit: Value = serde_json::from_str(&explicit.output).unwrap();
        assert_eq!(explicit["detach_reason"], "explicit");
        assert_eq!(explicit["promoted"], false);
        assert_eq!(explicit["foreground_timed_out"], false);
        let query = json!({"job_id":explicit["job_id"],"action":"wait"});
        let terminal = tokio::time::timeout(
            Duration::from_secs(9),
            jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
        )
        .await
        .unwrap();
        let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
        assert_eq!(terminal["job"]["state"], "timed_out", "{terminal}");
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn user_stop_cancels_background_run_code_started_by_that_run() {
        use crate::agy_mcp::jobs::{self, TurnJobs};
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        seed_origin(&f, &sid, "stop-origin");
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let parent = CancellationToken::new();
        let turn = TurnJobs::new("stop-origin".into(), &parent);
        let (cmd, shell) = if cfg!(windows) { ("Start-Sleep -Seconds 60", "power_shell") } else { ("sleep 60", "sh") };
        let mut args = json!({
            "code":format!("return await h.bash({}, {{shell: {}, timeout_ms:60000}});", json!(cmd), json!(shell)),
            "rationale":"Verify a user stop ends detached scripts", "background":true, "timeout_ms":60000,
        });
        let (receipt, detached) = jobs::dispatch(
            runner.clone(),
            Some(&turn),
            &CallId::new("stop-script"),
            "run_code",
            &mut args,
            CancellationToken::new(),
            Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(detached && !receipt.is_error, "{}", receipt.output);
        let id = serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap().to_owned();
        assert_eq!(runner.jobs.get(&harness_types::JobId::new(&id)).unwrap().state, JobState::Running);
        f.service
            .turn_interrupt(
                &f.admin,
                w11_review_tests::command("stop-bg", json!({"session_id":sid,"run_id":"stop-origin"})),
            )
            .await
            .unwrap();
        let query = json!({"job_id":id,"action":"wait"});
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
        )
        .await
        .unwrap();
        let result: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(result["job"]["state"], "cancelled", "{result}");
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn bridge_recovery_reconciles_notification_and_terminal_event_failpoints() {
        let f = Fixture::new();
        let sid = f.create();
        seed_origin(&f, &sid, "fault-origin");
        let store = &f.service.store;
        let jobs = JobRegistry::new(Some(store.clone()));
        jobs.attach_session(SessionId::new(&sid), None);
        let register = || {
            let id = jobs.register_bridge_job(
                JobKind::RunCode,
                "test crash window".into(),
                CancelToken::new(),
                "fault-origin",
            );
            assert!(jobs.promote(&id).unwrap());
            id
        };
        // Promotion must fail closed without a durably owned origin; no worker is launched here.
        let unowned =
            jobs.register_bridge_job(JobKind::RunCode, "missing origin".into(), CancelToken::new(), "missing-run");
        assert!(!jobs.promote(&unowned).unwrap());
        jobs.finish_job(&unowned, JobState::Failed, None, vec![], None);
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::write(root.join("crash-side-effect.txt"), "written once").unwrap();
        let before_notification = register();
        store.write_with(|tx, _| {
            tx.execute_batch("CREATE TEMP TRIGGER fail_bridge_notice BEFORE INSERT ON job_notification
                WHEN NEW.kind='job.bridge' BEGIN SELECT RAISE(ABORT, 'failpoint: before terminal and notification commit'); END;")?;
            Ok(())
        }).unwrap();
        jobs.finish_job_with_result(
            &before_notification,
            JobState::Succeeded,
            None,
            vec![],
            None,
            Some("not committed".into()),
            0,
        );
        assert!(store.get_job_notification(&format!("notif-job-{before_notification}")).unwrap().is_none());
        store
            .write_with(|tx, _| {
                tx.execute_batch("DROP TRIGGER fail_bridge_notice")?;
                Ok(())
            })
            .unwrap();

        let before_event = register();
        store
            .write_with(|tx, _| {
                tx.execute_batch(
                    "CREATE TEMP TRIGGER fail_bridge_event BEFORE INSERT ON event WHEN NEW.type='job.changed'
                AND json_extract(NEW.payload_json,'$.state')='succeeded'
                BEGIN SELECT RAISE(ABORT, 'failpoint: after terminal and notification commit'); END;",
                )?;
                Ok(())
            })
            .unwrap();
        jobs.finish_job_with_result(
            &before_event,
            JobState::Succeeded,
            None,
            vec![],
            None,
            Some("committed once".into()),
            0,
        );
        let notice_id = format!("notif-job-{before_event}");
        let original = store.get_job_notification(&notice_id).unwrap().unwrap();
        store
            .write_with(|tx, _| {
                tx.execute_batch("DROP TRIGGER fail_bridge_event")?;
                Ok(())
            })
            .unwrap();
        assert!(!f
            .events(&sid, "job.changed")
            .iter()
            .any(|ev| ev["job_id"] == before_event.as_str() && ev["state"] == "succeeded"));
        drop(jobs);
        let restarted = f.restart();
        recover_bridge_jobs(store, &restarted.dispatcher).unwrap();
        let receipt = store.get_job_notification(&format!("notif-job-{before_notification}")).unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["status"], "interrupted");
        let retained = store.get_job_notification(&notice_id).unwrap().unwrap();
        assert_eq!(original.payload, retained.payload);
        assert_eq!(std::fs::read_to_string(root.join("crash-side-effect.txt")).unwrap(), "written once");
        for (id, state) in [(before_notification, "interrupted"), (before_event, "succeeded")] {
            let events = f.events(&sid, "job.changed");
            assert_eq!(events.iter().filter(|ev| ev["job_id"] == id.as_str() && ev["state"] == state).count(), 1);
        }
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn no_op_files_rewind_preserves_cancelled_job_notification() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        script_reply(&f);
        assert_eq!(
            handle.submit_turn_channel(TurnRequest::new("before job")).await.unwrap().await.unwrap().unwrap().status,
            RunStatus::Succeeded
        );
        let target = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
        script_reply(&f);
        let later = handle
            .submit_turn_channel(TurnRequest::new("later turn with no file writes"))
            .await
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(later.status, RunStatus::Succeeded);
        let (stopped, stopping) = oneshot::channel();
        let cancel = CancelToken::new();
        cancel.register_abort_hook(move || {
            let _ = stopped.send(());
        });
        let job = jobs.register_bridge_job(JobKind::Exec, "no file writes".into(), cancel, later.run_id.as_str());
        assert!(jobs.promote(&job).unwrap());
        script_reply(&f);
        let settle = async {
            stopping.await.unwrap();
            jobs.finish_job(&job, JobState::Cancelled, None, vec![], None);
        };
        let params = w11_review_tests::command(
            "no-op-job-revert",
            json!({"session_id":sid,"target_checkpoint_id":target,"expected_seq":f.seq(&sid),"mode":"files_only"}),
        );
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(f.service.session_context_mutate(&f.admin, "session.revert", params), settle)
        })
        .await
        .unwrap();
        assert_eq!(outcome.unwrap_err().message, "NOTHING_TO_REVERT");
        wait_round(&mut rounds, 1).await;
        let receipt = f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap();
        assert!(receipt.delivered_at.is_some());
        let payload: Value = serde_json::from_str(&receipt.payload).unwrap();
        assert_eq!(payload["status"], "cancelled");
        assert_eq!(payload["origin_run_id"], later.run_id.as_str());
        assert!(payload["withdrawn"].is_null());
        assert!(f.events(&sid, "input.enqueued").iter().any(|e| e["role"] == "system_notification"));
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn a_job_wait_ends_when_the_user_sends_a_message_and_marks_a_result_it_returns_as_read() {
        let f = Fixture::new();
        let sid = f.create();
        seed_origin(&f, &sid, "wait-origin");
        let store = &f.service.store;
        let jobs = JobRegistry::new(Some(store.clone()));
        jobs.attach_session(SessionId::new(&sid), None);
        let id = jobs.register_bridge_job(JobKind::Exec, "long build".into(), CancelToken::new(), "wait-origin");
        assert!(jobs.promote(&id).unwrap());
        let args = json!({"job_id":id,"action":"wait"});
        let control = harness_runtime::TurnInputControl::default();
        let wait = crate::agy_mcp::jobs::control_in_turn(
            Some(store),
            &sid,
            &jobs,
            &args,
            CancellationToken::new(),
            Some(&control),
        );
        tokio::pin!(wait);
        // A background notice leaves the wait alone; a queued user message ends it and the job keeps running.
        control.enqueue(false);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("a background notice must not end the wait"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {},
        }
        control.mark_user_waiting();
        let result = tokio::time::timeout(Duration::from_secs(2), &mut wait).await.expect("the message ends the wait");
        let data: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(data["wait_interrupted"], true, "{data}");
        assert!(!jobs.get(&id).unwrap().state.is_terminal());
        let notice = format!("notif-job-{id}");
        assert!(store.get_job_notification(&notice).unwrap().is_none());

        jobs.finish_job_with_result(&id, JobState::Succeeded, Some(0), vec![], None, Some("build ok".into()), 0);
        let pending = store.get_job_notification(&notice).unwrap().unwrap();
        assert_ne!(serde_json::from_str::<Value>(&pending.payload).unwrap()["result_read"], true);
        // A finished job's status tells the model what the notice would.
        let status = json!({"job_id":id,"action":"status"});
        crate::agy_mcp::jobs::control(Some(store), &sid, &jobs, &status, CancellationToken::new()).await;
        assert_eq!(
            serde_json::from_str::<Value>(&store.get_job_notification(&notice).unwrap().unwrap().payload).unwrap()
                ["result_read"],
            true
        );
        let result = crate::agy_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new()).await;
        assert_eq!(serde_json::from_str::<Value>(&result.output).unwrap()["output"], "build ok");
        // Still pending for the idle delivery, which checkpoints the job's file changes.
        let read = store.get_job_notification(&notice).unwrap().unwrap();
        assert!(read.delivered_at.is_none());
        assert_eq!(
            serde_json::from_str::<Value>(&read.payload).unwrap()["result_read"],
            true,
            "a result the model has read must not cut its turn short"
        );
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn a_main_session_waits_a_minute_at_most_and_is_told_to_end_the_turn() {
        let f = Fixture::new();
        let sid = f.create();
        seed_origin(&f, &sid, "wait-origin");
        let store = &f.service.store;
        let jobs = JobRegistry::new(Some(store.clone()));
        jobs.attach_session(SessionId::new(&sid), None);
        let id = jobs.register_bridge_job(JobKind::Exec, "long build".into(), CancelToken::new(), "wait-origin");
        assert!(jobs.promote(&id).unwrap());
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = crate::agy_mcp::jobs::control(
            Some(store),
            &sid,
            &jobs,
            &json!({"job_id":id,"action":"wait","wait_ms":600000}),
            CancellationToken::new(),
        )
        .await;
        let waited = started.elapsed();
        tokio::time::resume();
        assert!(waited >= Duration::from_secs(60) && waited < Duration::from_secs(70), "{waited:?}");
        let data: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(data["wait_timed_out"], true);
        assert!(data["next"].as_str().unwrap().contains("end the turn"), "{data}");
        assert!(!jobs.get(&id).unwrap().state.is_terminal(), "the job keeps running");
        assert!(
            !crate::agy_mcp::jobs::woken_when_done(&format!("{sid}-subagent-1-run-2")),
            "a child is not woken, so it may wait longer"
        );
        f.shutdown().await;
    }
    #[harness_fixture_test::test]
    async fn bridge_job_cache_evicts_lru_and_wait_reads_persisted_blob() {
        let f = Fixture::new();
        let sid = f.create();
        seed_origin(&f, &sid, "cache-origin");
        // Exercise the real store without starting a worker to consume the notices.
        let store = &f.service.store;
        let jobs = JobRegistry::new(Some(store.clone()));
        jobs.attach_session(SessionId::new(&sid), None);
        let register =
            || jobs.register_bridge_job(JobKind::Exec, "cache test".into(), CancelToken::new(), "cache-origin");
        for _ in 0..140 {
            let foreground = register();
            jobs.finish_job(&foreground, JobState::Succeeded, Some(0), vec![], None);
            assert!(jobs.get(&foreground).is_none());
            assert!(!jobs.promote(&foreground).unwrap());
        }
        let running = register();
        assert!(jobs.promote(&running).unwrap());
        let oldest = register();
        assert!(jobs.promote(&oldest).unwrap());
        jobs.finish_job(&oldest, JobState::Succeeded, Some(0), vec![], None);
        let evicted = register();
        assert!(jobs.promote(&evicted).unwrap());
        let args = json!({"job_id":evicted,"action":"wait"});
        let wait = crate::agy_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new());
        tokio::pin!(wait);
        // Poll wait while the job is still running, then evict it before polling again.
        tokio::select! {
            biased;
            _ = &mut wait => panic!("wait returned before settlement"),
            _ = std::future::ready(()) => {},
        }
        let output = "日志".repeat(1000);
        jobs.finish_job_with_result(&evicted, JobState::TimedOut, None, vec![], None, Some(output.clone()), 0);
        assert!(jobs.get(&oldest).is_some());
        for _ in 0..127 {
            let id = register();
            assert!(jobs.promote(&id).unwrap());
            jobs.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
        }
        assert_eq!(jobs.list().len(), 129); // 128 durable terminal + one running
        assert_eq!(jobs.get(&running).unwrap().state, JobState::Running);
        assert!(jobs.get(&oldest).is_some());
        assert!(jobs.get(&evicted).is_none());
        let result = tokio::time::timeout(Duration::from_secs(2), &mut wait).await.unwrap();
        assert!(!result.is_error, "{}", result.output);
        let data: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(data["job"]["state"], "timed_out");
        assert_eq!(data["output"], output);
        // A new wait also finds the evicted job, but not from another session.
        let result = crate::agy_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new()).await;
        assert!(!result.is_error);
        assert_eq!(serde_json::from_str::<Value>(&result.output).unwrap()["output"], output);
        let result =
            crate::agy_mcp::jobs::control(Some(store), "wrong-session", &jobs, &args, CancellationToken::new()).await;
        assert!(result.is_error);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn failed_wake_keeps_late_writes_revertible_without_acknowledging_receipt() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "before-B");
        let job = jobs.register_bridge_job(JobKind::RunCode, "late write".into(), CancelToken::new(), "before-B");
        assert!(jobs.promote(&job).unwrap());

        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let scope = crate::agy_mcp::jobs::RunningJob {
            queue: Default::default(),
            id: job.clone(),
            origin: RunId::new("before-B"),
            execution: Default::default(),
            progress: Default::default(),
            full_output: Default::default(),
            exec_status: Default::default(),
        };
        let result = crate::agy_mcp::jobs::RUNNING_JOB.scope(scope, runner.execute(CallId::new("late-write"),"run_code".into(),json!({"code":"return await h.write('late.txt', 'before B');","rationale":"Verify restoration of a journalled file written before the checkpoint"}), CancellationToken::new())).await;

        assert_eq!(result.applied_file_changes, 1, "{}", result.output);

        script_reply(&f);
        assert_eq!(
            handle.submit_turn_channel(TurnRequest::new("checkpoint B")).await.unwrap().await.unwrap().unwrap().status,
            RunStatus::Succeeded
        );
        let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
        let (checkpoint_cut, prepared, completed): (i64, i64, i64) = f.service.store.read_with(|c| {
            Ok(c.query_row("SELECT cp.file_change_cut, fc.prepared_gseq, fc.completed_gseq FROM checkpoint cp CROSS JOIN file_change fc WHERE cp.id=?1 AND json_extract(fc.metadata_json,'$.bridge_job_id')=?2", (checkpoint.as_str(), job.as_str()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
        }).unwrap();
        assert!(prepared <= checkpoint_cut && completed <= checkpoint_cut);
        script_reply(&f);
        *f.model.failure_after_script.lock().unwrap() =
            Some(ProviderError::Transport { message: "notification failed".into(), retryable: false });
        jobs.finish_job_with_result(&job, JobState::Succeeded, Some(0), vec![], None, Some("wrote late.txt".into()), 1);
        wait_round(&mut rounds, 1).await;
        let receipt = f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap();
        assert!(receipt.delivered_at.is_none(), "failed wake must not acknowledge model delivery");
        let data: String = f
            .service
            .store
            .read_with(|c| Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [job.as_str()], |r| r.get(0))?))
            .unwrap();
        let data: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(data["attribution"], "assigned");
        let wake_run = data["notification_run_id"].as_str().unwrap();
        let wake_checkpoint = data["checkpoint_id"].as_str().unwrap();
        let (status, wake_cut, membership): (String, i64, i64) = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT json_extract(f.payload_json,'$.status'), cp.file_change_cut, fc.checkpoint_gseq
                FROM event f JOIN checkpoint cp ON cp.session_id=f.stream_id CROSS JOIN file_change fc
                WHERE f.stream_id=?1 AND f.run_id=?2 AND f.type='run.finished' AND cp.id=?3
                AND json_extract(fc.metadata_json,'$.bridge_job_id')=?4",
                    (&sid, wake_run, wake_checkpoint, job.as_str()),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(status, "failed");
        assert!(wake_cut > checkpoint_cut);
        assert_eq!(membership, wake_cut);
        let workspace = f.service.sessions.lock().unwrap()[&sid].workspace_root.clone();
        assert!(workspace.join("late.txt").is_file());
        let params = w11_review_tests::command(
            "late-revert",
            json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"files_only"}),
        );
        f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
        assert!(!workspace.join("late.txt").exists());
        let result = runner.execute(CallId::new("another-write"), "run_code".into(),
            json!({"code":"return await h.write('another.txt', 'after first rewind');","rationale":"Exercise another journalled write before the second rewind"}),
            CancellationToken::new()).await;
        assert_eq!(result.applied_file_changes, 1, "{}", result.output);
        assert!(workspace.join("another.txt").is_file());
        let params = w11_review_tests::command(
            "late-revert-again",
            json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"files_only"}),
        );
        f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
        assert!(!workspace.join("late.txt").exists());
        assert!(!workspace.join("another.txt").exists());
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn queued_user_checkpoint_follows_failed_wake_and_keeps_its_write() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "before-wake");
        let job = jobs.register_bridge_job(JobKind::RunCode, "wake write".into(), CancelToken::new(), "before-wake");
        assert!(jobs.promote(&job).unwrap());
        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        *runner.policy_id.lock().unwrap() = "auto_approve".into();
        let scope = crate::agy_mcp::jobs::RunningJob {
            queue: Default::default(),
            id: job.clone(),
            origin: RunId::new("before-wake"),
            execution: Default::default(),
            progress: Default::default(),
            full_output: Default::default(),
            exec_status: Default::default(),
        };
        let result = crate::agy_mcp::jobs::RUNNING_JOB.scope(scope, runner.execute(CallId::new("wake-write"), "run_code".into(),
            json!({"code":"return await h.write('wake.txt', 'keep this');","rationale":"Journal a background write before the wake starts"}), CancellationToken::new())).await;
        assert_eq!(result.applied_file_changes, 1, "{}", result.output);
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        *f.model.failure_after_script.lock().unwrap() =
            Some(ProviderError::Transport { message: "wake failed".into(), retryable: false });
        script_reply(&f);
        script_reply(&f);
        jobs.finish_job_with_result(&job, JobState::Succeeded, Some(0), vec![], None, Some("wrote wake.txt".into()), 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.model.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut request = TurnRequest::new("queued user input C").with_input_id("input-C");
        request.accepted_message_id = Some(MessageId::new("accepted-input-C"));
        let c = handle.submit_turn_channel(request).await.unwrap();
        let queued = handle.snapshot().await.unwrap();
        assert_eq!(queued.state, SessionActorState::Running);
        assert_eq!(queued.pending_turns, 1);
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
        release.notify_one();
        let c = tokio::time::timeout(Duration::from_secs(5), c).await.unwrap().unwrap().unwrap();
        assert_eq!(c.status, RunStatus::Succeeded);
        wait_round(&mut rounds, 1).await;
        let checkpoint_c = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
        let (wake_cut, c_cut, wake_finished, c_sealed, status): (i64, i64, i64, i64, String) = f.service.store.read_with(|db| {
            Ok(db.query_row("SELECT w.file_change_cut, c.file_change_cut, e.gseq, c.through_gseq, json_extract(e.payload_json,'$.status')
                FROM job j JOIN checkpoint w ON w.id=json_extract(j.result_json,'$.checkpoint_id')
                JOIN event e ON e.stream_id=j.session_id AND e.run_id=json_extract(j.result_json,'$.notification_run_id') AND e.type='run.finished'
                CROSS JOIN checkpoint c WHERE j.id=?1 AND c.id=?2", (job.as_str(), checkpoint_c.as_str()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?)
        }).unwrap();
        assert_eq!(status, "failed");
        assert!(wake_cut < c_cut && wake_finished < c_sealed);
        assert!(f
            .service
            .store
            .get_job_notification(&format!("notif-job-{job}"))
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some());
        let result = runner.execute(CallId::new("after-c"), "run_code".into(),
            json!({"code":"return await h.write('after-c.txt', 'revert this');","rationale":"Verify C keeps the background write while reverting a later regular write"}),
            CancellationToken::new()).await;
        assert_eq!(result.applied_file_changes, 1, "{}", result.output);
        let params = w11_review_tests::command(
            "revert-to-c",
            json!({"session_id":sid,"target_checkpoint_id":checkpoint_c,"expected_seq":f.seq(&sid),"mode":"files_only"}),
        );
        f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
        let workspace = f.service.sessions.lock().unwrap()[&sid].workspace_root.clone();
        assert_eq!(std::fs::read_to_string(workspace.join("wake.txt")).unwrap(), "keep this");
        assert!(!workspace.join("after-c.txt").exists());
        drop(runner);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn stale_notification_batch_is_refused_without_accepting_pending_member() {
        let f = Fixture::new();
        let sid = f.create();
        let notice = |id: &str| {
            let payload = json!({"job_id":id,"job_kind":"exec","status":"succeeded"});
            f.service.store.enqueue_job_notification(id, &sid, "job.bridge", &payload.to_string(), 1).unwrap();
            f.service.store.get_job_notification(id).unwrap().unwrap()
        };
        let pending = notice("pending-member");
        let stale = notice("withdrawn-member");
        f.service
            .store
            .write_with(|tx, _| {
                harness_store::mark_job_notification_delivered_in_tx(tx, "withdrawn-member", 2)?;
                Ok(())
            })
            .unwrap();
        assert!(accept_notifications(&f.service.store, &f.service.dispatcher, &[pending.clone(), stale], None)
            .unwrap()
            .is_none());
        assert!(f.events(&sid, "input.enqueued").is_empty());
        assert!(f.service.store.get_job_notification("pending-member").unwrap().unwrap().delivered_at.is_none());
        assert!(accept_notification(&f.service.store, &f.service.dispatcher, &pending).unwrap().is_some());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn provider_failed_wake_pauses_all_notifications_across_restart_until_user_succeeds() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let store = &f.service.store;
        let enqueue = |id: &str, kind: &str, token: &str| {
            let data = json!({"job_id": id,"job_kind":kind,"status":"failed","summary":token});
            assert!(store.enqueue_job_notification(id, &sid, kind, &data.to_string(), auth::now_ms()).unwrap());
        };
        let paused = || store.read_with(|db| harness_store::job_notifications::job_wakes_paused(db, &sid)).unwrap();
        let delivered = |id| store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some();
        let markers = ["ORIGINAL_NOTICE", "DAEMON_NOTICE", "COMMAND_NOTICE", "NEXT_CHILD_NOTICE"];
        *f.model.failure_after_script.lock().unwrap() = Some(ProviderError::RateLimited {
            message: "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore)".into(),
            retry_after_ms: None,
        });
        enqueue("first-child", "job.subagent", markers[0]);
        jobs.wake_notifications();
        wait_round(&mut rounds, 1).await;
        assert!(paused());
        assert!(!delivered("first-child"));
        let enqueued = f.events(&sid, "input.enqueued");
        assert_eq!(enqueued.len(), 1, "the failed card remains in the timeline");
        assert!(!handle
            .context_snapshot()
            .await
            .unwrap()
            .window_messages
            .iter()
            .any(|m| m.id.as_str() == enqueued[0]["message_id"].as_str().unwrap()));
        for ((id, kind), marker) in [("daemon", "daemon"), ("command", "job.bridge"), ("next-child", "job.subagent")]
            .into_iter()
            .zip(&markers[1..])
        {
            enqueue(id, kind, marker);
            jobs.wake_notifications();
        }
        wait_round(&mut rounds, 2).await;
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
        f.service.shutdown().await;
        let restarted = f.restart();
        let (jobs, mut rounds) = worker_state(&restarted, &sid);
        wait_round(&mut rounds, 1).await;
        assert!(paused());
        assert_eq!(f.events(&sid, "run.started").len(), 1);
        assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 4);

        // A failed user attempt does not clear the circuit or consume results.
        *f.model.failure_after_script.lock().unwrap() =
            Some(ProviderError::Transport { message: "still offline".into(), retryable: false });
        let submit = |command_id| {
            w11_review_tests::command(
                command_id,
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Check saved results"}]
                }),
            )
        };
        restarted.turn_send(&f.admin, submit("user-retry-failed")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(&sid, "run.finished").len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(paused());
        assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 4);
        script_reply(&f);
        restarted.turn_send(&f.admin, submit("user-retry-ok")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(&sid, "run.finished").len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!paused());
        for id in ["first-child", "daemon", "command", "next-child"] {
            assert!(delivered(id), "{id}");
        }
        let requests = f.model.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            let model_text = request.messages.iter().map(message_text).collect::<Vec<_>>().join("\n");
            for marker in markers {
                assert_eq!(model_text.matches(marker).count(), 1, "{model_text}");
            }
        }
        assert_eq!(f.events(&sid, "input.enqueued").iter().filter(|e| e["role"] == "system_notification").count(), 1);
        script_reply(&f);
        enqueue("normal-daemon", "daemon", "AFTER_RECOVERY_NOTICE");
        jobs.wake_notifications();
        tokio::time::timeout(Duration::from_secs(8), async {
            while !delivered("normal-daemon") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.model.requests.lock().unwrap().len(), 4);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn explicitly_deferred_subagent_result_waits_for_a_real_user_turn() {
        let f = Fixture::new();
        let sid = f.create();
        enqueue_subagent_result(&f, &sid, "parked", "child", "PARKED_RESULT_42", true, 1);
        let id = "notif-subagent-parked";
        let parked = f.service.store.get_job_notification(id).unwrap().unwrap();
        assert!(accept_notification(&f.service.store, &f.service.dispatcher, &parked).unwrap().is_none());
        f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        jobs.wake_notifications();
        wait_round(&mut rounds, 1).await;
        assert!(f.model.requests.lock().unwrap().is_empty());
        assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_none());

        submit_deferred_results_turn(&f, &sid, "new real input").await;
        let notes = latest_deferred_notes(&f);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("PARKED_RESULT_42"));
        assert_eq!(f.model.requests.lock().unwrap().len(), 1, "parked result must not start an auto-wake");
        assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn subagent_completions_keep_waking_without_user_input_after_twenty_turns() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);

        for n in 1..=21 {
            let child = format!("child-{n}");
            let id = format!("notif-subagent-{child}");
            let result = format!("result for {child}");
            script_reply(&f);
            enqueue_subagent_result(&f, &sid, &child, &child, &result, false, n);
            jobs.wake_notifications();
            // Settle each result before enqueueing the next so all 21 wakes are separate.
            tokio::time::timeout(Duration::from_secs(10), async {
                while f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("completion {n} did not wake the session"));
        }
        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 21);
        assert!(inputs.iter().all(|input| input["role"] == "system_notification"));
        assert_eq!(inputs[20]["notification"]["output"], "result for child-21");
        assert_eq!(f.model.requests.lock().unwrap().len(), 21);
        assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
        f.shutdown().await;
    }

    async fn submit_deferred_results_turn(f: &Fixture, sid: &str, label: &str) {
        let expected = f.events(sid, "run.finished").len() + 1;
        script_reply(f);
        f.service
            .turn_send(
                &f.admin,
                w11_review_tests::command(
                    label,
                    json!({
                        "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":label}]
                    }),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(sid, "run.finished").len() < expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.events(sid, "run.finished").last().unwrap()["status"], "succeeded");
    }

    fn latest_deferred_notes(f: &Fixture) -> Vec<String> {
        let requests = f.model.requests.lock().unwrap();
        let user =
            requests.last().unwrap().messages.iter().rfind(|m| matches!(m.source, Provenance::User { .. })).unwrap();
        user.blocks
            .iter()
            .filter_map(|b| match b {
                Block::HarnessNote { source, text } if source == "background_job" => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[harness_fixture_test::test]
    async fn deferred_results_are_bounded_and_the_paused_backlog_stays_parked() {
        let f = Fixture::new();
        let sid = f.create();
        let store = &f.service.store;
        let pause_key = format!("job_wake_paused:{sid}");
        store
            .write_with(move |tx, _| {
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true')", [&pause_key])?;
                Ok(())
            })
            .unwrap();
        let huge = "结果长".repeat(2500);
        for (id, kind, data) in [
            ("big-child", "job.subagent", huge.as_str()),
            ("big-command", "job.bridge", huge.as_str()),
            ("leftover", "daemon", "LEFTOVER_RESULT"),
        ] {
            let payload = json!({"job_id":id,"status":"succeeded","output":data,"output_refs":["ref"]});
            store.enqueue_job_notification(id, &sid, kind, &payload.to_string(), 1).unwrap();
        }
        submit_deferred_results_turn(&f, &sid, "recover-pause").await;
        assert!(!store.read_with(|db| harness_store::job_notifications::job_wakes_paused(db, &sid)).unwrap());
        let first = latest_deferred_notes(&f);
        assert_eq!(first.len(), 2);
        assert!(first.iter().map(|s| s.len()).sum::<usize>() <= 8 * 1024);
        assert!(first[0].contains("结果已截断") && first[0].contains("子代理 big-child 的会话记录"));
        assert!(first[1].contains("结果已截断") && first[1].contains("job(action: wait, job_id: big-command)"));
        let row = |id| store.get_job_notification(id).unwrap().unwrap();
        for id in ["big-child", "big-command"] {
            let receipt = row(id);
            assert!(receipt.delivered_at.is_some());
            assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["output"], huge);
        }
        let leftover = row("leftover");
        assert!(leftover.delivered_at.is_none());
        assert_eq!(serde_json::from_str::<Value>(&leftover.payload).unwrap()["deferred_until_user"], true);
        submit_deferred_results_turn(&f, &sid, "drain-leftover").await;
        let second = latest_deferred_notes(&f);
        assert_eq!(second.len(), 1);
        assert!(second[0].contains("LEFTOVER_RESULT"));
        assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
        assert_eq!(f.model.requests.lock().unwrap().len(), 2);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn context_rewind_reopens_discarded_deferred_deliveries_only_for_surviving_origins() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let store = &f.service.store;
        let enqueue = |id: &str, kind: &str, origin: Value| {
            let mut payload = origin;
            payload["job_id"] = json!(id);
            payload["deferred_until_user"] = json!(true);
            store.enqueue_job_notification(id, &sid, kind, &payload.to_string(), 1).unwrap();
        };
        seed_origin(&f, &sid, "surviving-origin");
        enqueue("already-kept", "job.bridge", json!({"origin_run_id":"surviving-origin"}));
        submit_deferred_results_turn(&f, &sid, "keep-delivery").await;
        let kept_checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
        let kept_seq: u64 = f.seq(&sid).parse().unwrap();
        seed_origin(&f, &sid, "rewound-origin");
        enqueue("bridge-valid", "job.bridge", json!({"origin_run_id":"surviving-origin"}));
        enqueue("bridge-invalid", "job.bridge", json!({"origin_run_id":"rewound-origin"}));
        enqueue("child-valid", "job.subagent", json!({"dispatch_seq":1}));
        enqueue("child-invalid", "job.subagent", json!({"dispatch_seq":kept_seq+1}));
        submit_deferred_results_turn(&f, &sid, "discard-delivery").await;
        let row = |id| store.get_job_notification(id).unwrap().unwrap();
        for id in ["already-kept", "bridge-valid", "bridge-invalid", "child-valid", "child-invalid"] {
            let receipt = row(id);
            assert!(receipt.delivered_at.is_some());
            assert!(
                serde_json::from_str::<Value>(&receipt.payload).unwrap()["deferred_delivery_message_id"].is_string()
            );
        }
        f.service.session_context_mutate(&f.admin,"session.revert",w11_review_tests::command("rewind-deferred",json!({
            "session_id":sid,"target_checkpoint_id":kept_checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"
        }))).await.unwrap();
        assert!(row("already-kept").delivered_at.is_some());
        for id in ["bridge-valid", "child-valid"] {
            let receipt = row(id);
            assert!(receipt.delivered_at.is_none(), "{id}");
            let payload = serde_json::from_str::<Value>(&receipt.payload).unwrap();
            assert!(payload["deferred_delivery_message_id"].is_null());
            assert_eq!(payload["deferred_until_user"], true);
        }
        for id in ["bridge-invalid", "child-invalid"] {
            let receipt = row(id);
            assert!(receipt.delivered_at.is_some(), "{id}");
            assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["withdrawn"], true);
        }
        f.service
            .session_context_mutate(
                &f.admin,
                "session.revert",
                w11_review_tests::command(
                    "undo-deferred-rewind",
                    json!({
                        "session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","undo":true
                    }),
                ),
            )
            .await
            .unwrap();
        for id in ["bridge-valid", "child-valid"] {
            assert!(row(id).delivered_at.is_some(), "{id}");
        }
        f.service.session_context_mutate(&f.admin,"session.revert",w11_review_tests::command("rewind-deferred-again",json!({
            "session_id":sid,"target_checkpoint_id":kept_checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"
        }))).await.unwrap();
        submit_deferred_results_turn(&f, &sid, "redeliver-survivors").await;
        let notes = latest_deferred_notes(&f);
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("bridge-valid"));
        assert!(notes[1].contains("child-valid"));
        assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn idle_actor_is_woken_by_job_completion() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Idle);
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        script_metered_reply(&f);
        let job = jobs.register_job(JobKind::Exec, "build <output>", CancelToken::default());
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        let id = format!("notif-job-{}", job.as_str());
        assert!(f.service.store.get_job_notification(&id).unwrap().is_some());
        wait_round(&mut rounds, 1).await;

        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["role"], "system_notification");
        assert_eq!(inputs[0]["notification"]["id"], id);
        assert!(!inputs[0]["text"].as_str().unwrap().contains("<task-notification>"));
        let row = f.service.store.get_job_notification(&id).unwrap().unwrap();
        assert!(row.delivered_at.is_some());
        assert_eq!(f.events(&sid, "run.started")[0]["input_ids"], json!([inputs[0]["input_id"]]));
        let finished = f.events(&sid, "run.finished");
        assert_eq!(finished[0]["status"], "succeeded");
        assert_eq!(finished[0]["usage"]["input_tokens"], 128);
        assert_eq!(finished[0]["usage"]["output_tokens"], 17);
        {
            let requests = f.model.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].messages.iter().any(|m| m.source == Provenance::CoreSynthetic
                && m.blocks.iter().any(|b| matches!(b, Block::Text { text } if
                    text.contains("<task-notification>") && text.contains("build &lt;output&gt;")))));
        }
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn failed_delivery_receipt_rolls_back_the_metered_terminal_event() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        f.service
            .store
            .write_with(|tx, _| {
                tx.execute_batch(
                    "CREATE TEMP TRIGGER fail_job_receipt BEFORE UPDATE OF delivered_at ON job_notification
                 BEGIN SELECT RAISE(ABORT, 'test receipt write failed'); END;",
                )?;
                Ok(())
            })
            .unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::Usage {
            usage: TokenUsage { input_tokens: 96, output_tokens: 17, ..Default::default() },
        }]);
        let job = jobs.register_job(JobKind::Exec, "metered job", CancelToken::default());
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.model.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let queued = handle.submit_turn_channel(TurnRequest::new("must not start before receipt")).await.unwrap();
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1);
        // One usage item, followed by the gated terminal item.
        release.notify_one();
        wait_round(&mut rounds, 1).await;
        assert!(matches!(queued.await.unwrap(), Err(RuntimeError::ActorClosed)));

        let id = format!("notif-job-{}", job.as_str());
        assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none());
        assert!(f.events(&sid, "run.finished").is_empty());
        assert!(f.events(&sid, "checkpoint.sealed").is_empty());
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
        f.shutdown().await;
    }

    /// 让一个通知回合的收尾写库失败，会话的执行体随之退出；期间排了一条用户消息。
    /// Fails the terminal commit of a notification turn, which ends the actor, with one user message queued.
    async fn session_whose_actor_exited(f: &Fixture) -> (String, String) {
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        f.service
            .store
            .write_with(|tx, _| {
                tx.execute_batch(
                    "CREATE TEMP TRIGGER fail_job_receipt BEFORE UPDATE OF delivered_at ON job_notification
                BEGIN SELECT RAISE(ABORT, 'test receipt write failed'); END;",
                )?;
                Ok(())
            })
            .unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
        script_reply(f);
        let job = jobs.register_job(JobKind::Exec, "lost receipt", CancelToken::default());
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        f.service
            .turn_send(&f.admin, plain_message("queued-before-exit", &sid, "queued before the exit"))
            .await
            .unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), async {
            while handle.snapshot().await.is_ok() || f.service.pending_submissions.lock().unwrap().contains_key(&sid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed commit must end the actor");
        f.service
            .store
            .write_with(|tx, _| {
                tx.execute_batch("DROP TRIGGER fail_job_receipt")?;
                Ok(())
            })
            .unwrap();
        assert!(f.events(&sid, "run.finished").is_empty());
        let run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
        (sid, run)
    }

    fn plain_message(id: &str, sid: &str, text: &str) -> Value {
        w11_review_tests::command(
            id,
            json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":text}]}),
        )
    }

    /// 以前执行体退出后，这个会话的每次发送都报内部错误，只能重启服务。
    /// Every send to a session whose actor had exited used to fail until the server restarted.
    #[harness_fixture_test::test]
    async fn sending_to_a_session_whose_actor_exited_rebuilds_it_and_loses_nothing() {
        let f = Fixture::new();
        let (sid, lost) = session_whose_actor_exited(&f).await;
        for _ in 0..4 {
            script_reply(&f);
        }
        f.service.turn_send(&f.admin, plain_message("after-exit", &sid, "sent after the exit")).await.unwrap();
        let texts = |request: &PreparedRequest| {
            request
                .messages
                .iter()
                .flat_map(|m| m.blocks.iter())
                .filter_map(|b| match b {
                    Block::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let seen = f.model.requests.lock().unwrap().last().map(&texts).unwrap_or_default();
                let delivered = f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty();
                if delivered && seen.contains("queued before the exit") && seen.contains("sent after the exit") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the queued message, the new message and the lost notice must all be handled");
        let last = f.model.requests.lock().unwrap().last().map(&texts).unwrap();
        for text in ["queued before the exit", "sent after the exit"] {
            assert_eq!(last.matches(text).count(), 1, "{text} must reach the model once");
        }
        let ended: Vec<_> =
            f.events(&sid, "run.finished").into_iter().filter(|e| e["run_id"] == lost.as_str()).collect();
        assert_eq!(ended.len(), 1);
        assert_eq!((&ended[0]["status"], &ended[0]["reason"]), (&json!("cancelled"), &json!("会话意外中断，可重试")));
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn stop_ends_the_run_left_open_by_an_exited_actor() {
        let f = Fixture::new();
        let (sid, lost) = session_whose_actor_exited(&f).await;
        f.service
            .turn_interrupt(&f.admin, w11_review_tests::command("stop-exited", json!({"session_id":sid,"run_id":lost})))
            .await
            .unwrap();
        let ended = f.events(&sid, "run.finished");
        assert_eq!((ended.len(), &ended[0]["run_id"], &ended[0]["status"]), (1, &json!(lost), &json!("cancelled")));
        // 热部署排空前也要先重建，否则已退出的执行体会让每次切换都失败。
        // A hot switch rebuilds it first; an actor that never answers would fail every switch.
        assert!(f.service.live_handle(&sid).is_none());
        f.service.rebuild_exited_sessions();
        assert!(f.service.live_handle(&sid).is_some());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn cancelled_wake_seals_checkpoint_with_receipt() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "cancel-wake-origin");
        let job =
            jobs.register_bridge_job(JobKind::Exec, "cancel wake".into(), CancelToken::new(), "cancel-wake-origin");
        assert!(jobs.promote(&job).unwrap());
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        script_reply(&f);
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.model.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(handle.cancel_active_turn().await.unwrap());
        wait_round(&mut rounds, 1).await;
        assert!(f
            .service
            .store
            .get_job_notification(&format!("notif-job-{job}"))
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some());
        let terminal_status = f.service.store.read_with(|db| {
            Ok(db.query_row("SELECT json_extract(e.payload_json,'$.status') FROM job j
                JOIN checkpoint c ON c.id=json_extract(j.result_json,'$.checkpoint_id')
                JOIN event e ON e.stream_id=c.session_id AND e.run_id=json_extract(j.result_json,'$.notification_run_id')
                WHERE j.id=?1 AND e.type='run.finished' AND e.gseq>c.through_gseq", [job.as_str()], |r| r.get::<_, String>(0))?)
        }).unwrap();
        assert_eq!(terminal_status, "cancelled");
        f.shutdown().await;
    }

    /// 从界面停止作业时抢先改库，会让作业自己的结算落空：输出和完成通知都丢，模型不知道作业停了。
    /// Writing the row first on a UI stop made the job's own settlement a no-op, losing its output and notice.
    #[harness_fixture_test::test]
    async fn stopping_a_live_job_leaves_its_output_and_notice_to_its_settlement() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, _) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "stopped-job-origin");
        script_reply(&f);
        let cancel = CancelToken::new();
        let job = jobs.register_bridge_job(JobKind::Exec, "long build".into(), cancel.clone(), "stopped-job-origin");
        assert!(jobs.promote(&job).unwrap());
        let reply = f
            .service
            .job_cancel(&f.admin, w11_review_tests::command("stop-live-job", json!({"job_id":job,"session_id":sid})))
            .unwrap();
        assert_eq!(reply["cancelled"], true);
        assert!(cancel.is_cancelled());
        jobs.finish_job_with_result(
            &job,
            JobState::Cancelled,
            None,
            vec![],
            None,
            Some("partial build output".into()),
            0,
        );
        let id = job.to_string();
        let (state, result): (String, Option<String>) = f
            .service
            .store
            .read_with(move |c| {
                Ok(c.query_row("SELECT state,result_json FROM job WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?)
            })
            .unwrap();
        assert_eq!(state, "cancelled");
        assert!(result.unwrap_or_default().contains("partial build output"));
        assert!(f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().is_some());
        let ended: Vec<_> = f
            .events(&sid, "job.changed")
            .into_iter()
            .filter(|e| e["job_id"] == job.as_str() && e["state"] == "cancelled")
            .collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["output_summary"], "partial build output");
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn user_stop_keeps_old_and_late_receipts_without_starting_turns() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let store = &f.service.store;
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(release);
        script_reply(&f);
        let stopped = handle.submit_turn_channel(TurnRequest::new("stopped work")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(&sid, "run.started").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
        let enqueue = |i: u32| {
            let id = format!("old-receipt-{i}");
            let kind = if i.is_multiple_of(2) { "job.bridge" } else { "job.subagent" };
            let payload = json!({"job_id":id,"job_kind":kind,"status":"succeeded","origin_run_id":run,"summary":format!("OLD_RESULT_{i}")});
            assert!(store.enqueue_job_notification(&id, &sid, kind, &payload.to_string(), auth::now_ms()).unwrap());
        };
        for i in 0..11 {
            enqueue(i);
        }
        // One notice was already admitted behind the old run before Stop acquired the gate.
        let row = store.get_job_notification("old-receipt-0").unwrap().unwrap();
        let queued = accept_notification(store, &f.service.dispatcher, &row).unwrap().unwrap();
        let receipt_reply = handle.submit_turn_channel(queued).await.unwrap();
        f.service
            .turn_interrupt(
                &f.admin,
                w11_review_tests::command(
                    "explicit-stop",
                    json!({
                        "session_id":sid,"run_id":run,"reason":"user_stop"
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(stopped.await.unwrap().unwrap().status, RunStatus::Cancelled);
        assert!(matches!(receipt_reply.await.unwrap(), Err(RuntimeError::JobWakeDeferred)));
        for i in 11..15 {
            enqueue(i);
        }
        let prior = *rounds.borrow_and_update();
        jobs.wake_notifications();
        wait_round(&mut rounds, prior + 1).await;
        assert_eq!(f.events(&sid, "run.started").len(), 1);
        assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 15);
        assert!(store
            .list_undelivered_job_notifications(Some(&sid))
            .unwrap()
            .iter()
            .all(|row| serde_json::from_str::<Value>(&row.payload).unwrap()["deferred_until_user"] == true));

        let before_user = f.model.requests.lock().unwrap().len();
        submit_deferred_results_turn(&f, &sid, "resume-after-stop").await;
        assert!(latest_deferred_notes(&f).iter().any(|note| note.contains("OLD_RESULT_")));
        assert_eq!(f.model.requests.lock().unwrap().len(), before_user + 1);
        // A callback from the stopped generation is still parked even after a successful user turn.
        enqueue(15);
        assert_eq!(
            serde_json::from_str::<Value>(&store.get_job_notification("old-receipt-15").unwrap().unwrap().payload)
                .unwrap()["deferred_until_user"],
            true
        );
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn busy_actor_queues_the_notice_and_delivers_it_after_the_active_turn() {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let release = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&release));
        script_reply(&f);
        script_reply(&f);
        let active = handle.submit_turn_channel(TurnRequest::new("ordinary input")).await.unwrap();
        assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Running);
        let job = jobs.register_job(JobKind::Exec, "finish during the turn", CancelToken::default());
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        // The notice is queued behind the running turn at once, so its card and tool-boundary delivery do not wait for idle.
        queued_behind_the_run(&f, &sid, &handle).await;
        assert_eq!(*rounds.borrow(), 0);
        release.notify_one();
        assert_eq!(active.await.unwrap().unwrap().status, RunStatus::Succeeded);
        wait_round(&mut rounds, 1).await;
        assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
        assert_eq!(f.model.requests.lock().unwrap().len(), 2);
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn startup_resumes_pending_notification_without_a_second_card() {
        let f = Fixture::new();
        let sid = f.create();
        let id = "pending-before-restart";
        let payload = json!({"job_id":"daemon-1","job_kind":"daemon","status":"failed"});
        assert!(f.service.store.enqueue_job_notification(id, &sid, "daemon", &payload.to_string(), 1).unwrap());
        let row = f.service.store.get_job_notification(id).unwrap().unwrap();
        // Simulate a process dying after the input/card commits but before the actor finishes.
        assert!(accept_notification(&f.service.store, &f.service.dispatcher, &row).unwrap().is_some());
        assert!(row.delivered_at.is_none());
        script_reply(&f);
        let restarted = f.restart();
        let (_, mut rounds) = worker_state(&restarted, &sid);
        wait_round(&mut rounds, 1).await;

        assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
        assert_eq!(f.events(&sid, "run.finished").len(), 1);
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
        assert!(restarted.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some());
        f.shutdown().await;
    }

    #[harness_fixture_test::test]
    async fn repeated_completion_and_queue_rescan_do_not_repeat_the_model_turn() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        let job = jobs.register_job(JobKind::Exec, "first", CancelToken::default());
        script_reply(&f);
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        wait_round(&mut rounds, 1).await;
        let id = format!("notif-job-{}", job.as_str());
        let row = f.service.store.get_job_notification(&id).unwrap().unwrap();
        assert!(row.delivered_at.is_some());
        assert!(!f.service.store.enqueue_job_notification(&id, &sid, &row.kind, &row.payload, 2).unwrap());
        let next = jobs.register_job(JobKind::Exec, "second", CancelToken::default());
        script_reply(&f);
        let prior_round = *rounds.borrow_and_update();
        jobs.finish_job(&next, JobState::Succeeded, Some(0), vec![], None);
        wait_round(&mut rounds, prior_round + 1).await;

        assert_eq!(f.service.store.get_job_notification(&id).unwrap().unwrap(), row);
        assert_eq!(f.events(&sid, "input.enqueued").len(), 2);
        assert_eq!(f.events(&sid, "run.finished").len(), 2);
        assert_eq!(f.model.requests.lock().unwrap().len(), 2);
        f.shutdown().await;
    }

    /// 线上：会话忙了一小时，攒下十几条守护进程结束通知，空闲后一条一个回合地送，白开了十几轮。
    /// A backlog of finished daemons and commands is delivered as one notice in one turn.
    #[harness_fixture_test::test]
    async fn a_backlog_of_daemon_and_command_notices_is_delivered_in_one_turn() {
        let f = Fixture::new();
        let sid = f.create();
        for n in 0..10i64 {
            let payload = json!({"version":1,"job_id":format!("daemon-{n}"),"job_kind":"daemon","status":"succeeded","summary":format!("BACKLOG_{n}_DONE")});
            assert!(f
                .service
                .store
                .enqueue_job_notification(&format!("notif-daemon-{n}"), &sid, "daemon", &payload.to_string(), 1 + n)
                .unwrap());
        }
        let payload = json!({"version":1,"job_id":"job-1","job_kind":"exec","status":"succeeded","summary":"COMMAND_DONE","applied_file_changes":1});
        assert!(f
            .service
            .store
            .enqueue_job_notification("notif-job-job-1", &sid, "job.bridge", &payload.to_string(), 20)
            .unwrap());
        script_reply(&f);
        // 重启后恢复积压的通知。 / A restart resumes the pending notices.
        let restarted = f.restart();
        let (_, mut rounds) = worker_state(&restarted, &sid);
        wait_round(&mut rounds, 1).await;

        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 1, "one notice for the whole backlog");
        assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 11);
        // 批里靠后的命令改过文件：改动数照样记在这条通知上，由这个回合做检查点。
        // A command later in the batch changed a file: the count is still carried by the notice, whose turn checkpoints it.
        assert_eq!(inputs[0]["notification"]["applied_file_changes"], 1);
        assert_eq!(f.events(&sid, "run.finished").len(), 1);
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one model turn for the whole backlog");
        let sent = serde_json::to_string(&requests[0].messages).unwrap();
        for mark in ["BACKLOG_0_DONE", "BACKLOG_9_DONE", "COMMAND_DONE"] {
            assert!(sent.contains(mark), "{mark}");
        }
        drop(requests);
        for id in (0..10).map(|n| format!("notif-daemon-{n}")).chain(["notif-job-job-1".to_owned()]) {
            assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_some(), "{id}");
        }
        f.shutdown().await;
    }

    /// 结果已经被 job wait 读过、又没有文件改动要记的通知，不再为它单开一个回合。
    /// A result the model already read, with no file changes to checkpoint, is settled without a turn.
    #[harness_fixture_test::test]
    async fn a_read_result_without_file_changes_is_settled_without_a_turn() {
        let f = Fixture::new();
        let sid = f.create();
        let read = json!({"version":1,"job_id":"job-read","job_kind":"exec","status":"succeeded","summary":"READ_ALREADY","result_read":true,"applied_file_changes":0});
        assert!(f
            .service
            .store
            .enqueue_job_notification("notif-job-job-read", &sid, "job.bridge", &read.to_string(), 1)
            .unwrap());
        // 有文件改动的仍然送达：那个回合给改动做检查点。 / One with file changes is still delivered: its turn checkpoints them.
        let changed = json!({"version":1,"job_id":"job-changed","job_kind":"exec","status":"succeeded","summary":"CHANGED_FILES","result_read":true,"applied_file_changes":1});
        assert!(f
            .service
            .store
            .enqueue_job_notification("notif-job-job-changed", &sid, "job.bridge", &changed.to_string(), 2)
            .unwrap());
        script_reply(&f);
        // 重启后恢复积压的通知。 / A restart resumes the pending notices.
        let restarted = f.restart();
        let (_, mut rounds) = worker_state(&restarted, &sid);
        wait_round(&mut rounds, 1).await;

        for id in ["notif-job-job-read", "notif-job-job-changed"] {
            assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some(), "{id}");
        }
        let inputs = f.events(&sid, "input.enqueued");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["notification"]["id"], "notif-job-job-changed");
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let sent = serde_json::to_string(&requests[0].messages).unwrap();
        assert!(sent.contains("CHANGED_FILES") && !sent.contains("READ_ALREADY"), "{sent}");
        drop(requests);
        f.shutdown().await;
    }

    /// 模型自己停掉的守护进程，终态已经在工具结果里：不再发结束通知。自己退出的照常通知。
    /// A daemon stopped on request already reported its final state as the tool result: no completion notice. One that exits by itself still notifies.
    #[harness_fixture_test::test]
    async fn a_daemon_stopped_on_request_sends_no_completion_notice() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let gateway = Arc::clone(&f.service.sessions.lock().unwrap()[sid.as_str()].session_tool_runner.gateway);
        let notices = || {
            f.service
                .store
                .read_with(|c| {
                    Ok(c.query_row(
            "SELECT COUNT(*),COUNT(delivered_at) FROM job_notification WHERE session_id=?1 AND kind='daemon'", [&sid],
            |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?)))?)
                })
                .unwrap()
        };
        gateway
            .lock()
            .unwrap()
            .daemon_start("keeper", "ping -n 60 127.0.0.1", harness_tools::DaemonStartOptions::default())
            .unwrap();
        let stopped = gateway.lock().unwrap().daemon_stop("keeper").unwrap();
        assert!(stopped.pid.is_none());
        assert_eq!(notices().0, 0, "the stop result already told the model");
        assert!(!f.events(&sid, "daemon.changed").is_empty(), "the UI still learns the daemon stopped");

        script_reply(&f);
        gateway
            .lock()
            .unwrap()
            .daemon_start("oneshot", "echo done", harness_tools::DaemonStartOptions::default())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while notices() != (1, 1) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a daemon that exits by itself is still reported");
        f.shutdown().await;
    }
}
