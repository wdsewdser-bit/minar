//! Usage and cache telemetry routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[Route::runtime(
    UsageGet,
    Read,
    handler!(|server, _, _, params| match &server.runtime {
        Some(rt) => {
            let sid = params.get("session_id").and_then(serde_json::Value::as_str);
            if crate::runtime_bridge::turn_quota::enabled(&rt.store, sid) {
                if let Some(bridge) = rt.registry.claude_bridge() {
                    bridge.refresh_usage().await;
                }
            }
            rt.usage_get(params)
        }
        None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    }),
)];
