//! Short admission fence owned by one run, not by the session or tool catalog.
use std::sync::Mutex;
use tokio::sync::watch;

#[derive(Clone, Copy, Default)]
pub struct TurnInputState { pub waiting: bool, pub steer: bool, pub hard_stopped: bool }

pub struct TurnInputControl {
    fence: Mutex<()>,
    state: watch::Sender<TurnInputState>,
}

impl Default for TurnInputControl {
    fn default() -> Self { Self { fence: Mutex::new(()), state: watch::channel(TurnInputState::default()).0 } }
}

impl TurnInputControl {
    pub fn state(&self) -> TurnInputState { *self.state.borrow() }
    pub fn subscribe(&self) -> watch::Receiver<TurnInputState> { self.state.subscribe() }
    pub(crate) fn enqueue(&self, steer: bool) {
        let _fence = self.fence.lock().expect("run admission fence");
        self.state.send_modify(|s| { if !s.hard_stopped { s.waiting = true; s.steer |= steer; } });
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
    pub fn promote<T>(&self, promote: impl FnOnce() -> T) -> Option<T> {
        let _fence = self.fence.lock().expect("run admission fence");
        let state = self.state();
        (state.steer && !state.hard_stopped).then(promote)
    }
}
