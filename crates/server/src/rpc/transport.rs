//! WebSocket lifecycle methods handled by the transport state machine.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::transport(Initialize, Read, false),
    Route::transport(EventSubscribe, Read, true),
];
