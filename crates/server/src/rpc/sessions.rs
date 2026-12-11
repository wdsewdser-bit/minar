//! Session directory and lifecycle routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::{auth, Error};
use serde_json::Value;

const SESSION_REVERT: super::registry::Handler =
    handler!(async |server, device, method, params| match &server.runtime {
        Some(rt) => rt.session_context_mutate(device, method, params).await,
        None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    });

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        SessionCreate,
        Send,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => {
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("New Session")
                    .to_owned();
                let result = rt.session_create(device, params)?;
                if let Some(sid) = result.get("session_id").and_then(Value::as_str) {
                    // 目录事件写失败不影响建会话；重连后的 session.list 仍能补齐
                    // A failed directory event never fails the create; reconnect reconciliation still covers it.
                    let _ = server
                        .dispatcher
                        .publish_session_listed(sid, &title, auth::now_ms());
                }
                Ok(result)
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionList,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.session_list(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionGet,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => {
                // 打开会话后预热决策连接（异步、节流）/ Opening a session warms the decision pool (async, throttled).
                let result = rt.session_get(params)?;
                rt.registry.decision.warm();
                Ok(result)
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionSubagents,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.session_subagents(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionStopSubagent,
        Send,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.session_stop_subagent(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionUpdate,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.session_update(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionArchive,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.session_archive(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionDelete,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.session_delete(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        SessionRevertPreview,
        Read,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.session_revert_preview(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(SessionRevert, Send, SESSION_REVERT),
    Route::runtime(SessionCompact, Send, SESSION_REVERT),
];
