//! Deliver the durable job-notification queue through the owning session actor.

use super::*;
use crate::bridge_mcp::window::{AutoHandoff, AUTO_WAKE_KIND, AUTO_WAKE_PROMPT, AUTO_WAKE_VALID};
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::{meta, JobNotificationRecord};
use harness_types::{
    tiers::{ModelSelector, OverrideDuration},
    JobNotificationPayload, MessageId,
};
use rusqlite::OptionalExtension;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI64, AtomicU32};
use tokio::sync::mpsc;

mod accept;
mod recover;
mod round;
mod settle;

pub(super) use accept::accept_lead_notifications;
#[cfg(test)]
pub(super) use accept::accept_notification;
use accept::accept_notifications;
pub(super) use recover::recover_bridge_jobs;
pub(super) use settle::{dismiss_read_subagent_notification, dismiss_rotated_quota_wrap};
use settle::{event_exists, settle_unreadable, unreadable};

impl RuntimeService {
    pub(super) fn resume_pending_job_notifications(&self) -> Result<()> {
        let sessions: BTreeSet<_> =
            self.store.list_undelivered_job_notifications(None)?.into_iter().map(|row| row.session_id).collect();
        for sid in sessions {
            if sessions::is_child_session(&self.store, &sid)? {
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
    running: Arc<tokio::sync::RwLock<()>>,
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

/// The account, provider and model of a turn.
type JobRoute = (String, String, String);

/// Notices held in flight until the run that carries them ends. No other round delivers them meanwhile.
#[derive(Default)]
pub(super) struct CarriedNotices {
    inflight: Arc<Mutex<BTreeSet<String>>>,
    ids: Vec<String>,
}

impl CarriedNotices {
    fn hold(inflight: &Arc<Mutex<BTreeSet<String>>>, ids: Vec<String>) -> Self {
        inflight.lock().unwrap().extend(ids.iter().cloned());
        Self { inflight: Arc::clone(inflight), ids }
    }

    /// Release the notices once the adopted run has replied.
    pub(super) fn until(self, reply: turns::TurnReply) -> turns::TurnReply {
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
    /// Read-locked by every database step on a blocking thread, which goes on when its round is aborted.
    running: Arc<tokio::sync::RwLock<()>>,
    /// A delayed re-wake for a skipped resume cue is pending (at most one per session).
    retry_armed: Arc<AtomicBool>,
    retry_attempt: AtomicU32,
    /// The end of the pause after a failed wake for which a timer runs, else 0.
    pause_timer: Arc<AtomicI64>,
}

pub(super) fn backoff(attempt: u32, base_ms: u64, cap_ms: u64) -> Duration {
    Duration::from_millis(base_ms.saturating_mul(1u64 << attempt.min(16)).min(cap_ms))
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

/// Completions, including child results, may follow the current tool batch.
pub(super) fn delivers_at_tool_boundary(kind: &str) -> bool {
    kind == "daemon" || kind.starts_with("job.")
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
        let _ = self.running.write().await;
    }

    /// A run adopted in a hot switch already carries these notices, and they stay undelivered until
    /// it ends. Queued again, they would end that run early and then start no turn of their own.
    pub(super) fn carry(&self, ids: &[String]) -> CarriedNotices {
        CarriedNotices::hold(&self.inflight, ids.to_vec())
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
        let (inflight, running) = (Arc::clone(&drain.inflight), Arc::clone(&drain.running));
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
            running,
            #[cfg(test)]
            rounds,
        }
    }
}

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
        return notification_outcome(reply.await.map_err(|e| Error::internal_because(e))?);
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
    notification_outcome(reply.await.map_err(|e| Error::internal_because(e))?)
}

fn notification_outcome(
    outcome: std::result::Result<harness_runtime::TurnOutcome, RuntimeError>,
) -> Result<SubmitOutcome> {
    match outcome {
        Err(RuntimeError::JobWakeDeferred) => Ok(SubmitOutcome::Deferred),
        other => Ok(SubmitOutcome::Turn(other.map_err(runtime_rpc_error)?)),
    }
}

#[cfg(test)]
mod tests;
