//! turn.interrupt: a user stops a run, whatever holds it at that moment.

use super::persistence::{insert_dedupe_only_in_tx, lookup_dedupe_async};
use super::*;

impl RuntimeService {
    pub async fn turn_interrupt(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "turn.interrupt", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }

        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let run_id = params
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(Error::invalid)?
            .to_owned();

        self.reject_while_rewinding(&session_id)?;
        let agy = self.registry.agy_bridge();
        let was_cancelling = agy.as_ref().is_some_and(|agy| agy.is_turn_cancelling(&session_id));
        // Settings and turn submissions share the gate with this RPC. A matching
        // live resident can receive its first stop before waiting for that gate.
        let signalled_early = if let Some(agy) = agy.clone() {
            let (sid, rid, store) = (session_id.clone(), run_id.clone(), self.store.clone());
            crate::blocking(move || {
                Ok(agy.cancel_resident_run_now_with(&sid, &rid, || {
                    let (session, run) = (sid.clone(), rid.clone());
                    if let Err(error) = store.write_with(move |tx, _| {
                        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(
                            tx,
                            &session,
                            &run,
                            auth::now_ms(),
                        )
                    }) {
                        eprintln!("could not fence receipts for stopped session {sid}: {error}");
                    }
                }))
            })
            .await?
        } else {
            false
        };
        // Stopping a historical run must not instantiate its backend/model: that
        // configuration may no longer exist, and its process-local actor is gone.
        // A matched resident uses the actor's own cancellation token. Do not
        // hold its acknowledgement behind settings or an actor round trip.
        let resident_fast_stop = signalled_early && !was_cancelling;
        let mut update_guard =
            if resident_fast_stop { None } else { Some(self.session_gate(&session_id).lock_owned().await) };
        // An HTTP retry can queue behind the first execution before its reply
        // is stored. Never treat the same command as a second (force) stop.
        if update_guard.is_some() {
            if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
                return Ok(replayed);
            }
        }
        let service = self.clone();
        let sid = session_id.clone();
        let live = crate::blocking(move || {
            let exists: bool = service.store.read_with(|c| {
                Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')", [&sid], |r| {
                    r.get(0)
                })?)
            })?;
            if !exists {
                return Err(Error::not_found());
            }
            Ok(service.live_handle(&sid))
        })
        .await?;
        let (actor_cancelled, provider_signalled) = if resident_fast_stop {
            (false, false)
        } else {
            cancel_with_agy_fallback(agy.as_deref(), &session_id, Some(&run_id), was_cancelling, async {
                match &live {
                    Some(handle) => handle.cancel_run(RunId::new(&run_id)).await.map_err(|_| Error::internal()),
                    None => Ok(false),
                }
            })
            .await?
        };
        let cancelled = signalled_early || actor_cancelled || provider_signalled;
        // A user stop also ends the bridge background jobs started by that run, even when the run
        // itself already finished. Bounded so a stuck job cannot hold the stop acknowledgement.
        {
            let origins = std::collections::HashSet::from([run_id.clone()]);
            let mcp = self.registry.agy_mcp();
            let _ =
                tokio::time::timeout(Duration::from_secs(10), mcp.cancel_background(&session_id, Some(&origins))).await;
        }
        if cancelled {
            if !actor_cancelled && !signalled_early {
                let store = self.store.clone();
                let (sid, rid) = (session_id.clone(), run_id.clone());
                crate::blocking(move || {
                    store.write_with(move |tx, _| {
                        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(tx, &sid, &rid, auth::now_ms())
                    })?;
                    Ok(())
                })
                .await?;
            }
            let permissions = self.permissions.clone();
            let sid = session_id.clone();
            crate::blocking(move || {
                permissions.cancel_turn(&sid);
                Ok(())
            })
            .await?;
        }
        if !cancelled {
            if let Some(claude) = self.registry.claude_bridge() {
                signal_claude_run_cancel(&claude, &run_id).await;
            }
        }
        if !cancelled {
            let idle = match &live {
                None => true,
                Some(handle) => matches!(
                    handle.snapshot().await.map_err(|_| Error::internal())?.state,
                    harness_runtime::actor::SessionActorState::Idle
                ),
            };
            let pending = self.pending_submissions.lock().expect("pending").get(&session_id).copied().unwrap_or(0);
            if idle && pending == 0 {
                let service = self.clone();
                let guard = update_guard.take();
                update_guard = crate::blocking(move || {
                    service.recover_interrupted(Some(&session_id), "用户停止")?;
                    Ok(guard)
                })
                .await?;
            }
        }
        let op_id = format!("op_{}", auth::random_secret()?);
        let status = if cancelled { "requested" } else { "already_terminal" };
        let acceptance = json!({
            "operation_id": op_id,
            "status": status,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let store = self.store.clone();
        crate::blocking(move || {
            let _update_guard = update_guard;
            Ok(store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                    return Ok(prev);
                }
                insert_dedupe_only_in_tx(tx, &cmd_clone, &acceptance_str)?;
                Ok(acceptance)
            })?)
        })
        .await
    }
}

/// Await the actor, then atomically bind escalation to the original run's receiver.
/// A snapshot, even after await, cannot authorize a session-level cancel.
/// Returns (actor_cancelled, backend_signalled) so callers can observe escalation.
pub(in crate::runtime_bridge) async fn cancel_with_agy_fallback<E>(
    agy: Option<&AgyBridge>,
    session_id: &str,
    expected_run_id: Option<&str>,
    was_cancelling: bool,
    cancel: impl std::future::Future<Output = std::result::Result<bool, E>>,
) -> std::result::Result<(bool, bool), E> {
    let cancelled = cancel.await?;
    let signalled = if was_cancelling || !cancelled {
        match (agy, expected_run_id) {
            (Some(agy), Some(run_id)) => agy.signal_run_cancel(session_id, run_id),
            _ => false,
        }
    } else {
        false
    };
    Ok((cancelled, signalled))
}

/// Claude already binds CancelStep's receiver to run_id under the active-turns lock.
async fn signal_claude_run_cancel(claude: &ClaudeBridge, run_id: &str) {
    use harness_providers::BackendControl;
    let _ = claude
        .command(harness_types::BackendCommand::CancelStep { run_id: RunId::new(run_id), step_id: StepId::new("") })
        .await;
}
