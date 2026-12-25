//! Sessions: the directory, the life of one session, and changes of its context.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::{Handler, Route, Runtime};

const CONTEXT_CHANGE: Handler<Runtime> =
    handler!(async |rt, device, method, params| rt.session_context_mutate(device, method, params).await);

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(SessionCreate, Send, handler!(|rt, device, _, params| rt.session_create(device, params))),
    Route::runtime(SessionFork, Send, handler!(async |rt, device, _, params| rt.session_fork(device, params).await)),
    Route::runtime(SessionList, Read, handler!(|rt, _, _, params| rt.session_list(params))).parallel(),
    Route::runtime(
        SessionGet,
        Read,
        handler!(|rt, _, _, params| {
            let session = rt.session_get(params)?;
            // Whoever opens a session is likely to need the decision service soon (throttled, in the background).
            rt.registry.decision.warm();
            Ok(session)
        }),
    ),
    Route::runtime(SessionSubagents, Read, handler!(|rt, _, _, params| rt.session_subagents(params))).parallel(),
    Route::runtime(SessionStopSubagent, Send, handler!(|rt, _, _, params| rt.session_stop_subagent(params))),
    Route::runtime(
        SessionUpdate,
        Send,
        handler!(async |rt, device, _, params| rt.session_update(device, params).await),
    ),
    Route::runtime(
        SessionDelete,
        Manage,
        handler!(async |rt, device, _, params| rt.session_delete(device, params).await),
    ),
    Route::runtime(
        SessionRevertPreview,
        Read,
        handler!(|rt, device, _, params| rt.session_revert_preview(device, params)),
    ),
    Route::runtime(SessionRevert, Send, CONTEXT_CHANGE),
    Route::runtime(SessionCompact, Send, CONTEXT_CHANGE),
];
