//! MCP host configuration and lifecycle routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        McpGet,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => Ok(rt.registry.mcp_get()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        McpSet,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.registry.mcp_set(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        McpReconnect,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.registry.mcp_reconnect(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
