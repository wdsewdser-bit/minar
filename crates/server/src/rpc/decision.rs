//! Decision service configuration and warm-up routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;
use serde_json::json;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        DecisionGet,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => Ok(rt.registry.decision_get()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        DecisionSet,
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.registry.decision_set(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    // Focus-triggered, throttled warm-up; the call returns immediately.
    Route::runtime(
        DecisionWarm,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => {
                rt.registry.decision.warm();
                Ok(json!({"ok":true}))
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
