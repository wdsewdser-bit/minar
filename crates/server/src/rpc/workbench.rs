//! The workbench of a session: pins, jobs, servers and the task ledger.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(PinToggle, Send, handler!(async |rt, device, _, params| rt.pin_toggle(device, params).await)),
    Route::runtime(JobList, Read, handler!(|rt, _, _, params| rt.job_list(params))).parallel(),
    Route::runtime(JobCancel, Send, handler!(|rt, device, _, params| rt.job_cancel(device, params))),
    Route::runtime(DaemonList, Read, handler!(|rt, _, _, params| rt.daemon_list(params))).parallel(),
    Route::runtime(DaemonControl, Exec, handler!(|rt, device, _, params| rt.daemon_control(device, params))),
    Route::runtime(LedgerGet, Read, handler!(|rt, _, _, params| rt.ledger_get(params))).parallel(),
    Route::runtime(LedgerUpdate, Send, handler!(async |rt, device, _, params| rt.ledger_update(device, params).await)),
];
