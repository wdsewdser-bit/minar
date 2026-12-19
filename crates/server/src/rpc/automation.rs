//! Extension RPC routes not in `harness_types::RpcMethod`:
//! `session.fork`, `automation.list`, `automation.save`, `automation.delete`, `automation.run`.

use harness_types::DeviceScope::*;

use super::registry::ExtRoute;
use crate::Error;

pub(super) const EXT_ROUTES: &[ExtRoute] = &[
    ExtRoute::runtime(
        "session.fork",
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.session_fork(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    ExtRoute::runtime(
        "automation.list",
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => rt.automation_list(),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    ExtRoute::runtime(
        "automation.save",
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.automation_save(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    ExtRoute::runtime(
        "automation.delete",
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.automation_delete(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    ExtRoute::runtime(
        "automation.run",
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.automation_run(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
