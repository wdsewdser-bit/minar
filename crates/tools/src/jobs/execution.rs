//! What a running call shares with the switch to the background: its last output, and whether it can change hands now.

use super::*;

/// Bounded recent output shared by a running command and its promotion response.
#[derive(Clone, Debug, Default)]
pub struct JobOutputTail(pub(super) Arc<Mutex<Vec<u8>>>);

impl JobOutputTail {
    pub fn push(&self, bytes: &[u8]) {
        const LIMIT: usize = 2048;
        let bytes = &bytes[bytes.len().saturating_sub(LIMIT)..];
        let mut tail = self.0.lock().unwrap();
        let trim = (tail.len() + bytes.len()).saturating_sub(LIMIT);
        tail.drain(..trim);
        tail.extend_from_slice(bytes);
    }

    pub fn summary(&self) -> Option<String> {
        let state = self.0.lock().unwrap();
        (!state.is_empty()).then(|| String::from_utf8_lossy(&state).into_owned())
    }
}

/// The underlying execution stops being promotable once it returns or its hard
/// clock runs out, even if process cleanup or tool settlement is still in flight.
#[derive(Clone, Default)]
pub struct JobExecution(pub(super) Arc<Mutex<Execution>>);

#[derive(Default)]
pub(super) struct Execution {
    pub(super) phase: ExecutionPhase,
    steer_blocked: bool,
    /// Open approvals and changes to files.
    protection: usize,
    /// Calls that are served inside this process.
    served_here: usize,
    pub(super) steered: bool,
    pub(super) promoted: bool,
    pub(super) slot: Option<tokio::sync::OwnedMutexGuard<()>>,
}

#[derive(Default)]
pub(super) enum ExecutionPhase {
    #[default]
    Waiting,
    RunningUntil(Instant),
    Finished,
}

impl Execution {
    /// The job can go on without its call: it runs, has time left, and is in no approval and no file transaction.
    pub(super) fn can_detach(&self) -> bool {
        !self.steer_blocked
            && self.protection == 0
            && matches!(self.phase, ExecutionPhase::RunningUntil(deadline) if Instant::now() < deadline)
    }

    /// Another process can go on with the job.
    pub(super) fn can_change_hands(&self) -> bool {
        self.can_detach() && self.served_here == 0
    }
}

impl JobExecution {
    pub fn start_until(&self, deadline: Instant) -> JobExecutionGuard {
        self.0.lock().unwrap().phase = ExecutionPhase::RunningUntil(deadline);
        JobExecutionGuard(self.clone())
    }

    /// Whether the program or command itself has begun; until then the job is queued or starts its process.
    pub fn has_begun(&self) -> bool {
        !matches!(self.0.lock().unwrap().phase, ExecutionPhase::Waiting)
    }

    pub fn resumed_steer() -> Self {
        let state = Execution { promoted: true, steered: true, ..Default::default() };
        Self(Arc::new(Mutex::new(state)))
    }

    pub fn hold_slot(&self, slot: tokio::sync::OwnedMutexGuard<()>) -> ForegroundSlot {
        let mut state = self.0.lock().unwrap();
        if !state.promoted {
            state.slot = Some(slot);
        }
        ForegroundSlot(self.clone())
    }
    /// Keeps the job on its call, and in this process, until the guard is dropped.
    pub fn protect(&self) -> JobProtection {
        self.0.lock().unwrap().protection += 1;
        JobProtection { job: self.clone(), steerable: false }
    }
    pub fn block_steer(&self) {
        self.0.lock().unwrap().steer_blocked = true;
    }
    pub fn was_steered(&self) -> bool {
        self.0.lock().unwrap().steered
    }

    /// Whether the job goes on without its call.
    pub fn is_detached(&self) -> bool {
        self.0.lock().unwrap().promoted
    }

    /// The time that the program or command has left. `None` unless it runs.
    pub fn time_left(&self) -> Option<Duration> {
        match self.0.lock().unwrap().phase {
            ExecutionPhase::RunningUntil(deadline) => Some(deadline.saturating_duration_since(Instant::now())),
            ExecutionPhase::Waiting | ExecutionPhase::Finished => None,
        }
    }
}

pub struct JobExecutionGuard(pub(super) JobExecution);

impl Drop for JobExecutionGuard {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().phase = ExecutionPhase::Finished;
    }
}

pub struct JobProtection {
    job: JobExecution,
    steerable: bool,
}

impl JobProtection {
    /// From now on a steer can take the job off its call. Another process still cannot take it over.
    pub fn allow_steer(mut self) -> Self {
        let mut state = self.job.0.lock().unwrap();
        state.protection -= 1;
        state.served_here += 1;
        drop(state);
        self.steerable = true;
        self
    }
}

impl Drop for JobProtection {
    fn drop(&mut self) {
        let mut state = self.job.0.lock().unwrap();
        let count = if self.steerable { &mut state.served_here } else { &mut state.protection };
        *count -= 1;
    }
}

pub struct ForegroundSlot(JobExecution);

impl Drop for ForegroundSlot {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().slot.take();
    }
}
