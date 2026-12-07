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
        // Strict foreground commands never get a managed ID. A promotable invocation
        // must start with the keeper, even if it finishes before the foreground budget.
        self.jobs
            .lock()
            .unwrap()
            .get(id.as_str())
            .filter(|e| e.record.kind == JobKind::Exec && e.origin_run.is_some())?;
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

    pub fn has_hot_job_blocker(&self) -> bool {
        self.jobs.lock().unwrap().values().any(|e| {
            // Keep the old gate for brain-owned kinds. A keeper Bash that
            // just reached EOF still owns its final durable write until settled.
            match &e.keeper_bash {
                Some(slot) => !e.settled && !(e.background && slot.lock().unwrap().active()),
                None => !e.record.state.is_terminal(),
            }
        })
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
                result: None,
                result_ref: None,
                origin_run: Some(saved.origin_run),
                call_id: call_id.clone(),
                settled: false,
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
