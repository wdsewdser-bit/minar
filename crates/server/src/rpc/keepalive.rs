//! Cache keepalive configuration routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        QuotaAutomationGet,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => rt.quota_automation_get(),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        QuotaAutomationSet,
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.quota_automation_set(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        CacheKeepaliveGet,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => Ok(rt.registry.cache_keepalive_get()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        CacheKeepaliveSet,
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.registry.cache_keepalive_set(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
