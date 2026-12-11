//! Turn submission, interruption, and approval routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        TurnSend,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.turn_send(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        TurnInterrupt,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.turn_interrupt(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        InputCancel,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.input_cancel(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        PrefetchSkip,
        Send,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.prefetch_skip(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        PermissionInbox,
        Approve,
        handler!(|server, device, _, _| match &server.runtime {
            Some(rt) => rt.permission_inbox(device),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        PermissionReply,
        Approve,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.permission_reply(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
