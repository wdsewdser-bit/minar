//! Usage and cache telemetry routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        UsageGet,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => {
                let sid = params.get("session_id").and_then(serde_json::Value::as_str);
                if crate::runtime_bridge::turn_quota::enabled(&rt.store, sid) {
                    // 只触发后台刷新并返回已缓存的额度：桥接繁忙时这里曾让整条连接等到 2 秒超时。
                    // Kick a background refresh and answer from the cache; awaiting the bridge
                    // here stalled every queued request on this connection for up to 2s.
                    if let Some(bridge) = rt.registry.claude_bridge() {
                        bridge.request_usage_refresh();
                    }
                }
                rt.usage_get(params)
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        UsageReceipt,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.usage_receipt(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
