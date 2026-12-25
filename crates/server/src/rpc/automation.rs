//! Automations, and what happens when a quota runs out.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(AutomationList, Read, handler!(|rt, _, _, _| rt.automation_list())).parallel(),
    Route::runtime(AutomationSave, Manage, handler!(|rt, device, _, params| rt.automation_save(device, params))),
    Route::runtime(AutomationDelete, Manage, handler!(|rt, device, _, params| rt.automation_delete(device, params))),
    Route::runtime(
        AutomationRun,
        Send,
        handler!(async |rt, device, _, params| rt.automation_run(device, params).await),
    ),
    Route::runtime(QuotaAutomationGet, Read, handler!(|rt, _, _, _| rt.quota_automation_get())),
    Route::runtime(
        QuotaAutomationSet,
        Manage,
        handler!(|rt, device, _, params| rt.quota_automation_set(device, params)),
    ),
];
