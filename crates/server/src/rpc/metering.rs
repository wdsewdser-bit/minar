//! Usage and quota readings.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        UsageGet,
        Read,
        handler!(|rt, _, _, params| {
            if crate::runtime_bridge::turn_quota::enabled(&rt.store, params["session_id"].as_str()) {
                // Refreshed in the background and answered from the cache: waiting for the bridge here held up
                // every request behind this one on the connection.
                if let Some(bridge) = rt.registry.claude_bridge() {
                    bridge.request_usage_refresh();
                }
            }
            rt.usage_get(params)
        }),
    )
    .parallel(),
    Route::runtime(UsageReceipt, Read, handler!(|rt, _, _, params| rt.usage_receipt(params))).parallel(),
];
