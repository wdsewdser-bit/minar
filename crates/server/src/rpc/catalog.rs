//! Provider, model, and sign-in routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

const CHATGPT_STATUS: super::registry::Handler =
    handler!(async |server, device, method, params| match &server.runtime {
        Some(rt) => rt.chatgpt_command(device, method, params).await,
        None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    });

const AGY_ACCOUNTS: super::registry::Handler =
    handler!(async |server, device, method, params| match &server.runtime {
        Some(rt) => rt.agy_accounts_command(device, method, params).await,
        None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    });

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(ChatGptStatus, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptLogin, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptImport, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptLogout, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptAdd, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptSwitch, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptSetAutoRotate, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptSetFastMode, Manage, CHATGPT_STATUS),
    Route::runtime(ChatGptDelete, Manage, CHATGPT_STATUS),
    Route::runtime(AgyStatus, Manage, AGY_ACCOUNTS),
    Route::runtime(AgyAdd, Manage, AGY_ACCOUNTS),
    Route::runtime(AgyImport, Manage, AGY_ACCOUNTS),
    Route::runtime(AgySubmitCode, Manage, AGY_ACCOUNTS),
    Route::runtime(AgyCancelLogin, Manage, AGY_ACCOUNTS),
    Route::runtime(AgySwitch, Manage, AGY_ACCOUNTS),
    Route::runtime(AgyDelete, Manage, AGY_ACCOUNTS),
    Route::runtime(AgySetAutoRotate, Manage, AGY_ACCOUNTS),
    Route::runtime(
        ProviderList,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => Ok(rt.provider_list()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ProviderSave,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.provider_save(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ProviderCheck,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.provider_check(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ProviderDelete,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.provider_delete(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ModelList,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => Ok(rt.model_list(params)),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ModelSetEnabled,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.model_set_enabled(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ProviderSetContextWindow,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.provider_set_context_window(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        DecisionKeyDelete,
        Manage,
        handler!(|server, device, _, params| match &server.runtime {
            Some(rt) => rt.registry.decision_key_delete(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
