//! Turns: input, stop, and what a turn asks the user.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(TurnSend, Send, handler!(async |rt, device, _, params| rt.turn_send(device, params).await)),
    Route::runtime(
        TurnInterrupt,
        Send,
        handler!(async |rt, device, _, params| rt.turn_interrupt(device, params).await),
    ),
    Route::runtime(InputCancel, Send, handler!(async |rt, device, _, params| rt.input_cancel(device, params).await)),
    Route::runtime(PrefetchSkip, Send, handler!(|rt, device, _, params| rt.prefetch_skip(device, params))),
    Route::runtime(PermissionInbox, Approve, handler!(|rt, device, _, _| rt.permission_inbox(device))).parallel(),
    Route::runtime(PermissionReply, Approve, handler!(|rt, device, _, params| rt.permission_reply(device, params))),
];
