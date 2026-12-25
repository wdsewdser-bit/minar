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
    /// A frozen call waits for the result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    held: bool,
}

impl KeeperBashHandoff {
    pub fn is_held(&self) -> bool {
        self.held
    }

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
    /// A frozen call waits for the result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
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
        if !self.has_durable_owner() {
            return None;
        }
        self.jobs.lock().unwrap().get(id.as_str()).filter(|e| {
            e.record.kind == JobKind::RunCode
                && e.origin_run.is_some()
                && e.call_id.is_some()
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
            held: e.held,
        })
    }

    pub fn freeze_keeper_run_code(&self, id: &JobId) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(e) = jobs.get_mut(id.as_str()) else { return false };
        if !e.detached()
            || e.origin_run.is_none()
            || e.record.kind != JobKind::RunCode
            || e.record.state.is_terminal()
            || e.run_code_owner != RunCodeOwner::Worker
        {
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
        if e.run_code_owner == RunCodeOwner::Frozen {
            return false;
        }
        e.run_code_owner = RunCodeOwner::Watchdog;
        true
    }

    /// A committed handoff transfers the sole right to publish the terminal receipt.
    pub fn release_keeper_run_code(&self, detach: bool) {
        self.jobs.lock().unwrap().retain(|_, e| {
            if e.run_code_owner != RunCodeOwner::Frozen {
                return true;
            }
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
                background: !saved.held,
                held: saved.held,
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
    /// The call that waits for the result, if any.
    pub held_call: Option<CallId>,
    pub command: String,
    slot: BashSlot,
    cancel: CancelToken,
}

impl AdoptedBash {
    pub fn collect(&self, jobs: &JobRegistry, store: &Store) -> Result<crate::BashResult, crate::ToolsError> {
        keeper::collect_adopted(jobs.keeper_processes.get().unwrap().as_ref(), &self.slot, &self.cancel, jobs, store)
    }
}

impl JobRegistry {
    pub fn set_keeper_processes(&self, host: Arc<dyn KeeperProcesses>) {
        assert!(self.keeper_processes.set(host).is_ok(), "keeper processes configured twice");
    }

    /// The keeper, if it is to run this command: one asked to run in the background, and in a session that outlives this
    /// process also one that a bridge waits for. Such a command can move to the background, or to the next server during
    /// a hot switch, without being ended.
    pub(crate) fn keeper_for_bash(&self, id: &JobId) -> Option<&Arc<dyn KeeperProcesses>> {
        let host = self.keeper_processes.get()?;
        let durable = self.has_durable_owner();
        self.jobs.lock().unwrap().get(id.as_str()).filter(|e| {
            e.record.kind == JobKind::Exec
                && (e.explicit_background
                    || (durable && e.origin_run.is_some() && e.call_id.is_some() && e.cancel.execution.is_some()))
        })?;
        Some(host)
    }

    pub(crate) fn track_keeper_bash(&self, id: &JobId, pid: u32, slot: BashSlot) {
        let mut jobs = self.jobs.lock().unwrap();
        let entry = jobs.get_mut(id.as_str()).expect("managed bash job was registered before spawn");
        entry.record.pid = Some(pid);
        entry.keeper_bash = Some(slot);
    }

    pub fn has_hot_job_blocker_except<'a>(&self, handoff: impl IntoIterator<Item = &'a JobId>) -> bool {
        !self.hot_job_blockers_except(handoff).is_empty()
    }

    /// Jobs that block a hot handoff, as (job id, kind). Single source for the bool gate above.
    pub fn hot_job_blockers_except<'a>(&self, handoff: impl IntoIterator<Item = &'a JobId>) -> Vec<(JobId, JobKind)> {
        let handoff: std::collections::HashSet<_> = handoff.into_iter().collect();
        let mut out: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|e| {
                if e.detached() && e.record.kind == JobKind::RunCode && handoff.contains(&e.record.job_id) {
                    return false;
                }
                // Keep the old gate for brain-owned kinds. A keeper Bash that
                // just reached EOF still owns its final durable write until settled.
                match &e.keeper_bash {
                    Some(slot) => !e.settled && !(e.detached() && slot.lock().unwrap().active()),
                    None if e.detached() && e.origin_run.is_some() && e.record.kind == JobKind::RunCode => !e.settled,
                    None => !e.record.state.is_terminal(),
                }
            })
            .map(|e| (e.record.job_id.clone(), e.record.kind))
            .collect();
        out.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        out
    }

    pub fn pause_keeper_bash(&self) -> Vec<KeeperBashHandoff> {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| {
                if !e.detached() || e.settled {
                    return None;
                }
                let bash = e.keeper_bash.as_ref()?.lock().unwrap().pause()?;
                Some(KeeperBashHandoff {
                    bash,
                    record: e.record.clone(),
                    origin_run: e.origin_run.clone().unwrap(),
                    call_id: e.call_id.clone(),
                    cancelled: e.cancel.is_cancelled(),
                    held: e.held,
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
        let command = saved.record.command.clone();
        let call_id = saved.call_id;
        self.jobs.lock().unwrap().insert(
            id.to_string(),
            JobEntry {
                record: saved.record,
                cancel: cancel.clone(),
                background: !saved.held,
                held: saved.held,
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
        let held_call = call_id.clone().filter(|_| saved.held);
        AdoptedBash { id, call_id, held_call, command, slot, cancel }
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
    fn keeper_bash_selects_explicit_background_and_promotable_foreground_bridge_bash() {
        let jobs = JobRegistry::new(None);
        let id = jobs.register_bridge_job(JobKind::Exec, "test".into(), CancelToken::new(), "run");
        let local = jobs.register_foreground_job(JobKind::Exec, "test", CancelToken::new());
        jobs.set_keeper_processes(Arc::new(Keeper));
        assert!(jobs.keeper_for_bash(&id).is_none());
        jobs.jobs.lock().unwrap().get_mut(id.as_str()).unwrap().background = true;
        assert!(jobs.keeper_for_bash(&id).is_none(), "non-durable or unpromotable bridge job keeps local fast path");
        jobs.jobs.lock().unwrap().get_mut(id.as_str()).unwrap().explicit_background = true;
        assert!(jobs.keeper_for_bash(&id).is_some());
        assert!(jobs.keeper_for_bash(&local).is_none());

        // Durable managed session + bridge call + execution handle selects keeper for foreground bash.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path().join("store"))).unwrap();
        let managed = JobRegistry::new(Some(store));
        managed.attach_session(SessionId::new("sess-fg-bash"), None);
        managed.set_keeper_processes(Arc::new(Keeper));
        let fg_cancel = CancelToken::new().with_job_execution(JobExecution::default());
        let fg_id = managed
            .admit_bridge_call(JobKind::Exec, "cargo test".into(), fg_cancel, "run-1", &CallId::new("call-bash-1"))
            .unwrap();
        assert!(managed.keeper_for_bash(&fg_id).is_some());
        let unmanaged_fg = managed.register_foreground_job(JobKind::Exec, "local", CancelToken::new());
        assert!(managed.keeper_for_bash(&unmanaged_fg).is_none());
    }

    struct StatefulKeeper {
        exited: AtomicBool,
        forgotten: std::sync::atomic::AtomicUsize,
    }

    impl KeeperProcesses for StatefulKeeper {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            Ok(ProcessStatus { pid: 4242, running: true, exit_code: None, timed_out: false, endpoint: None })
        }
        fn status(&self, _: &str) -> io::Result<ProcessStatus> {
            let done = self.exited.load(Ordering::Acquire);
            Ok(ProcessStatus {
                pid: 4242,
                running: !done,
                exit_code: done.then_some(0),
                timed_out: false,
                endpoint: None,
            })
        }
        fn read(&self, _: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
            let done = self.exited.load(Ordering::Acquire);
            let data: &[u8] = match (stream, offset, done) {
                (OutputStream::Stdout, 0, _) => b"part-1 ",
                (OutputStream::Stdout, 7, true) => b"part-2\n",
                (OutputStream::Stderr, 0, true) => b"warn\n",
                _ => b"",
            };
            Ok(OutputChunk {
                start: offset,
                end: offset + data.len() as u64,
                data: data.to_vec(),
                eof: done && (matches!(stream, OutputStream::Stderr) || offset + data.len() as u64 >= 14),
            })
        }
        fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
            self.status(id)
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            self.forgotten.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    fn seed_durable_run(store: &Store, sid: &str, run_id: &str) {
        let wid = "ws-hot-bash";
        let sid_s = sid.to_owned();
        let run_s = run_id.to_owned();
        store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES (?1,?2,?3,1)",
                    (wid, "/tmp/ws", "/tmp/ws"),
                )?;
                Ok(())
            })
            .unwrap();
        store
            .create_session(harness_store::CreateSessionRequest {
                session_id: SessionId::new(sid),
                workspace_id: harness_types::WorkspaceId::new(wid),
                title: "hot-test".into(),
                baseline_tier: harness_types::Tier::Low,
                backend_id: "mock".into(),
                model_id: "m".into(),
                features_json: json!({}),
                policy_json: json!({}),
                settings_json: json!({}),
                created_at_ms: 1,
                event_id: harness_types::EventId::new("ev-hot-sess"),
                command: None,
            })
            .unwrap();
        store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms) VALUES (?1,?2,1,'low','mock','m','off','running','{}','{}',1)",
                    (&run_s, &sid_s),
                )?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn promotable_foreground_bash_and_run_code_hot_update_handoff_clears_blockers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path().join("store"))).unwrap();
        seed_durable_run(&store, "sess-hot-1", "run-hot-1");

        let keeper = Arc::new(StatefulKeeper {
            exited: AtomicBool::new(false),
            forgotten: std::sync::atomic::AtomicUsize::new(0),
        });
        let jobs = JobRegistry::new(Some(store.clone()));
        jobs.attach_session(SessionId::new("sess-hot-1"), None);
        jobs.set_keeper_processes(keeper.clone());

        // 1. Foreground bridge bash starts inside keeper and blocks hot deploy before promotion.
        let bash_exec = JobExecution::default();
        let bash_cancel = CancelToken::new().with_job_execution(bash_exec.clone());
        let bash_id = jobs
            .admit_bridge_call(
                JobKind::Exec,
                "sleep 30 && echo done".into(),
                bash_cancel.clone(),
                "run-hot-1",
                &CallId::new("call-fg-bash"),
            )
            .unwrap();
        assert!(jobs.keeper_for_bash(&bash_id).is_some());
        let mut kb = KeeperBash::start_nested(
            dir.path(),
            "echo test",
            bash_id.clone(),
            &crate::BashOptions::default(),
            &harness_types::HarnessFeatures::default(),
            keeper.as_ref(),
            &bash_cancel,
            None,
        )
        .unwrap();
        assert!(kb.poll(keeper.as_ref(), &bash_cancel).unwrap().1.is_none());
        jobs.track_keeper_bash(&bash_id, 4242, kb.slot());
        let _bash_guard = bash_exec.start_until(Instant::now() + Duration::from_secs(60));

        // While foreground (unpromoted), hot_job_blockers_except reports bash_id.
        assert_eq!(jobs.hot_job_blockers_except(std::iter::empty()), vec![(bash_id.clone(), JobKind::Exec)]);

        // Hot-deploy drain promotes foreground bash via hot_update -> blocker clears immediately!
        assert!(jobs.promote_with_reason(&bash_id, "hot_update").unwrap());
        assert!(!bash_exec.was_steered(), "hot_update must not set steered=true");
        assert!(jobs.hot_job_blockers_except(std::iter::empty()).is_empty());

        // Pause & serialize handoff on old brain, then adopt & finish on new brain.
        let handoffs = jobs.pause_keeper_bash();
        assert_eq!(handoffs.len(), 1);
        let wire = serde_json::to_value(&handoffs[0]).unwrap();
        assert!(wire.get("held").is_none(), "no call waits for a background job");
        let decoded: KeeperBashHandoff = serde_json::from_value(wire).unwrap();

        let new_jobs = JobRegistry::new(Some(store.clone()));
        new_jobs.attach_session(SessionId::new("sess-hot-1"), None);
        new_jobs.set_keeper_processes(keeper.clone());
        decoded.prepare(keeper.as_ref()).unwrap();
        let adopted = new_jobs.adopt_keeper_bash(decoded);
        keeper.exited.store(true, Ordering::Release);
        let res = adopted.collect(&new_jobs, &store).unwrap();
        assert_eq!(res.exit_code, Some(0));
        assert_eq!(res.stdout, "part-1 part-2\n");
        assert_eq!(res.stderr, "warn\n");
        assert_eq!(keeper.forgotten.load(Ordering::Acquire), 1);

        // 2. Foreground promotable run_code respects protection/squash_transaction and clears blockers on hot_update.
        let rc_exec = JobExecution::default();
        let rc_cancel = CancelToken::new().with_job_execution(rc_exec.clone());
        let rc_id = jobs
            .admit_bridge_call(
                JobKind::RunCode,
                "run_code script".into(),
                rc_cancel,
                "run-hot-1",
                &CallId::new("call-fg-rc"),
            )
            .unwrap();
        assert!(jobs.keeper_for_promotable_run_code(&rc_id).is_some());
        let _rc_guard = rc_exec.start_until(Instant::now() + Duration::from_secs(60));

        // While protected (e.g. mid-file-transaction / permission prompt), hot_update waits safely.
        let prot = rc_exec.protect();
        assert!(!jobs.promote_with_reason(&rc_id, "hot_update").unwrap());
        drop(prot);

        // Once protection drops, hot_update promotes run_code and handoff clears blockers!
        assert!(jobs.promote_with_reason(&rc_id, "hot_update").unwrap());
        assert!(jobs.hot_job_blockers_except([&rc_id]).is_empty());
    }

    /// The user does not have to wait for what runs inside this process, but no other process can go on with it.
    #[test]
    fn a_call_served_by_this_process_holds_off_a_hot_switch_and_no_steer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path().join("store"))).unwrap();
        seed_durable_run(&store, "sess-here", "run-here");
        let jobs = JobRegistry::new(Some(store));
        jobs.attach_session(SessionId::new("sess-here"), None);
        let execution = JobExecution::default();
        let cancel = CancelToken::new().with_job_execution(execution.clone());
        let call = CallId::new("call-here");
        let id = jobs.admit_bridge_call(JobKind::RunCode, "script".into(), cancel, "run-here", &call).unwrap();
        let _running = execution.start_until(Instant::now() + Duration::from_secs(60));

        drop(execution.protect().allow_steer());
        assert!(jobs.can_hold(&id), "that call is over");
        let asks = execution.protect();
        assert!(!jobs.promote_with_reason(&id, "user_steer").unwrap(), "it may still wait for an approval");
        let _works = asks.allow_steer();
        assert!(!jobs.can_hold(&id) && !jobs.promote_with_reason(&id, "hot_update").unwrap());
        assert!(jobs.promote_with_reason(&id, "user_steer").unwrap());
    }

    /// The call of the shell is frozen: the next process runs the shell for that call, not as a background job.
    #[test]
    fn a_held_shell_changes_hands_together_with_its_call() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path().join("store"))).unwrap();
        seed_durable_run(&store, "sess-held", "run-held");
        let keeper = Arc::new(StatefulKeeper {
            exited: AtomicBool::new(false),
            forgotten: std::sync::atomic::AtomicUsize::new(0),
        });
        let registry = || {
            let jobs = JobRegistry::new(Some(store.clone()));
            jobs.attach_session(SessionId::new("sess-held"), None);
            jobs.set_keeper_processes(keeper.clone());
            jobs
        };
        let old = registry();
        let (call, execution) = (CallId::new("call-held"), JobExecution::default());
        let cancel = CancelToken::new().with_job_execution(execution.clone());
        let id = old.admit_bridge_call(JobKind::Exec, "cargo test".into(), cancel.clone(), "run-held", &call).unwrap();
        assert!(!old.can_hold(&id) && old.hold_call(&call).is_none(), "the shell does not run yet");

        let options = crate::BashOptions::default();
        let features = harness_types::HarnessFeatures::default();
        let shell = KeeperBash::start_nested(
            dir.path(),
            "cargo test",
            id.clone(),
            &options,
            &features,
            keeper.as_ref(),
            &cancel,
            None,
        );
        old.track_keeper_bash(&id, 4242, shell.unwrap().slot());
        let _running = execution.start_until(Instant::now() + Duration::from_secs(60));
        assert!(old.can_hold(&id) && old.pause_keeper_bash().is_empty(), "its call is still open");
        assert_eq!(old.hold_call(&call), Some(id.clone()));
        assert!(old.hot_job_blockers_except(std::iter::empty()).is_empty());
        let wire = serde_json::to_value(old.pause_keeper_bash().remove(0)).unwrap();
        assert_eq!(wire["held"], true);

        let new = registry();
        let adopted = new.adopt_keeper_bash(serde_json::from_value(wire).unwrap());
        assert_eq!(adopted.held_call, Some(call.clone()));
        assert!(new.has_call(&call));
        keeper.exited.store(true, Ordering::Release);
        assert_eq!(adopted.collect(&new, &store).unwrap().stdout, "part-1 part-2\n");
        new.finish_job_with_result(&id, JobState::Succeeded, Some(0), vec![], None, Some("done".into()), 0);
        assert!(!new.has_call(&call));
        let rows = store.read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM job", [], |r| r.get::<_, i64>(0))?));
        assert_eq!(rows.unwrap(), 0, "the session never hears of a background job");
    }
}
