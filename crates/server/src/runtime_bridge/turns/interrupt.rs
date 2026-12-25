//! turn.interrupt: a user stops a run, whatever holds it at that moment.

use super::persistence::{insert_dedupe_only_in_tx, lookup_dedupe_async};
use super::*;
use harness_runtime::actor::SessionActorState;
use harness_store::StoreError;

/// While it is held, the session takes no input and no change of its settings.
type SessionGate = tokio::sync::OwnedMutexGuard<()>;

impl RuntimeService {
    pub async fn turn_interrupt(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "turn.interrupt", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let param = |key: &str| params.get(key).and_then(Value::as_str);
        let sid = param("session_id").ok_or_else(Error::invalid)?;
        let run = param("run_id").filter(|run| !run.is_empty()).ok_or_else(Error::invalid)?;
        self.reject_while_rewinding(sid)?;

        let agy = self.registry.agy_bridge();
        let was_cancelling = agy.as_ref().is_some_and(|agy| agy.is_turn_cancelling(sid));
        // Settings and turn submissions share the gate with this RPC. A matching
        // live resident can receive its first stop before waiting for that gate.
        let signalled_early = match agy.clone() {
            Some(agy) => self.signal_resident(agy, sid, run).await?,
            None => false,
        };
        // A matched resident uses the actor's own cancellation token. Do not
        // hold its acknowledgement behind settings or an actor round trip.
        let resident_fast_stop = signalled_early && !was_cancelling;
        let gate = if resident_fast_stop { None } else { Some(self.session_gate(sid).lock_owned().await) };
        // An HTTP retry can queue behind the first execution before its reply
        // is stored. Never treat the same command as a second (force) stop.
        if gate.is_some() {
            if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
                return Ok(replayed);
            }
        }
        let live = self.running_actor(sid).await?;
        let (actor_cancelled, provider_signalled) = if resident_fast_stop {
            (false, false)
        } else {
            cancel_with_agy_fallback(agy.as_deref(), sid, Some(run), was_cancelling, async {
                match &live {
                    Some(handle) => handle.cancel_run(RunId::new(run)).await.map_err(|_| Error::internal()),
                    None => Ok(false),
                }
            })
            .await?
        };
        // A user stop also ends the bridge background jobs started by that run, even when the run
        // itself already finished. Bounded so a stuck job cannot hold the stop acknowledgement.
        let (mcp, origins) = (self.registry.bridge_mcp(), std::collections::HashSet::from([run.to_owned()]));
        let _ = tokio::time::timeout(Duration::from_secs(10), mcp.cancel_background(sid, Some(&origins))).await;

        let cancelled = signalled_early || actor_cancelled || provider_signalled;
        let gate = if cancelled {
            let fenced = signalled_early || actor_cancelled;
            self.settle_stopped_run(sid, run, fenced).await?;
            gate
        } else {
            if let Some(claude) = self.registry.claude_bridge() {
                signal_claude_run_cancel(&claude, run).await;
            }
            self.close_lost_runs(sid, live.as_ref(), gate).await?
        };
        self.accept_interrupt(cmd, cancelled, gate).await
    }

    /// Tells a resident AGY process to stop this run. False: it does not run it.
    async fn signal_resident(&self, agy: Arc<AgyBridge>, sid: &str, run: &str) -> Result<bool> {
        let (sid, run, store) = (sid.to_owned(), run.to_owned(), self.store.clone());
        crate::blocking(move || {
            Ok(agy.cancel_resident_run_now_with(&sid, &run, || {
                if let Err(error) = fence_job_wakes(&store, &sid, &run) {
                    eprintln!("could not fence receipts for stopped session {sid}: {error}");
                }
            }))
        })
        .await
    }

    /// The actor of the session, if it has one. Stopping a historical run must not instantiate its backend/model: that
    /// configuration may no longer exist, and its process-local actor is gone.
    async fn running_actor(&self, sid: &str) -> Result<Option<SessionActorHandle>> {
        let (service, sid) = (self.clone(), sid.to_owned());
        crate::blocking(move || {
            let exists: bool = service.store.read_with(|c| {
                let sql = "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')";
                Ok(c.query_row(sql, [&sid], |row| row.get(0))?)
            })?;
            if !exists {
                return Err(Error::not_found());
            }
            Ok(service.live_handle(&sid))
        })
        .await
    }

    /// Withdraws what still waits for the stopped run. `fenced`: whoever stopped it has already kept its jobs from
    /// waking the session again.
    async fn settle_stopped_run(&self, sid: &str, run: &str, fenced: bool) -> Result<()> {
        let (store, permissions) = (self.store.clone(), self.permissions.clone());
        let (sid, run) = (sid.to_owned(), run.to_owned());
        crate::blocking(move || {
            if !fenced {
                fence_job_wakes(&store, &sid, &run)?;
            }
            permissions.cancel_turn(&sid);
            Ok(())
        })
        .await
    }

    /// Nobody ran the run any more. If the session does nothing else either, runs that a crash left open are closed.
    /// The gate goes along, so that no new input is taken for one of them.
    async fn close_lost_runs(
        &self,
        sid: &str,
        live: Option<&SessionActorHandle>,
        gate: Option<SessionGate>,
    ) -> Result<Option<SessionGate>> {
        let idle = match live {
            None => true,
            Some(handle) => {
                let snapshot = handle.snapshot().await.map_err(|_| Error::internal())?;
                matches!(snapshot.state, SessionActorState::Idle)
            }
        };
        if !idle || self.pending_submissions.lock().expect("pending").contains_key(sid) {
            return Ok(gate);
        }
        let (service, sid) = (self.clone(), sid.to_owned());
        crate::blocking(move || {
            service.recover_interrupted(Some(&sid), "Stopped by the user")?;
            Ok(gate)
        })
        .await
    }

    /// Stores the answer to this command, so that a retry gets the same one.
    async fn accept_interrupt(
        &self,
        cmd: IdempotentCommand,
        cancelled: bool,
        gate: Option<SessionGate>,
    ) -> Result<Value> {
        let acceptance = json!({
            "operation_id": format!("op_{}", auth::random_secret()?),
            "status": if cancelled { "requested" } else { "already_terminal" },
        });
        let stored = serde_json::to_string(&acceptance)?;
        let store = self.store.clone();
        crate::blocking(move || {
            let _gate = gate;
            Ok(store.write_with(move |tx, _| {
                if let Some(earlier) = query_dedupe_in_tx(tx, &cmd)? {
                    return Ok(earlier);
                }
                insert_dedupe_only_in_tx(tx, &cmd, &stored)?;
                Ok(acceptance)
            })?)
        })
        .await
    }
}

/// The jobs of a stopped run keep their results, but these do not wake the session.
fn fence_job_wakes(store: &Store, sid: &str, run: &str) -> std::result::Result<(), StoreError> {
    let (sid, run) = (sid.to_owned(), run.to_owned());
    store.write_with(move |tx, _| {
        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(tx, &sid, &run, auth::now_ms())
    })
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
