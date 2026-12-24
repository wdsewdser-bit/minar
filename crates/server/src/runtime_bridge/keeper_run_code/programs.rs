//! The run_code programs of one session, and how a hot switch parks them at a safe point.

use super::*;
use harness_types::JobId;
pub(in crate::runtime_bridge) type RunCodeSlot = Arc<Programs>;

#[derive(Default)]
pub(in crate::runtime_bridge) struct Programs {
    pub(super) states: Mutex<HashMap<JobId, Program>>,
    pub(super) released: std::sync::Condvar,
}

pub(super) enum Program {
    Running,
    Reading(CancelToken),
    Requested,
    Parked(Box<RunCodeHandoff>),
    Detached,
}

impl SessionToolRunner {
    pub(in crate::runtime_bridge) fn keeper_programs(&self, paused_only: bool) -> Vec<JobId> {
        self.keeper_run_code
            .states
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| !paused_only || matches!(p, Program::Parked(_)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Latch the request until each worker reaches a safe point. Sampling an
    /// instantaneous gap between callbacks would starve a tight polling loop.
    ///
    /// The program of a child can only stop once its call is frozen, which comes late in a switch. Until then
    /// (`calls_open`) it is enough that the call can be frozen.
    pub(in crate::runtime_bridge) fn request_keeper_pause(&self, calls_open: bool) -> bool {
        let may_hold = calls_open && self.keeps_calls_of("run_code");
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        for (id, state) in programs.iter_mut() {
            if !self.jobs.is_detached_call(id) {
                continue;
            }
            match state {
                Program::Reading(scan) => scan.cancel(),
                Program::Running => (),
                _ => continue,
            }
            *state = Program::Requested;
        }
        programs.iter().all(|(id, state)| match state {
            Program::Parked(_) => true,
            Program::Running | Program::Reading(_) => may_hold && self.jobs.can_hold(id),
            _ => false,
        })
    }

    pub(in crate::runtime_bridge) fn paused_keeper_programs(&self) -> Vec<RunCodeHandoff> {
        self.keeper_run_code
            .states
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, state)| {
                let Program::Parked(saved) = state else {
                    return None;
                };
                let mut handoff = (**saved).clone();
                // Ingress is closed now. Include cancellation accepted during pre-drain.
                handoff.cfg.job = self.jobs.keeper_run_code_identity(id).expect("frozen job");
                if let Driver::Saved { boundary: Boundary::Call(_, wait), .. } = &mut handoff.driver {
                    if let HostWait::Approval(approval) = wait.as_mut() {
                        approval.refresh(&self.permissions);
                    }
                }
                Some(handoff)
            })
            .collect()
    }

    pub(in crate::runtime_bridge) fn release_keeper_programs(&self, detach: bool) {
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        self.jobs.release_keeper_run_code(detach);
        for state in programs.values_mut() {
            if matches!(state, Program::Requested | Program::Parked(_)) {
                *state = if detach { Program::Detached } else { Program::Running };
            }
        }
        self.keeper_run_code.released.notify_all();
    }

    pub(super) fn checkpoint(
        &self,
        cfg: &Config,
        guest: &Guest,
        host: &SessionRunCodeHost,
        boundary: impl FnOnce() -> Boundary,
    ) -> std::result::Result<(), ToolsError> {
        let id = &cfg.job.record.job_id;
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        match programs.get(id) {
            Some(Program::Detached) => return Err(ToolsError::Cancelled("collector transferred".into())),
            Some(Program::Requested) => (),
            _ => return Ok(()),
        }
        if !self.jobs.freeze_keeper_run_code(id) {
            programs.insert(id.clone(), Program::Running);
            return Ok(());
        }
        let handoff = RunCodeHandoff {
            cfg: cfg.clone(),
            guest: guest.clone(),
            host: HostSnapshot::capture(host),
            driver: Driver::Saved {
                batch: Box::new(host.gateway.lock().unwrap().keeper_batch()),
                boundary: boundary(),
            },
        };
        programs.insert(id.clone(), Program::Parked(Box::new(handoff)));
        loop {
            programs = self.keeper_run_code.released.wait(programs).unwrap();
            match programs.get(id) {
                Some(Program::Parked(_)) => continue,
                Some(Program::Detached) => return Err(ToolsError::Cancelled("collector transferred".into())),
                _ => return Ok(()), // abort: same stack, shell, and cursor
            }
        }
    }
}
