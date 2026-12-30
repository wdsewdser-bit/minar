//! One delivery round: which queued notices may go now, and in which turns.

use super::*;

/// Resume cues are retried until this long after creation.
const RETRY_WINDOW_MS: i64 = 30 * 60_000;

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

fn is_resume_cue(kind: &str) -> bool {
    matches!(kind, "quota.resume" | "deploy.continue")
}

/// A finished command or daemon. All of them that wait share one notice and one turn.
fn is_finished_command(kind: &str) -> bool {
    kind != "job.subagent" && delivers_at_tool_boundary(kind)
}

/// The first notice of every turn this round should start, in order. The rest of a batch is read when its turn comes.
fn leads(rows: Vec<JobNotificationRecord>) -> Vec<JobNotificationRecord> {
    let mut leads: Vec<JobNotificationRecord> = Vec::new();
    let mut command = None;
    for row in rows {
        match row.kind.as_str() {
            // Child results also share one turn, at the position of the first one.
            "job.subagent" if leads.iter().any(|lead| lead.kind == row.kind) => {}
            kind if is_finished_command(kind) => command = command.or(Some(row)),
            kind if is_resume_cue(kind) => leads.insert(0, row),
            _ => leads.push(row),
        }
    }
    leads.extend(command);
    leads
}

/// How one turn of a round ended.
enum Delivery {
    /// Delivered, settled without a turn, or no longer due.
    Done,
    /// A resume cue whose session is not ready yet.
    Retry,
    /// The session takes no more notices for now.
    Stop,
}

/// What the checks under the admission gate decided.
enum Admission {
    Turn(Box<AdmittedTurn>),
    NoTurn(Delivery),
}

/// A turn whose card is stored. Its notices stay in flight for as long as this lives.
struct AdmittedTurn {
    request: TurnRequest,
    kind: String,
    notices: CarriedNotices,
    pending: turns::PendingSubmission,
}

/// Whether the quota rules let a notice start a turn now, and on which route.
enum RouteCheck {
    Open(Option<JobRoute>),
    Held,
}

