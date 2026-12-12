//! Withdraw a specific plain-text input while it still belongs to the actor FIFO.
use super::persistence::{lookup_dedupe_async, runtime_rpc_error};
use super::*;

const NOT_PENDING: &str = "INPUT_NOT_PENDING";
const CANCEL_REASON: &str = "user_cancelled_before_delivery";

impl RuntimeService {
    pub async fn input_cancel(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Send)?;
        let cmd = parse_idempotent_command(device, "input.cancel", &params)?;
        // The input ID and its durable state are the revision here. The active
        // run can append events without making a different input the target.
        if params.get("expected_seq").is_some() {
            return Err(Error::invalid());
        }
        let id = |key| {
            params
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .map(str::to_owned)
                .ok_or_else(Error::invalid)
        };
        let sid = id("session_id")?;
        let input_id = id("input_id")?;
        let update_guard = self.update_gate.clone().lock_owned().await;
        if self.hot_drain.load(Ordering::Acquire) {
            return Err(Error::rpc(-32006, "HOT_DEPLOY_DRAINING"));
        }
        if let Some(replay) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replay);
        }
        self.reject_while_rewinding(&sid)?;
        let not_pending = || Error::rpc(-32019, NOT_PENDING);
        // Never start a provider, session, or preparation to cancel an input.
        let handle = self
            .sessions
            .lock()
            .expect("sessions")
            .get(&sid)
            .map(|session| session.handle.clone())
            .ok_or_else(not_pending)?;
        let store = self.store.clone();
        let dispatcher = self.dispatcher.clone();
        let reply = json!({"input_id":input_id, "status":"cancelled"});
        let saved_reply = reply.clone();
        let event_id = format!("evt_{}", auth::random_secret()?);
        let cancelled = handle
            .withdraw_queued_input(InputId::new(&input_id), move |message_id| {
                // Keep admission serialized even if the web socket closes before the
                // actor handles this command. The accepted reply is replayable.
                let _update_guard = update_guard;
                let accepted = commit_withdrawal(
                    &store,
                    cmd,
                    sid,
                    input_id,
                    message_id.to_string(),
                    event_id,
                    saved_reply,
                )
                .map_err(|error| match error {
                    harness_store::StoreError::CommandConflict { .. } => {
                        RuntimeError::InvalidArgument("COMMAND_CONFLICT".into())
                    }
                    other => other.into(),
                })?;
                // Waking readers is independent of the committed fence. A replay
                // projection failure must never leave a cancelled input runnable.
                if accepted {
                    dispatcher.notify_change();
                }
                Ok(accepted)
            })
            .await
            .map_err(|error| match error {
                RuntimeError::ActorClosed => not_pending(),
                RuntimeError::InvalidArgument(message) if message == "COMMAND_CONFLICT" => {
                    Error::rpc(-32009, "COMMAND_CONFLICT")
                }
                other => runtime_rpc_error(other),
            })?;
        if !cancelled {
            return Err(not_pending());
        }
        Ok(reply)
    }
}

