//! Known protocol methods without a server implementation.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::unsupported(InputCancel, Send),
    Route::unsupported(PinToggle, Send),
    Route::unsupported(DaemonList, Read),
    Route::unsupported(DaemonControl, Exec),
    Route::unsupported(AuthLoginStart, Manage),
    Route::unsupported(AuthLoginSubmit, Manage),
    Route::unsupported(AuthLoginCancel, Manage),
    Route::unsupported(AuthStatus, Read),
    Route::unsupported(ConfigGet, Read),
    Route::unsupported(ConfigSet, Manage),
    Route::unsupported(JobList, Read),
    Route::unsupported(JobGet, Read),
    Route::unsupported(JobCancel, Send),
    Route::unsupported(ArtifactGet, Read),
    Route::unsupported(HistorySearch, Read),
    Route::unsupported(LedgerGet, Read),
    Route::unsupported(LedgerUpdate, Send),
    Route::unsupported(WorkspaceRestorePlan, Exec),
    Route::unsupported(WorkspaceRestoreApply, Exec),
];
