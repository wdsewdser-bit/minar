//! Settings of the machine: tiers, features, the cache keepalive and the MCP servers.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;
use serde_json::Value;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        TierList,
        Read,
        handler!(|rt, _, _, params| {
            let workspace = match &params["workspace_id"] {
                Value::Null => None,
                id => Some(id.as_str().filter(|id| !id.is_empty()).ok_or_else(Error::invalid)?),
            };
            rt.tier_list_for_workspace(workspace)
        }),
    )
    .parallel(),
    Route::runtime(TierSet, Manage, handler!(async |rt, device, _, params| rt.tier_set(device, params).await)),
    Route::runtime(FeaturesGet, Read, handler!(|rt, _, _, params| rt.features_get(params))),
    Route::runtime(FeaturesSet, Send, handler!(async |rt, device, _, params| rt.features_set(device, params).await)),
    Route::runtime(CacheKeepaliveGet, Read, handler!(|rt, _, _, _| Ok(rt.registry.cache_keepalive_get()))),
    Route::runtime(
        CacheKeepaliveSet,
        Manage,
        handler!(|rt, device, _, params| rt.registry.cache_keepalive_set(device, params)),
    ),
    // The configuration that the user edits: arguments and environment values may contain credentials.
    Route::runtime(McpGet, Manage, handler!(|rt, _, _, _| Ok(rt.registry.mcp_get()))),
    Route::runtime(McpSet, Manage, handler!(async |rt, device, _, params| rt.registry.mcp_set(device, params).await)),
    Route::runtime(
        McpReconnect,
        Manage,
        handler!(async |rt, device, _, params| rt.registry.mcp_reconnect(device, params).await),
    ),
];
