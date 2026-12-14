use super::*;
use crate::exec::keeper::{self, BashSlot, KeeperBash};
use harness_process::keeper::KeeperProcesses;

#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperBashHandoff {
    bash: KeeperBash,
    record: JobRecord,
    origin_run: String,
    call_id: Option<CallId>,
    cancelled: bool,
}

impl KeeperBashHandoff {
    pub fn prepare(&self, host: &dyn KeeperProcesses) -> std::io::Result<()> {
        self.bash.prepare(host)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperRunCodeJob {
    pub record: JobRecord,
    pub origin_run: String,
    pub call_id: CallId,
    pub cancelled: bool,
}

impl JobRegistry {
    pub fn keeper_for_run_code(&self, id: &JobId) -> Option<Arc<dyn KeeperProcesses>> {
        let host = self.keeper_processes.get()?;
        self.jobs
            .lock()
            .unwrap()
            .get(id.as_str())
            .filter(|e| e.record.kind == JobKind::RunCode && e.explicit_background)?;
        Some(host.clone())
    }

    /// Soft-wait/steer promotion must not move a live VM out of the brain.
    /// Choose a keeper guest before execution, but retain foreground admission.
    pub fn keeper_for_promotable_run_code(&self, id: &JobId) -> Option<Arc<dyn KeeperProcesses>> {
        let host = self.keeper_processes.get()?;
        if !self.has_durable_owner() { return None; }
        self.jobs.lock().unwrap().get(id.as_str()).filter(|e| {
            e.record.kind == JobKind::RunCode && e.origin_run.is_some() && e.call_id.is_some()
                && e.cancel.execution.is_some()
        })?;
        Some(host.clone())
    }

    pub fn keeper_run_code_identity(&self, id: &JobId) -> Option<KeeperRunCodeJob> {
        let jobs = self.jobs.lock().unwrap();
        let e = jobs.get(id.as_str())?;
        Some(KeeperRunCodeJob {
            record: e.record.clone(),
            origin_run: e.origin_run.clone()?,
            call_id: e.call_id.clone()?,
            cancelled: e.cancel.is_cancelled(),
        })
    }

    pub fn freeze_keeper_run_code(&self, id: &JobId) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(e) = jobs.get_mut(id.as_str()) else { return false };
        if !e.background || e.origin_run.is_none() || e.record.kind != JobKind::RunCode || e.record.state.is_terminal()
            || e.run_code_owner != RunCodeOwner::Worker {
            return false;
        }
        e.run_code_owner = RunCodeOwner::Frozen;
        true
    }

    /// Claim the right to force a terminal receipt under the same lock as freeze.
    /// A timeout must never publish on the old writer after a snapshot was taken.
    pub fn claim_run_code_timeout(&self, id: &JobId) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(e) = jobs.get_mut(id.as_str()) else { return true };
        if e.run_code_owner == RunCodeOwner::Frozen { return false; }
        e.run_code_owner = RunCodeOwner::Watchdog;
        true
    }

    /// A committed handoff transfers the sole right to publish the terminal receipt.
    pub fn release_keeper_run_code(&self, detach: bool) {
        self.jobs.lock().unwrap().retain(|_, e| {
            if e.run_code_owner != RunCodeOwner::Frozen { return true; }
            e.run_code_owner = RunCodeOwner::Worker;
            !detach
        });
    }

    pub fn restore_keeper_run_code(&self, saved: &KeeperRunCodeJob) -> CancelToken {
        let cancel = CancelToken::new();
        if saved.cancelled {
            cancel.cancel();
        }
        self.jobs.lock().unwrap().insert(
            saved.record.job_id.to_string(),
            JobEntry {
                record: saved.record.clone(),
                cancel: cancel.clone(),
                background: true,
                explicit_background: true,
                result: None,
                result_ref: None,
                origin_run: Some(saved.origin_run.clone()),
                call_id: Some(saved.call_id.clone()),
                settled: false,
                run_code_owner: RunCodeOwner::Worker,
                keeper_bash: None,
            },
        );
        cancel
    }
}

pub struct AdoptedBash {
    pub id: JobId,
    pub call_id: Option<CallId>,
    slot: BashSlot,
    cancel: CancelToken,
}

impl AdoptedBash {
    pub fn collect(
        &self,
        jobs: &JobRegistry,
        store: &Store,
    ) -> Result<crate::BashResult, crate::ToolsError> {
        keeper::collect_adopted(
            jobs.keeper_processes.get().unwrap().as_ref(),
            &self.slot,
            &self.cancel,
            jobs,
            store,
        )
    }
}

impl JobRegistry {
    pub fn set_keeper_processes(&self, host: Arc<dyn KeeperProcesses>) {
        assert!(
            self.keeper_processes.set(host).is_ok(),
            "keeper processes configured twice"
        );
    }

