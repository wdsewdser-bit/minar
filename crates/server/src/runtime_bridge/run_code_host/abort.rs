//! Passes the end of a script's call on to work that waits on a token of its own.

use super::*;

/// Cancels `wait` together with the call, as long as the guard lives. A call without a token cannot be cancelled.
pub(in crate::runtime_bridge) fn cancel_with(
    call: Option<&CancelToken>,
    wait: &CancellationToken,
) -> Option<harness_tools::AbortHook> {
    let wait = wait.clone();
    call.map(|call| call.on_cancel(move || wait.cancel()))
}
