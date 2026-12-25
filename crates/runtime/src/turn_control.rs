//! Linearizes foreground tool admission with the end of the run that issued it.
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TurnInputState {
    pub waiting: bool,
    /// The waiting input is a message the user sent, not a background notice.
    #[serde(default)]
    pub user_waiting: bool,
    pub steer: bool,
    /// The next step of this turn takes the input, but the command line client of the model reads one only when it
    /// starts. So its running step has to end, between two tool calls.
    #[serde(default)]
    pub step_ends: bool,
    pub hard_stopped: bool,
}

#[derive(Debug)]
pub struct TurnInputControl {
    /// Guards admission and counts the tool calls the native run still has open.
    fence: Mutex<usize>,
    state: watch::Sender<TurnInputState>,
    // Only the actual API transport knows which note made it into a sent request.
    sent_team_note: Mutex<Option<harness_types::Message>>,
}

impl Default for TurnInputControl {
    fn default() -> Self {
        Self {
            fence: Mutex::new(0),
            sent_team_note: Mutex::default(),
            state: watch::channel(TurnInputState::default()).0,
        }
    }
}

/// One tool call of a native run, from its arrival at the host until its result is returned.
#[derive(Debug)]
pub struct OpenToolCall(Option<Arc<TurnInputControl>>);

impl OpenToolCall {
    /// Releases this tool call and returns true when no open calls remain and the run was steered.
    pub fn finish_and_check_steered(mut self) -> bool {
        let Some(control) = self.0.take() else {
            return false;
        };
        let mut open = control.fence.lock().expect("run admission fence");
        *open = open.saturating_sub(1);
        let state = control.state();
        *open == 0 && state.steer && !state.hard_stopped
    }
}

impl Drop for OpenToolCall {
    fn drop(&mut self) {
        if let Some(control) = self.0.take() {
            let mut open = control.fence.lock().expect("run admission fence");
            *open = open.saturating_sub(1);
        }
    }
}

impl TurnInputControl {
    pub fn record_sent_team_note(&self, note: harness_types::Message) {
        *self.sent_team_note.lock().expect("sent team note") = Some(note);
    }
    pub(crate) fn take_sent_team_note(&self) -> Option<harness_types::Message> {
        self.sent_team_note.lock().expect("sent team note").take()
    }
    pub(crate) fn fenced_state(&self) -> Option<TurnInputState> {
        let open = self.fence.lock().expect("run admission fence");
        (*open == 0 && self.sent_team_note.lock().expect("sent team note").is_none()).then(|| self.state())
    }
    pub(crate) fn from_fence(state: TurnInputState) -> Self {
        Self { state: watch::channel(state).0, ..Self::default() }
    }
    pub fn state(&self) -> TurnInputState {
        *self.state.borrow()
    }
    pub fn subscribe(&self) -> watch::Receiver<TurnInputState> {
        self.state.subscribe()
    }
    /// Marks an input as waiting and returns how many tool calls are open at that instant.
    /// After a steer no further call is admitted, so the count can only fall.
    pub fn enqueue(&self, steer: bool) -> usize {
        let open = self.fence.lock().expect("run admission fence");
        self.state.send_modify(|s| {
            if !s.hard_stopped {
                s.waiting = true;
                s.steer |= steer;
            }
        });
        *open
    }
    /// Marks that the user sent one of the waiting inputs, so a call that only waits ends early.
    pub fn mark_user_waiting(&self) {
        let _fence = self.fence.lock().expect("run admission fence");
        self.state.send_modify(|s| {
            if !s.hard_stopped {
                s.user_waiting = true;
            }
        });
    }
    pub(crate) fn end_step(&self, ends: bool) {
        self.state.send_if_modified(|state| std::mem::replace(&mut state.step_ends, ends) != ends);
    }
    /// Resolves once a message from the user, queued or steering, is waiting for this turn.
    pub async fn user_input_arrived(&self) {
        self.reaches(|state| state.steer || state.user_waiting).await;
    }
    /// Resolves once the step of a command line client has to end, see `TurnInputState::step_ends`.
    pub async fn step_has_to_end(&self) {
        self.reaches(|state| state.step_ends).await;
    }
    async fn reaches(&self, goal: impl Fn(&TurnInputState) -> bool) {
        // The sender lives in `self`, so the wait cannot fail while this future is borrowed from it.
        if self.subscribe().wait_for(goal).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
    pub(crate) fn clear_queue_waiting(&self) {
        let _fence = self.fence.lock().expect("run admission fence");
        self.state.send_if_modified(|state| {
            if state.steer || !state.waiting {
                return false;
            }
            state.waiting = false;
            state.user_waiting = false;
            true
        });
    }
    pub(crate) fn hard_stop(&self) {
        let _fence = self.fence.lock().expect("run admission fence");
        self.state.send_modify(|s| s.hard_stopped = true);
    }
    pub fn admit<T>(&self, admit: impl FnOnce() -> T) -> Option<T> {
        let _fence = self.fence.lock().expect("run admission fence");
        let state = self.state();
        (!state.steer && !state.hard_stopped).then(admit)
    }
    /// Admits one tool call of a native run and keeps it counted until the guard is dropped.
    pub fn open_tool_call(self: &Arc<Self>) -> Option<OpenToolCall> {
        let mut open = self.fence.lock().expect("run admission fence");
        let state = self.state();
        if state.steer || state.hard_stopped {
            return None;
        }
        *open += 1;
        Some(OpenToolCall(Some(Arc::clone(self))))
    }
    pub fn promote<T>(&self, promote: impl FnOnce() -> T) -> Option<T> {
        let _fence = self.fence.lock().expect("run admission fence");
        let state = self.state();
        (state.steer && !state.hard_stopped).then(promote)
    }
}