    pub(crate) fn keeper_for_bash(&self, id: &JobId) -> Option<&Arc<dyn KeeperProcesses>> {
        let host = self.keeper_processes.get()?;
        // Only the caller can select keeper ownership, before the process starts.
        // Automatic promotion and steer do not change the local fast path.
        self.jobs
            .lock()
            .unwrap()
            .get(id.as_str())
            .filter(|e| e.record.kind == JobKind::Exec && e.explicit_background)?;
        Some(host)
    }

    pub(crate) fn track_keeper_bash(&self, id: &JobId, pid: u32, slot: BashSlot) {
        let mut jobs = self.jobs.lock().unwrap();
        let entry = jobs
            .get_mut(id.as_str())
            .expect("managed bash job was registered before spawn");
        entry.record.pid = Some(pid);
        entry.keeper_bash = Some(slot);
    }

    pub fn has_hot_job_blocker_except<'a>(&self, handoff: impl IntoIterator<Item = &'a JobId>) -> bool {
        !self.hot_job_blockers_except(handoff).is_empty()
    }

    /// Jobs that block a hot handoff, as (job id, kind). Single source for the bool gate above.
    pub fn hot_job_blockers_except<'a>(&self, handoff: impl IntoIterator<Item = &'a JobId>) -> Vec<(JobId, JobKind)> {
        let handoff: std::collections::HashSet<_> = handoff.into_iter().collect();
        let mut out: Vec<_> = self.jobs.lock().unwrap().values().filter(|e| {
            if e.background && e.record.kind == JobKind::RunCode && handoff.contains(&e.record.job_id) {
                return false;
            }
            // Keep the old gate for brain-owned kinds. A keeper Bash that
            // just reached EOF still owns its final durable write until settled.
            match &e.keeper_bash {
                Some(slot) => !e.settled && !(e.background && slot.lock().unwrap().active()),
                None if e.background && e.origin_run.is_some() && e.record.kind == JobKind::RunCode => !e.settled,
                None => !e.record.state.is_terminal(),
            }
        }).map(|e| (e.record.job_id.clone(), e.record.kind)).collect();
        out.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        out
    }

    pub fn pause_keeper_bash(&self) -> Vec<KeeperBashHandoff> {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| {
                if !e.background || e.settled {
                    return None;
                }
                let bash = e.keeper_bash.as_ref()?.lock().unwrap().pause()?;
                Some(KeeperBashHandoff {
                    bash,
                    record: e.record.clone(),
                    origin_run: e.origin_run.clone().unwrap(),
                    call_id: e.call_id.clone(),
                    cancelled: e.cancel.is_cancelled(),
                })
            })
            .collect()
    }

    pub fn resume_keeper_bash(&self) {
        for e in self.jobs.lock().unwrap().values() {
            if let Some(slot) = &e.keeper_bash {
                slot.lock().unwrap().resume();
            }
        }
    }

    pub fn adopt_keeper_bash(&self, saved: KeeperBashHandoff) -> AdoptedBash {
        let cancel = CancelToken::new();
        if saved.cancelled {
            cancel.cancel();
        }
        let slot = saved.bash.slot();
        let id = saved.record.job_id.clone();
        let call_id = saved.call_id;
        self.jobs.lock().unwrap().insert(
            id.to_string(),
            JobEntry {
                record: saved.record,
                cancel: cancel.clone(),
                background: true,
                explicit_background: true,
                result: None,
                result_ref: None,
                origin_run: Some(saved.origin_run),
                call_id: call_id.clone(),
                settled: false,
                run_code_owner: RunCodeOwner::Worker,
                keeper_bash: Some(slot.clone()),
            },
        );
        AdoptedBash {
            id,
            call_id,
            slot,
            cancel,
        }
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use harness_process::keeper::{OutputChunk, OutputStream, ProcessStatus, SpawnProcess};
    use std::io;

    struct Keeper;
    impl KeeperProcesses for Keeper {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            unreachable!()
        }
        fn status(&self, _: &str) -> io::Result<ProcessStatus> {
            unreachable!()
        }
        fn read(&self, _: &str, _: OutputStream, _: u64) -> io::Result<OutputChunk> {
            unreachable!()
        }
        fn stop(&self, _: &str) -> io::Result<ProcessStatus> {
            unreachable!()
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn keeper_bash_selects_explicit_background_only() {
        let jobs = JobRegistry::new(None);
        let id = jobs.register_bridge_job(JobKind::Exec, "test".into(), CancelToken::new(), "run");
        let local = jobs.register_foreground_job(JobKind::Exec, "test", CancelToken::new());
        jobs.set_keeper_processes(Arc::new(Keeper));
        assert!(jobs.keeper_for_bash(&id).is_none());
        jobs.jobs
            .lock()
            .unwrap()
            .get_mut(id.as_str())
            .unwrap()
            .background = true;
        assert!(
            jobs.keeper_for_bash(&id).is_none(),
            "automatic promotion never changes ownership"
        );
        jobs.jobs
            .lock()
            .unwrap()
            .get_mut(id.as_str())
            .unwrap()
            .explicit_background = true;
        assert!(jobs.keeper_for_bash(&id).is_some());
        assert!(jobs.keeper_for_bash(&local).is_none());
    }
}
