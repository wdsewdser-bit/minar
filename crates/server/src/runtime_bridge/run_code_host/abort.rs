//! Passes the end of a script's call on to work that waits on a token of its own.

use super::*;

/// Runs a hook when the call is cancelled, as long as the guard lives.
pub(in crate::runtime_bridge) struct AbortHook {
    call: CancelToken,
    id: Option<u64>,
}

impl AbortHook {
    pub fn new(call: &CancelToken, stop: impl FnOnce() + Send + 'static) -> Self {
        Self { id: call.register_abort_hook(stop), call: call.clone() }
    }

    /// Cancels `wait` together with the call. A call without a token cannot be cancelled.
    pub fn cancels(call: Option<&CancelToken>, wait: &CancellationToken) -> Option<Self> {
        let wait = wait.clone();
        call.map(|call| Self::new(call, move || wait.cancel()))
    }
}

impl Drop for AbortHook {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.call.unregister_abort_hook(id);
        }
    }
}