fn commit_withdrawal(
    store: &Store,
    cmd: IdempotentCommand,
    sid: String,
    input_id: String,
    message_id: String,
    event_id: String,
    reply: Value,
) -> std::result::Result<bool, harness_store::StoreError> {
    let now = auth::now_ms();
    let payload = json!({
        "input_id": input_id, "message_id": message_id, "reason": CANCEL_REASON, "device_id": cmd.device_id,
    }).to_string();
    let reply = reply.to_string();
    // The source message gives an indexed ticket, not a scan of previous inputs.
    // Recheck the same terminal/claim barrier as startup recovery while holding
    // the single writer, including the exact run.started membership (not run ID).
    store.write_with(move |tx, _| {
        let still_pending: bool = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM message m
                 JOIN session s ON s.id=m.session_id
                 JOIN event e ON e.event_id=m.source_event_id AND e.stream_id=s.id
                 WHERE s.id=?1 AND s.parent_session_id IS NULL AND s.state NOT IN ('deleted','archived')
                   AND m.id=?3 AND m.role='user' AND e.type='input.enqueued'
                   AND json_extract(e.payload_json,'$.input_id')=?2
                   AND json_extract(e.payload_json,'$.admission_version')=1
                   AND json_extract(e.payload_json,'$.requested_delivery')='queue'
                   AND json_extract(e.payload_json,'$.cancelable_before_dispatch')=1
                   AND NOT EXISTS (
                       SELECT 1 FROM event d INDEXED BY event_stream_type_seq
                       WHERE d.stream_id=e.stream_id AND d.seq>e.seq
                         AND d.type IN ('input.dispatching','input.delivered','input.uncertain','input.cancelled','run.started')
                         AND ((d.type<>'run.started' AND json_extract(d.payload_json,'$.input_id')=?2)
                           OR (d.type='run.started' AND EXISTS (
                               SELECT 1 FROM json_each(d.payload_json,'$.input_ids') j WHERE j.value=?2))))
             )",
            (&sid, &input_id, &message_id), |r| r.get(0),
        )?;
        if !still_pending { return Ok(false); }
        let seq: i64 = tx.query_row(
            "UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
            [&sid], |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             VALUES (?1,?2,?3,'input.cancelled',1,?4,?5)",
            (&event_id, &sid, seq, now, &payload),
        )?;
        let gseq = tx.last_insert_rowid() as u64;
        if insert_dedupe_in_tx!(tx, &cmd, gseq, &reply)? != 1 {
            return Err(harness_store::StoreError::CommandConflict {
                device_id: cmd.device_id.to_string(), command_id: cmd.command_id.to_string(),
            });
        }
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::{Fixture, command};
    use tokio::sync::Notify;

    async fn wait_for(mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scripted queue barrier");
    }

    fn send(sid: &str, label: &str, text: &str) -> Value {
        command(
            label,
            json!({"session_id":sid, "delivery":"queue", "skip_prefetch":true,
            "content":[{"type":"text","text":text}]}),
        )
    }

    fn withdraw(sid: &str, label: &str, input: &Value) -> Value {
        command(
            label,
            json!({"session_id":sid,"input_id":input["input_id"]}),
        )
    }

    async fn pause_before_tool_boundary(f: &Fixture, sid: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&gate));
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("read-fixture"),
                name: "read".into(),
                input: json!({"path":"not-present"}),
            }],
            vec![ModelEvent::TextDelta {
                text: "current turn finished".into(),
            }],
        ]);
        f.service
            .turn_send(&f.admin, send(sid, "initial", "stay on this run"))
            .await
            .unwrap();
        wait_for(|| f.model.started_requests.lock().unwrap().len() == 1).await;
        gate
    }

    fn observed(f: &Fixture, text: &str) -> bool {
        f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .flat_map(|request| &request.messages)
            .flat_map(|message| &message.blocks)
            .any(|block| matches!(block, Block::Text {text: body} if body.contains(text)))
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removes_only_that_queued_text_and_replays_ack_after_restart() {
        use harness_types::DeviceScope;
        let f = Fixture::new();
        let sid = f.create();
        let gate = pause_before_tool_boundary(&f, &sid).await;
        let unwanted = f
            .service
            .turn_send(&f.admin, send(&sid, "unwanted", "NEVER_PUT_IN_PROMPT"))
            .await
            .unwrap();
        let keep = f
            .service
            .turn_send(&f.admin, send(&sid, "keep", "KEEP_IN_PROMPT"))
            .await
            .unwrap();
        let handle = f.service.ensure_session(&sid).unwrap();
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 2);
        let unreadable = f
            .service
            .input_cancel(
                &Device {
                    scopes: vec![DeviceScope::Read],
                    ..f.admin.clone()
                },
                withdraw(&sid, "read-cannot-cancel", &unwanted),
            )
            .await
            .unwrap_err();
        assert_eq!(unreadable.code, -32002);
        assert_eq!(
            f.service
                .input_cancel(
                    &f.admin,
                    withdraw("another-session", "wrong-session", &unwanted)
                )
                .await
                .unwrap_err()
                .message,
            NOT_PENDING
        );
        let params = withdraw(&sid, "cancel-one", &unwanted);
        let send_only = Device {
            scopes: vec![DeviceScope::Send],
            ..f.admin.clone()
        };
        let accepted = f
            .service
            .input_cancel(&send_only, params.clone())
            .await
            .unwrap();
        assert_eq!(
            accepted,
            json!({"input_id":unwanted["input_id"],"status":"cancelled"})
        );
        assert_eq!(
            f.service
                .input_cancel(&send_only, params.clone())
                .await
                .unwrap(),
            accepted
        );
        assert_eq!(
            f.service
                .input_cancel(&send_only, withdraw(&sid, "cancel-one", &keep))
                .await
                .unwrap_err()
                .message,
            "COMMAND_CONFLICT"
        );
        assert_eq!(
            f.service
                .input_cancel(&send_only, withdraw(&sid, "different-retry", &unwanted))
                .await
                .unwrap_err()
                .message,
            NOT_PENDING
        );
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1);
        assert_eq!(f.events(&sid, "input.cancelled").len(), 1);
        assert_eq!(
            f.events(&sid, "input.cancelled")[0]["reason"],
            CANCEL_REASON
        );
        gate.notify_one();
        wait_for(|| f.events(&sid, "run.finished").len() == 1).await;
        assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded");
        assert_eq!(
            f.events(&sid, "input.delivered")[0]["input_id"],
            keep["input_id"]
        );
        assert!(observed(&f, "KEEP_IN_PROMPT"));
        assert!(!observed(&f, "NEVER_PUT_IN_PROMPT"));

        f.service.shutdown().await;
        let restarted = f.restart();
        assert_eq!(
            restarted.input_cancel(&send_only, params).await.unwrap(),
            accepted
        );
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta {
                text: "post restart".into(),
            }]);
        restarted
            .turn_send(&f.admin, send(&sid, "after-restart", "new input"))
            .await
            .unwrap();
        wait_for(|| f.events(&sid, "run.finished").len() == 2).await;
        assert!(!observed(&f, "NEVER_PUT_IN_PROMPT"));
        assert_eq!(f.events(&sid, "input.cancelled").len(), 1);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_claim_wins_without_retracting_the_current_turn() {
        let f = Fixture::new();
        let sid = f.create();
        let gate = pause_before_tool_boundary(&f, &sid).await;
        let in_progress = Arc::new(Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&in_progress));
        let input = f
            .service
            .turn_send(&f.admin, send(&sid, "selected", "IN_STEP_PROMPT"))
            .await
            .unwrap();
        gate.notify_one();
        wait_for(|| {
            f.events(&sid, "input.dispatching")
                .iter()
                .any(|e| e["input_id"] == input["input_id"])
        })
        .await;
        assert_eq!(
            f.service
                .input_cancel(&f.admin, withdraw(&sid, "already-started", &input))
                .await
                .unwrap_err()
                .message,
            NOT_PENDING
        );
        assert!(f.events(&sid, "input.cancelled").is_empty());
        in_progress.notify_one();
        wait_for(|| f.events(&sid, "run.finished").len() == 1).await;
        assert_eq!(
            f.events(&sid, "input.delivered")[0]["input_id"],
            input["input_id"]
        );
        assert!(observed(&f, "IN_STEP_PROMPT"));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_cancellation_commit_does_not_remove_the_input() {
        let f = Fixture::new();
        let sid = f.create();
        let gate = pause_before_tool_boundary(&f, &sid).await;
        let input = f
            .service
            .turn_send(&f.admin, send(&sid, "persist", "KEEP_UNTIL_DURABLE"))
            .await
            .unwrap();
        f.service.store.write_with(|tx, _| {
            tx.execute_batch("CREATE TEMP TRIGGER deny_cancel BEFORE INSERT ON event WHEN new.type='input.cancelled' BEGIN SELECT RAISE(ABORT,'test failpoint'); END;")?;
            Ok(())
        }).unwrap();
        assert_eq!(
            f.service
                .input_cancel(&f.admin, withdraw(&sid, "failed-commit", &input))
                .await
                .unwrap_err()
                .code,
            -32603
        );
        assert!(f.events(&sid, "input.cancelled").is_empty());
        assert_eq!(
            f.service
                .ensure_session(&sid)
                .unwrap()
                .snapshot()
                .await
                .unwrap()
                .pending_turns,
            1
        );
        gate.notify_one();
        wait_for(|| f.events(&sid, "run.finished").len() == 1).await;
        assert!(observed(&f, "KEEP_UNTIL_DURABLE"));
        assert_eq!(
            f.events(&sid, "input.delivered")[0]["input_id"],
            input["input_id"]
        );
    }
}
