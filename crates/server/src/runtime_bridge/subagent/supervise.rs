//! Watches a child with an actor, from its first turn to its report.

use super::hot_child::{HotChild, OwnedChild};
use super::*;
use harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX;
use harness_runtime::{stopped_by_model, TurnOutcome};

const CHILD_CANCELLED: &str = "The subagent was cancelled";

pub(super) type Reply = oneshot::Receiver<std::result::Result<TurnOutcome, RuntimeError>>;

/// How the watch begins.
pub(super) enum First {
    /// With the first message of the child.
    Start(TurnRequest),
    /// In the middle of a turn that a hot switch brought over.
    Attach(Reply),
}

struct Watch<'a> {
    host: &'a SessionToolRunner,
    registry: &'a Arc<ProviderRegistry>,
    child: Arc<OwnedChild>,
    /// The child as it was when the watch began.
    saved: HotChild,
    cancel: CancellationToken,
    changes: usize,
    /// The running turn brings a lead the reports of its members.
    notification: bool,
    timed_out: bool,
    stopped: Option<&'static str>,
    failure: Option<String>,
    unread: Vec<String>,
}

impl SessionToolRunner {
    pub(super) async fn supervise_child(
        &self,
        registry: &Arc<ProviderRegistry>,
        child: Arc<OwnedChild>,
        cancel: CancellationToken,
        pending: turns::PendingSubmission,
        first: First,
    ) -> api::Report {
        let saved = child.saved.lock().unwrap().clone();
        let mut watch = Watch {
            host: self,
            registry,
            changes: saved.changes,
            notification: saved.notification,
            child,
            saved,
            cancel,
            timed_out: false,
            stopped: None,
            failure: None,
            unread: Vec::new(),
        };
        let outcome = match watch.turns(pending, first).await {
            Ok(outcome) => outcome,
            Err(report) => return report,
        };
        let _ = watch.child.handle.shutdown().await;
        let report = watch.report(&outcome).await;
        registry.keep_daemons(&watch.saved.child_id, &report, &watch.child.runner);
        report
    }
}

