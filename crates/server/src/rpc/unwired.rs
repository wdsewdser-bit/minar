//! Known protocol methods without a server implementation.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::unsupported(AuthLoginStart, Manage),
    Route::unsupported(AuthLoginSubmit, Manage),
    Route::unsupported(AuthLoginCancel, Manage),
    Route::unsupported(AuthStatus, Read),
    Route::unsupported(ConfigGet, Read),
    Route::unsupported(ConfigSet, Manage),
    Route::unsupported(ArtifactGet, Read),
    Route::unsupported(WorkspaceRestorePlan, Exec),
    Route::unsupported(WorkspaceRestoreApply, Exec),
];