impl Drain {
    pub(super) fn new(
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
            running: Default::default(),
            retry_armed: Default::default(),
            retry_attempt: AtomicU32::new(0),
            pause_timer: Default::default(),
        }
    }

    /// Run database work off the async workers: a busy writer can hold it for seconds.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let drain = Arc::clone(self);
        let running = Arc::clone(&self.running).read_owned().await;
        crate::blocking(move || {
            let result = work(&drain);
            drop(drain);
            drop(running);
            result
        })
        .await
    }

    pub(super) async fn round(self: &Arc<Self>, scope: Scope) -> Result<()> {
        let Some(mut rows) = self.blocking(move |drain| drain.due(scope)).await? else { return Ok(()) };
        // Coalesce bursts and give an active wait first use of its child report.
        if rows.iter().any(|row| row.kind == "job.bridge" || (scope == Scope::Running && row.kind == "job.subagent")) {
            tokio::time::sleep(Duration::from_millis(120)).await;
            rows = self.blocking(move |drain| drain.pending(scope)).await?;
        }
        // A hot-deploy or quota resume cue can be woken before its actor is idle or its source terminal is durable.
        // Nothing else is guaranteed to wake the worker again, so retry such a cue for a bounded time.
        let mut retry = false;
        for lead in leads(rows) {
            match self.deliver(scope, lead).await? {
                Delivery::Done => {}
                Delivery::Retry => retry = true,
                Delivery::Stop => break,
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

    fn paused(&self) -> Result<bool> {
        let paused =
            |conn: &rusqlite::Connection| harness_store::job_notifications::job_wakes_paused_for_quota(conn, &self.sid);
        Ok(self.store.read_with(paused)?)
    }

    /// What a round starts with, or None while the session is paused.
    fn due(&self, scope: Scope) -> Result<Option<Vec<JobNotificationRecord>>> {
        if self.paused()? && !self.end_pause()? {
            return Ok(None);
        }
        self.pending(scope).map(Some)
    }

    /// Ends the pause after a failed wake when its time is over. Before that, plans a round for then.
    fn end_pause(&self) -> Result<bool> {
        use harness_store::job_notifications::{end_due_wake_pause_in_tx, wake_retry_at};
        let Some(at_ms) = self.store.read_with(|conn| wake_retry_at(conn, &self.sid))? else { return Ok(false) };
        let now = auth::now_ms();
        if at_ms <= now {
            let sid = self.sid.clone();
            return Ok(self.store.write_with(move |tx, _| end_due_wake_pause_in_tx(tx, &sid, now))?);
        }
        // One timer for each pause, however many rounds ask.
        if self.pause_timer.swap(at_ms, Ordering::AcqRel) != at_ms {
            let (jobs, timer) = (self.jobs.clone(), Arc::clone(&self.pause_timer));
            let delay = Duration::from_millis((at_ms - now) as u64);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                // If the clock was set back meanwhile, the round finds the pause not over and needs another timer.
                let _ = timer.compare_exchange(at_ms, 0, Ordering::AcqRel, Ordering::Acquire);
                jobs.wake_notifications();
            });
        }
        Ok(false)
    }

    /// The undelivered notices this scope may admit, oldest first.
    pub(super) fn pending(&self, scope: Scope) -> Result<Vec<JobNotificationRecord>> {
        let (store, sid) = (&self.store, &self.sid);
        let mut rows = self.jobs.with_keeper_wait_jobs(|waiting| {
            let mut rows = store.list_undelivered_job_notifications(Some(sid))?;
            // The keeper queues completion before updating the wait's watch channel.
            // Give an active (or transferred) wait first use of its result.
            rows.retain(|row| row.kind != "daemon" || !waiting(&row.id));
            Ok::<_, harness_store::StoreError>(rows)
        })?;
        let inflight = self.inflight.lock().unwrap().clone();
        let mut read = Vec::new();
        rows.retain(|row| {
            let payload: Value = serde_json::from_str(&row.payload).unwrap_or_default();
            let result_read = payload["result_read"] == true;
            // A result the model already read with job wait or status, with no file changes to checkpoint, is settled
            // without a turn. A notice that does not state its file changes (a job lost to a restart) is delivered.
            let no_changes = row.kind == "daemon" || payload["applied_file_changes"].as_u64() == Some(0);
            if matches!(row.kind.as_str(), "job.bridge" | "daemon")
                && result_read
                && no_changes
                && !inflight.contains(&row.id)
            {
                read.push(row.id.clone());
                return false;
            }
            let in_scope = match scope {
                Scope::All => true,
                Scope::Urgent => notification_policy(&row.kind).is_some(),
                // A result the running turn already read does not cut that turn short.
                Scope::Running => delivers_at_tool_boundary(&row.kind) && !result_read,
            };
            in_scope && payload["deferred_until_user"] != true
        });
        if !read.is_empty() {
            self.settle_ids(read)?;
        }
        // A quota-owned pause lets only quota.* cues wake (or ride along); job/daemon notices stay held.
        if store.read_with(|conn| harness_store::job_notifications::job_wake_pause_quota_owned(conn, sid))? {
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

    /// End notices that need no turn.
    fn settle_ids(&self, ids: Vec<String>) -> Result<()> {
        self.store.write_with(move |tx, _| {
            let now = auth::now_ms();
            for id in &ids {
                harness_store::mark_job_notification_delivered_in_tx(tx, id, now)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn log_skipped(&self, lead: &JobNotificationRecord, reason: &str) {
        if is_resume_cue(&lead.kind) {
            eprintln!(
                "job wake skipped: session={} notification={} kind={} reason={reason}",
                self.sid, lead.id, lead.kind
            );
        }
    }

    /// Only a resume cue is tried again, and only for a while.
    fn not_yet(&self, lead: &JobNotificationRecord, reason: &str) -> Delivery {
        self.log_skipped(lead, reason);
        if is_resume_cue(&lead.kind) && auth::now_ms() - lead.created_at < RETRY_WINDOW_MS {
            Delivery::Retry
        } else {
            Delivery::Done
        }
    }

    /// Start the turn of `lead` and stay with it until its end is stored.
    async fn deliver(self: &Arc<Self>, scope: Scope, lead: JobNotificationRecord) -> Result<Delivery> {
        let gate = Arc::clone(&self.update_gate).lock_owned().await;
        let hot_drain = self.hot_drain.load(Ordering::Acquire);
        if hot_drain || self.rewinding.lock().unwrap().contains(&self.sid) {
            self.log_skipped(&lead, if hot_drain { "hot_drain" } else { "rewinding" });
            return Ok(Delivery::Stop);
        }
        if is_resume_cue(&lead.kind) && !self.handle.ready_for_job_wake().await.map_err(runtime_rpc_error)? {
            return Ok(self.not_yet(&lead, "not_ready"));
        }
        // The user's message took the notices of a pause along, and they stay undelivered until its turn ends. Queued
        // again, they would end that turn early and then start none of their own.
        let carried = self.handle.carried_notices().await.map_err(runtime_rpc_error)?;
        // The gate goes along: a round that is aborted here must not store a card after the gate is free again.
        let (gate, admission) = self.blocking(move |drain| Ok((gate, drain.admit(scope, &lead, &carried)?))).await?;
        let turn = match admission {
            Admission::Turn(turn) => *turn,
            Admission::NoTurn(end) => return Ok(end),
        };
        let AdmittedTurn { mut request, kind, notices, pending } = turn;
        let continuation = request.input_id.clone().filter(|_| kind == AUTO_WAKE_KIND);
        if continuation.is_some() {
            request.new_window = self.first_message(&request).await;
        }
        match submit_notification(&self.handle, request, &kind, gate).await? {
            SubmitOutcome::Turn(outcome) => self.finish(outcome, pending, continuation).await?,
            SubmitOutcome::Deferred if kind == "job.subagent" => {
                let ids = notices.ids.clone();
                self.blocking(move |drain| {
                    dismiss_read_subagent_notification(&drain.dispatcher, &drain.sid, &ids[0], &ids, auth::now_ms())
                })
                .await?;
            }
            SubmitOutcome::Settled | SubmitOutcome::Deferred => {}
        }
        drop(notices);
        Ok(if self.blocking(|drain| drain.paused()).await? { Delivery::Stop } else { Delivery::Done })
    }

    /// The first message of the new window that a continuation begins in, if the actor opens it.
    async fn first_message(&self, request: &TurnRequest) -> Option<String> {
        let wake = AutoHandoff::of(request.job_notification_meta.as_ref()?)?;
        let features = self.features.lock().expect("features").clone();
        let bridge_mcp = &self.registry.bridge_mcp;
        bridge_mcp.first_message_of_wake(&self.sid, &wake, &self.store, &self.dispatcher, &features).await
    }

    /// The checks and the durable admission of one turn. The caller holds the admission gate.
    fn admit(&self, scope: Scope, lead: &JobNotificationRecord, carried: &[String]) -> Result<Admission> {
        let (store, sid) = (&self.store, &self.sid);
        if lead.kind == "deploy.continue" {
            let payload: Value = serde_json::from_str(&lead.payload)?;
            if self.registry.chatgpt.current_account_key().as_deref() != payload["account"].as_str() {
                self.settle_ids(vec![lead.id.clone()])?;
                self.log_skipped(lead, "account_mismatch");
                return Ok(Admission::NoTurn(Delivery::Done));
            }
        }
        let rows = self.batch(scope, lead, carried)?;
        let Some(first) = rows.first() else {
            self.log_skipped(lead, "inflight_or_gone");
            return Ok(Admission::NoTurn(Delivery::Done));
        };
        let RouteCheck::Open(route) = self.route(first)? else {
            return Ok(Admission::NoTurn(Delivery::Done));
        };
        let available = store.read_with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state NOT IN ('archived','deleted'))",
                [sid],
                |r| r.get::<_, bool>(0),
            )?)
        })?;
        if !available {
            return Ok(Admission::NoTurn(Delivery::Stop));
        }
        let pending = turns::PendingSubmission::new(Arc::clone(&self.submissions), sid.clone());
        let Some(request) = accept_notifications(store, &self.dispatcher, &rows, route)? else {
            let reason =
                if is_resume_cue(&lead.kind) { admission_skip_reason(store, sid, first) } else { String::new() };
            return Ok(Admission::NoTurn(self.not_yet(lead, &reason)));
        };
        let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
        let notices = CarriedNotices::hold(&self.inflight, ids);
        Ok(Admission::Turn(Box::new(AdmittedTurn { request, kind: first.kind.clone(), notices, pending })))
    }

    /// The notices that go out with `lead` now. They are read again because the turns before this one took time: one may
    /// be delivered or read by now, which would refuse the whole batch, and new ones join. The ones that the running turn
    /// carries stay out.
    fn batch(
        &self,
        scope: Scope,
        lead: &JobNotificationRecord,
        carried: &[String],
    ) -> Result<Vec<JobNotificationRecord>> {
        let (store, sid) = (&self.store, &self.sid);
        // Before the read: a notice leaves this set only after it is marked as delivered.
        let inflight = self.inflight.lock().unwrap().clone();
        let mut rows = match lead.kind.as_str() {
            "deploy.continue" => vec![lead.clone()],
            "job.subagent" => store.pending_subagent_notifications(sid, auth::now_ms())?,
            "quota.resume" => {
                let children: BTreeSet<_> = store
                    .pending_subagent_notifications(sid, auth::now_ms())?
                    .into_iter()
                    .map(|child| child.id)
                    .collect();
                let mut rows = self.pending(Scope::All)?;
                rows.retain(|row| row.id == lead.id || is_finished_command(&row.kind) || children.contains(&row.id));
                // The cue leads the batch. Without it, the others wait for their own turn.
                match rows.iter().position(|row| row.id == lead.id) {
                    Some(at) if !inflight.contains(&lead.id) => rows[..=at].rotate_right(1),
                    _ => rows.clear(),
                }
                rows
            }
            kind if is_finished_command(kind) => {
                let mut rows = self.pending(scope)?;
                rows.retain(|row| is_finished_command(&row.kind));
                rows
            }
            _ => store.get_job_notification(&lead.id)?.filter(|row| row.delivered_at.is_none()).into_iter().collect(),
        };
        rows.retain(|row| !inflight.contains(&row.id) && !carried.contains(&row.id));
        Ok(rows)
    }

    /// The account, provider and model of the session's own next turn.
    fn session_route(&self) -> Result<Option<JobRoute>> {
        let route = quota_automation::notification_session_route(&self.store, &self.sid)?;
        Ok(route.and_then(|(provider, model)| {
            quota_automation::current_account(&self.registry, &provider, &model)
                .map(|account| (account.to_string(), provider, model))
        }))
    }

    fn route(&self, lead: &JobNotificationRecord) -> Result<RouteCheck> {
        if !lead.kind.starts_with("quota.") {
            let route = self.session_route()?;
            if let Some((account, provider, model)) = &route {
                if delivers_at_tool_boundary(&lead.kind)
                    && quota_automation::hold_shared_job_wake(&self.store, &self.sid, account, provider, model)?
                {
                    return Ok(RouteCheck::Held);
                }
            }
            return Ok(RouteCheck::Open(route));
        }
        let payload: Value = serde_json::from_str(&lead.payload)?;
        if quota_automation::stale_chatgpt_wrap(&self.registry, &payload) {
            dismiss_rotated_quota_wrap(&self.dispatcher, &self.sid, &lead.id, auth::now_ms())?;
            return Ok(RouteCheck::Held);
        }
        if !quota_automation::route_matches(&self.registry, &payload) {
            return Ok(RouteCheck::Held);
        }
        if lead.kind == "quota.resume" {
            // The payload names the depleted account, for the check above. The turn runs on the session's own route.
            return Ok(RouteCheck::Open(self.session_route()?));
        }
        let text = |key: &str| payload[key].as_str().map(str::to_owned);
        Ok(RouteCheck::Open(
            text("quota_account").map(|account| {
                (account, text("provider_id").unwrap_or_default(), text("model_id").unwrap_or_default())
            }),
        ))
    }

    /// Store how the turn ended, and let a finished continuation plan the next one.
    async fn finish(
        self: &Arc<Self>,
        mut outcome: harness_runtime::TurnOutcome,
        pending: turns::PendingSubmission,
        continuation: Option<String>,
    ) -> Result<()> {
        let features = self.features.lock().expect("features").clone();
        let outcome = self
            .blocking(move |drain| {
                let run_id = outcome.run_id.clone();
                turns::finalize_turn_outcome(
                    &drain.dispatcher,
                    &drain.store,
                    &drain.registry,
                    &drain.sid,
                    run_id.as_str(),
                    &features,
                    &mut outcome,
                    pending,
                    true,
                    None,
                )?;
                Ok(outcome)
            })
            .await?;
        if let Some(input) = continuation {
            turns::consider_auto_handoff(
                &self.registry,
                &self.store,
                &self.dispatcher,
                &self.update_gate,
                &self.rewinding,
                &self.sid,
                outcome.run_id.as_str(),
                &input,
                &outcome,
            )
            .await;
        }
        Ok(())
    }

    pub(super) fn arm_retry(&self) {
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