impl Watch<'_> {
    /// One turn, or for the lead of a team one more whenever members have reported.
    async fn turns(
        &mut self,
        mut pending: turns::PendingSubmission,
        mut first: First,
    ) -> std::result::Result<TurnOutcome, api::Report> {
        let submissions = self.registry.pending_submissions.lock().unwrap().upgrade().expect("supervisor admission");
        let leads = self.saved.recipe.team_lead && self.saved.recipe.team_job.is_some();
        loop {
            let mut outcome = self.turn(first).await?;
            self.unread.extend(self.registry.bridge_mcp().unread_messages(&self.saved.child_id).await);
            self.record(&mut outcome, pending);
            let ended = self.stopped.is_some() || self.failure.is_some() || outcome.status != RunStatus::Succeeded;
            if ended || !leads {
                return Ok(outcome);
            }
            // No polling or secondary queue: hold this actor across idle, then reuse the
            // regular durable job notification and same actor/provider when members report.
            let Some(next) = self.next_reports().await else { return Ok(outcome) };
            self.notification = true;
            first = First::Start(next);
            pending = turns::PendingSubmission::new(Arc::clone(&submissions), self.saved.child_id.clone());
        }
    }

    /// One turn, up to its end or to the moment the child has to stop. A child without an outcome gets its report here.
    async fn turn(&mut self, first: First) -> std::result::Result<TurnOutcome, api::Report> {
        let child = Arc::clone(&self.child);
        let (mut reply, deadline) = match first {
            First::Start(request) => match child.handle.submit_turn_channel(request).await {
                Ok(reply) => {
                    child.execution.activity.touch();
                    (reply, None)
                }
                Err(error) => return Err(self.lost(&error.to_string()).await),
            },
            // The deadline came over together with the turn.
            First::Attach(reply) => (reply, self.saved.timeout_at),
        };
        let now = auth::now_ms();
        let remaining = deadline.map_or(self.saved.timeout_ms, |at| at.saturating_sub(now).max(0) as u64);
        {
            let mut saved = child.saved.lock().unwrap();
            saved.changes = self.changes;
            saved.notification = self.notification;
            saved.timeout_at = Some(now.saturating_add(remaining as i64));
        }
        let answer = tokio::select! {
            answer = &mut reply => answer,
            timed_out = self.must_stop(remaining) => {
                self.timed_out = timed_out;
                self.stopped = Some(if timed_out { CHILD_TIMED_OUT } else { CHILD_CANCELLED });
                let _ = child.handle.cancel_active_turn().await;
                reply.await
            }
        };
        if child.detached.load(Ordering::Acquire) {
            return Err(api::Report::error("detached child supervisor"));
        }
        match answer.map_err(|error| error.to_string()).and_then(|result| result.map_err(|error| error.to_string())) {
            Ok(outcome) => Ok(outcome),
            Err(error) => Err(self.lost(&error).await),
        }
    }

    /// Waits until the child has to stop: true at its deadline, false when it is cancelled.
    async fn must_stop(&self, remaining: u64) -> bool {
        let remaining = Duration::from_millis(remaining);
        let deadline = async {
            if self.saved.terminal.automatic {
                tokio::time::sleep(remaining).await;
            } else {
                let limit = Duration::from_millis(self.saved.timeout_ms);
                self.child.execution.activity.wait_idle_timeout_initial(limit, remaining).await;
            }
        };
        let timed_out = tokio::select! {
            _ = self.cancel.cancelled() => false,
            _ = deadline => true,
        };
        self.child.begin_stop().await;
        timed_out
    }

    /// Writes what the turn left in the session of the child.
    fn record(&mut self, outcome: &mut TurnOutcome, pending: turns::PendingSubmission) {
        // Completed steps are already written by the actor. Only salvage text
        // from an interrupted stream, otherwise its ledger would be duplicated.
        let uncommitted = {
            let work = self.child.execution.partial.lock().expect("partial");
            let streamed = work.current_text.as_str();
            if outcome.assistant_text.ends_with(streamed) {
                String::new()
            } else {
                streamed.to_owned()
            }
        };
        if self.saved.recipe.settings.calls_tools_itself() {
            self.record_error(outcome);
        }
        let run_id = outcome.run_id.clone();
        self.failure = turns::finalize_turn_outcome(
            &self.host.dispatcher,
            &self.host.store,
            self.registry,
            &self.saved.child_id,
            run_id.as_str(),
            &self.saved.recipe.features,
            outcome,
            pending,
            self.notification,
            Some(&uncommitted),
        )
        .err()
        .map(|error| error.to_string());
        self.changes += outcome.applied_file_changes;
    }

    /// A pause at the window limit and a stop by the model itself are reasons of the run, not errors.
    fn record_error(&self, outcome: &TurnOutcome) {
        let own_reason = |error: &str| error.contains(ROLLOVER_PAUSE_PREFIX) || stopped_by_model(error);
        let Some(error) = self.stopped.or(outcome.error.as_deref()).filter(|error| !own_reason(error)) else {
            return;
        };
        let code = if self.timed_out {
            "TIMEOUT"
        } else if self.cancel.is_cancelled() {
            "CANCELLED"
        } else {
            "SUBAGENT_FAILED"
        };
        let (child_id, run_id) = (&self.saved.child_id, outcome.run_id.as_str());
        let payload = json!({
            "code": code, "scope": "subagent", "session_id": child_id, "run_id": run_id,
            "message_key": error, "retryable": false, "terminal": true,
        });
        let now = auth::now_ms();
        let _ = commit_event(&self.host.dispatcher, child_id, "error.recorded", Some(run_id), payload, None, now);
    }

    /// The next message of a lead. None ends its work: every member has reported, or the lead has to stop.
    async fn next_reports(&mut self) -> Option<TurnRequest> {
        let reports = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                self.stopped = Some(CHILD_CANCELLED);
                return None;
            }
            reports = self.member_reports() => reports,
        };
        match reports {
            Ok(Some(mut next)) => {
                next.max_output_tokens = self.saved.max_output;
                return Some(next);
            }
            Ok(None) => {
                let child_id = &self.saved.child_id;
                match self.host.store.read_with(|db| harness_store::team::lead_has_pending_members(db, child_id)) {
                    Ok(false) => {}
                    Ok(true) => {
                        self.failure = Some(
                            "Lead has unprocessed member results; resume the lead when its route is available.".into(),
                        )
                    }
                    Err(error) => self.failure = Some(error.to_string()),
                }
            }
            Err(error) => self.failure = Some(error.to_string()),
        }
        None
    }

    /// Waits for reports of members, as the next message for their lead. None when no member is left.
    async fn member_reports(&self) -> Result<Option<TurnRequest>> {
        let child_id = &self.saved.child_id;
        loop {
            // Ask whether anyone is live before reading receipts: a member persists its
            // receipt before removing the live slot, so the last result cannot be missed.
            // A resumed lead can still have members launched by its previous actor: listen
            // to the existing member lifetimes, not to a parent-bound signal.
            let members: Vec<_> = {
                let runs = self.registry.subagent_runs.lock().expect("subagent runs");
                runs.values().filter(|run| run.parent == *child_id).map(|run| run.done.clone()).collect()
            };
            let rows = self.host.store.pending_subagent_notifications(child_id, auth::now_ms())?;
            if !rows.is_empty() {
                return job_notifications::accept_lead_notifications(
                    &self.host.store,
                    &self.host.dispatcher,
                    self.registry,
                    child_id,
                    &self.saved.recipe.provider_id,
                    &self.saved.recipe.model_id,
                    &rows,
                );
            }
            if members.is_empty() {
                return Ok(None);
            }
            let ended = members.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin);
            futures_util::future::select_all(ended).await;
        }
    }

    /// The report of a child whose turn ended without an outcome.
    async fn lost(&self, error: &str) -> api::Report {
        let _ = self.child.handle.shutdown().await;
        let changes = self.changes + self.uncollected_changes().await;
        let work = self.child.execution.partial.lock().expect("partial");
        api::Report {
            changes,
            usage: work.total_usage(),
            usage_is_partial: work.usage_is_partial(),
            actual_model: work.actual_model.clone(),
            timed_out: self.timed_out,
            cancelled: !self.timed_out && self.cancel.is_cancelled(),
            child_session: true,
            ..api::Report::error(self.stopped.unwrap_or(error))
        }
    }

    /// The report of a child whose actor is down: its answer, or what is left of work that did not finish.
    async fn report(&self, outcome: &TurnOutcome) -> api::Report {
        let changes = self.changes + self.uncollected_changes().await;
        let work = self.child.execution.partial.lock().expect("partial");
        let answer = self.without_notes(&outcome.final_assistant_text);
        let error = self.stopped.map(str::to_owned).or_else(|| self.failure.clone()).or_else(|| {
            if outcome.status != RunStatus::Succeeded {
                return Some(outcome.error.clone().unwrap_or_else(|| "The turn of the subagent did not finish".into()));
            }
            answer.trim().is_empty().then(|| "subagent returned no public answer".into())
        });
        let salvage = error.as_deref().and_then(|error| self.salvage(error, &work));
        let partial = salvage.is_some();
        let output = match (&error, salvage) {
            (None, _) => Ok(answer),
            (Some(_), Some(text)) => Ok(text),
            (Some(error), None) => Err(error.clone()),
        };
        api::Report {
            output,
            changes,
            usage: work.total_usage(),
            usage_is_partial: work.usage_is_partial(),
            actual_model: work.actual_model.clone(),
            timed_out: self.timed_out,
            cancelled: !self.timed_out && (self.stopped.is_some() || outcome.status == RunStatus::Cancelled),
            raw_error: error,
            partial,
            child_session: true,
            resume_fallback_reason: self.saved.resume_fallback_reason.clone(),
            unread: self.unread.clone(),
        }
    }

    /// File changes of tools that ended after the actor stopped collecting. Read them after its shutdown.
    async fn uncollected_changes(&self) -> usize {
        if !self.saved.recipe.settings.calls_tools_itself() {
            return 0;
        }
        let mcp = self.registry.bridge_mcp();
        // Once the child has its report, a rewind may restore the files: no tool may write after that.
        mcp.retire_subagent_turn(&self.saved.child_id);
        self.child.execution.activity.wait_inactive().await;
        let late = mcp.take_completed(&self.saved.child_id);
        late.into_iter().map(|(_, _, result)| result.applied_file_changes).sum()
    }

    fn without_notes(&self, text: &str) -> String {
        extract_notes_with_seqs(text, &self.saved.recipe.features, &BTreeSet::new()).cleaned_text
    }

    /// What a child that did not finish leaves to its parent: the open work, its last text, its ledger and its findings.
    fn salvage(&self, error: &str, work: &SubagentPartialState) -> Option<String> {
        let paused = !self.timed_out && error.contains(ROLLOVER_PAUSE_PREFIX);
        let (store, child_id) = (&self.host.store, self.saved.child_id.as_str());
        let mut sections = Vec::new();
        // An interruption leads with what is left, then the progress report.
        if paused {
            let open = unfinished_tasks(store, child_id);
            sections.push(format!("Open tasks of the ledger and their next steps:\n{}", bounded(&open, 6000)));
        }
        let texts = std::iter::once(&work.current_text).chain(work.completed_texts.iter().rev());
        if let Some(text) = texts.map(|text| self.without_notes(text)).find(|text| !text.trim().is_empty()) {
            let label = if paused {
                "Interim summary (the last text before the stop; it does not mean that the work was accepted)"
            } else {
                "Last text"
            };
            sections.push(format!("{label}:\n{}", bounded(&text, 6000)));
        }
        let ledger = recent_notes(store, child_id);
        if !ledger.trim().is_empty() {
            sections.push(format!("Ledger of the child session:\n{}", bounded(&ledger, 8000)));
        }
        if !work.tool_findings.is_empty() {
            let readonly = self.saved.recipe.settings.readonly;
            let label = if readonly { "Evidence from read-only tools" } else { "Evidence from tools" };
            sections.push(format!("{label}:\n{}", work.recent_findings(8000)));
        }
        if sections.is_empty() {
            return None;
        }
        let header = if self.timed_out {
            "Not finished: the subagent reached its time limit"
        } else if paused {
            // Without the type of the error, the first line says what happened.
            &error[error.find(ROLLOVER_PAUSE_PREFIX).unwrap_or(0)..]
        } else {
            error
        };
        Some(format!("[{header}]\n\n{}", sections.join("\n\n")))
    }
}

