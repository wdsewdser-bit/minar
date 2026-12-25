//! Calls that wait for a daemon of the keeper. A hot switch takes the wait along.

use super::*;

/// In the hot manifest only: the launch is immutable (the user-facing daemon name is not).
/// Bound the waiting budget to the original invocation, not when an adapter reattaches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperJobWait {
    pub job_id: String,
    pub deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<crate::daemon::DaemonStatus>,
}

type DaemonChanges = tokio::sync::watch::Receiver<crate::daemon::DaemonStatus>;

pub(super) type JobWaits = Arc<Mutex<HashMap<CallId, (KeeperJobWait, Option<DaemonChanges>)>>>;

pub struct KeeperWaitRegistration(JobRegistry, CallId);

impl Drop for KeeperWaitRegistration {
    fn drop(&mut self) {
        let removed = self.0.keeper_waits.lock().unwrap().remove(&self.1);
        // A completion notice may have been deferred while this wait was active.
        if removed.is_some() {
            self.0.wake_notifications();
        }
    }
}

impl JobRegistry {
    pub fn set_keeper_daemons(&self, source: crate::daemon::KeeperDaemonJobs) {
        assert!(self.keeper_daemons.set(source).is_ok(), "keeper daemons configured twice");
    }

    pub fn supports_keeper_jobs(&self) -> bool {
        self.keeper_daemons.get().is_some()
    }

    pub fn keeper_daemon(&self, id: &str) -> Option<DaemonChanges> {
        self.keeper_daemons.get()?.subscribe(id)
    }

    pub fn track_keeper_wait(
        &self,
        call: &CallId,
        wait: KeeperJobWait,
        changes: &DaemonChanges,
    ) -> KeeperWaitRegistration {
        self.keeper_waits.lock().unwrap().insert(call.clone(), (wait, Some(changes.clone())));
        KeeperWaitRegistration(self.clone(), call.clone())
    }

    pub fn hot_keeper_wait(&self, call: &CallId) -> Option<KeeperJobWait> {
        let waits = self.keeper_waits.lock().unwrap();
        let (wait, changes) = waits.get(call)?;
        let mut saved = wait.clone();
        if let Some(changes) = changes {
            let status = changes.borrow();
            if status.state != harness_types::events::DaemonState::Running {
                saved.finished = Some(status.clone());
            }
        }
        Some(saved)
    }

    pub fn restore_keeper_wait(&self, call: &CallId, wait: KeeperJobWait) {
        self.keeper_waits.lock().unwrap().insert(call.clone(), (wait, None));
    }

    pub fn claim_restored_keeper_wait(&self, call: &CallId) -> Option<(KeeperJobWait, KeeperWaitRegistration)> {
        let waits = self.keeper_waits.lock().unwrap();
        let (wait, changes) = waits.get(call)?;
        changes.is_none().then(|| (wait.clone(), KeeperWaitRegistration(self.clone(), call.clone())))
    }

    /// Read the notification queue while a wait cannot disappear between reading
    /// its durable receipt and deciding whether the owner should be woken.
    pub fn with_keeper_wait_jobs<R>(&self, f: impl FnOnce(&dyn Fn(&str) -> bool) -> R) -> R {
        let waits = self.keeper_waits.lock().unwrap();
        f(&|id| waits.values().any(|(wait, _)| wait.job_id == id))
    }
}
