//! Deliver the durable job-notification queue through the owning session actor.

use super::*;
use harness_store::JobNotificationRecord;
use harness_types::{JobNotificationPayload, MessageId};
use std::collections::BTreeSet;
use tokio::sync::mpsc;

impl RuntimeService {
    pub(super) fn resume_pending_job_notifications(&self) -> Result<()> {
        let sessions: BTreeSet<_> = self.store.list_undelivered_job_notifications(None)?
            .into_iter().map(|row| row.session_id).collect();
        for sid in sessions {
            if let Err(error) = self.ensure_session(&sid) {
                // Leave the rows pending. Opening the session later also wakes its worker.
                eprintln!("could not resume job notifications for {sid}: {error}");
            }
        }
        Ok(())
    }
}

/// A single worker per actor serializes wakes and model turns without a delivery lock.
/// Dropping the session stops delivery; uncommitted rows survive shutdown/restart.
pub(super) struct NotificationWorker {
    task: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    rounds: tokio::sync::watch::Receiver<u64>,
}

impl Drop for NotificationWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl NotificationWorker {
    /// Wait for cancellation to release the worker's store and actor references.
    pub(super) async fn shutdown(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }

    pub(super) fn spawn(
        svc: &RuntimeService,
        sid: String,
        handle: SessionActorHandle,
        features: Arc<Mutex<HarnessFeatures>>,
        mut wake: mpsc::Receiver<()>,
    ) -> Self {
        let store = svc.store.clone();
        let dispatcher = svc.dispatcher.clone();
        let registry = Arc::clone(&svc.registry);
        let submissions = Arc::clone(&svc.pending_submissions);
        let update_gate = Arc::clone(&svc.update_gate);
        #[cfg(test)]
        let (round_tx, rounds) = tokio::sync::watch::channel(0);
        let task = tokio::spawn(async move {
            while wake.recv().await.is_some() {
                let result: Result<()> = async {
                    for row in store.list_undelivered_job_notifications(Some(&sid))? {
                        let gate = update_gate.lock().await;
                        let pending = turns::PendingSubmission::new(Arc::clone(&submissions), sid.clone());
                        let Some(request) = accept_notification(&store, &dispatcher, &row)? else {
                            continue;
                        };
                        let reply = handle.submit_turn_channel(request).await.map_err(runtime_rpc_error)?;
                        drop(gate);
                        let mut outcome = reply.await.map_err(|_| Error::internal())?.map_err(runtime_rpc_error)?;
                        let run_id = outcome.run_id.as_str().to_owned();
                        let features = features.lock().expect("features").clone();
                        turns::finalize_turn_outcome(
                            &dispatcher, &store, &registry, &sid, &run_id, &features,
                            &mut outcome, pending, Some(&row.id),
                        )?;
                    }
                    Ok(())
                }.await;
                if let Err(error) = result {
                    eprintln!("job notification delivery for {sid} failed: {error}");
                }
                #[cfg(test)]
                round_tx.send_modify(|n| *n += 1);
            }
        });
        Self { task, #[cfg(test)] rounds }
    }
}

fn accept_notification(
    store: &Store,
    dispatcher: &Dispatcher,
    row: &JobNotificationRecord,
) -> Result<Option<TurnRequest>> {
    let payload: JobNotificationPayload = serde_json::from_str(&row.payload)?;
    let summary = payload.summary.clone().unwrap_or_else(|| {
        format!("后台作业 {} 已结束，状态：{}。", payload.job_id, payload.status)
    });
    let mut prompt = String::from("<task-notification>\n");
    let mut field = |tag: &str, value: &str| {
        let value = value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        prompt.push_str(&format!("<{tag}>{value}</{tag}>\n"));
    };
    field("task-id", &payload.job_id);
    field("task-type", &payload.job_kind);
    field("status", &payload.status);
    if let Some(command) = &payload.command { field("command", command); }
    if let Some(code) = payload.exit_code { field("exit-code", &code.to_string()); }
    if let Some(port) = payload.port { field("port", &port.to_string()); }
    if let Some(error) = &payload.error { field("error", error); }
    field("summary", &summary);
    prompt.push_str("</task-notification>");
    let blocks = vec![Block::Text { text: prompt.clone() }];
    let content_ref = store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
    let input_id = format!("jinp_{}", row.id);
    let message_id = MessageId::new(format!("jmsg_{}", row.id));
    let event_id = format!("evt_jnotif_{}", row.id);
    let mut notification = serde_json::to_value(payload)?;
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
        "requested_delivery": "queue",
        "notification": notification,
    });
    let sid = row.session_id.clone();
    let id = row.id.clone();
    let message_id_tx = message_id.clone();
    let now = auth::now_ms();
    let accepted = dispatcher.commit(move |s| s.write_with(move |tx, _| {
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM job_notification WHERE id=?1 AND delivered_at IS NULL)",
            [&id], |r| r.get(0),
        )?;
        if !pending { return Ok(false); }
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
    if !accepted { return Ok(None); }
    let mut request = TurnRequest::new(prompt).with_input_id(input_id).with_content(blocks);
    request.accepted_message_id = Some(message_id);
    request.job_notification_meta = Some(notification);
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

    fn worker_state(svc: &RuntimeService, sid: &str) -> (JobRegistry, watch::Receiver<u64>) {
        let sessions = svc.sessions.lock().unwrap();
        let st = &sessions[sid];
        let jobs = st.session_tool_runner.gateway.lock().unwrap().jobs().clone();
        (jobs, st._job_notifications.rounds.clone())
    }

    async fn wait_round(rounds: &mut watch::Receiver<u64>, round: u64) {
        tokio::time::timeout(Duration::from_secs(10), rounds.wait_for(|n| *n >= round))
            .await.expect("job wake did not drain the queue").unwrap();
    }

    fn script_reply(f: &Fixture) {
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
            text: "The background job completed.".into(),
        }]);
    }

    fn script_metered_reply(f: &Fixture) {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "The background job completed.".into() },
            ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 96,
                    output_tokens: 17,
                    cache_read_tokens: 32,
                    ..Default::default()
                },
            },
        ]);
    }

    #[tokio::test]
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

    #[tokio::test]
    async fn failed_delivery_receipt_rolls_back_the_metered_terminal_event() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        f.service.store.write_with(|tx, _| {
            tx.execute_batch(
                "CREATE TRIGGER fail_job_receipt BEFORE UPDATE OF delivered_at ON job_notification
                 BEGIN SELECT RAISE(ABORT, 'test receipt write failed'); END;",
            )?;
            Ok(())
        }).unwrap();
        script_metered_reply(&f);
        let job = jobs.register_job(JobKind::Exec, "metered job", CancelToken::default());
        jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
        wait_round(&mut rounds, 1).await;

        let id = format!("notif-job-{}", job.as_str());
        assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none());
        assert!(f.events(&sid, "run.finished").is_empty());
        assert_eq!(f.model.requests.lock().unwrap().len(), 1);
        f.shutdown().await;
    }

    #[tokio::test]
    async fn busy_actor_delivers_only_after_the_active_turn() {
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
        assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Running);
        assert!(f.events(&sid, "input.enqueued").is_empty());
        assert_eq!(*rounds.borrow(), 0);
        release.notify_one();
        assert_eq!(active.await.unwrap().unwrap().status, RunStatus::Succeeded);
        wait_round(&mut rounds, 1).await;
        assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
        assert_eq!(f.model.requests.lock().unwrap().len(), 2);
        f.shutdown().await;
    }

    #[tokio::test]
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

    #[tokio::test]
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
}