fn recent_notes(store: &Store, child_id: &str) -> String {
    let notes = store.read_with(|c| {
        let mut stmt = c.prepare(
            "SELECT content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 40",
        )?;
        let rows = stmt.query_map([child_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    });
    notes.unwrap_or_default().join("\n")
}

/// The latest state of each task in the ledger of the child, open ones only.
fn unfinished_tasks(store: &Store, child_id: &str) -> String {
    let rows = store.read_with(|c| {
        let mut stmt = c.prepare("SELECT task_key,status,content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 200")?;
        let rows = stmt.query_map([child_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    for (key, status, content) in rows {
        if key.as_ref().is_some_and(|key| !seen.insert(key.clone())) {
            continue;
        }
        if matches!(status.as_deref(), Some("done" | "revoked")) {
            continue;
        }
        let detail = match serde_json::from_str::<Value>(&content) {
            Ok(entry) if entry["title"].is_string() => format!(
                "{} — next step: {}",
                entry["title"].as_str().unwrap_or(""),
                entry["next_step"].as_str().filter(|v| !v.is_empty()).unwrap_or("not given")
            ),
            _ => content,
        };
        lines.push(format!("- [{}] {}", key.as_deref().unwrap_or("note"), bounded(&detail, 600)));
        if lines.len() == 12 {
            break;
        }
    }
    if lines.is_empty() {
        "The ledger has no open task; check each completion criterion.".into()
    } else {
        lines.join("\n")
    }
}
