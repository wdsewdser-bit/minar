//! Wired workbench routes: pin.toggle, job.*, daemon.*, ledger.*.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        PinToggle,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.pin_toggle(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        JobList,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.job_list(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        JobGet,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.job_get(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        JobCancel,
        Send,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.job_cancel(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        DaemonList,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.daemon_list(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        DaemonControl,
        Exec,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.daemon_control(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        LedgerGet,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.ledger_get(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        LedgerUpdate,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.ledger_update(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
