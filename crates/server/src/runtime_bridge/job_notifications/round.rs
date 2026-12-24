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
            retry_armed: Default::default(),
            retry_attempt: AtomicU32::new(0),
        }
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

    pub(super) async fn round(&self, scope: Scope) -> Result<()> {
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
            let accepted = {
                let (store, dispatcher, rows) = (store.clone(), self.dispatcher.clone(), rows.clone());
                crate::blocking(move || accept_notifications(&store, &dispatcher, &rows, route)).await?
            };
            let Some(request) = accepted else {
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
