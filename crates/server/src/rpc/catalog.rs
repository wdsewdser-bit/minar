//! Providers, their accounts and their models.

use harness_types::{DeviceScope::*, RpcMethod, RpcMethod::*};

use super::registry::Route;

const fn chatgpt(method: RpcMethod) -> Route {
    Route::runtime(
        method,
        Manage,
        handler!(async |rt, device, method, params| rt.chatgpt_command(device, method, params).await),
    )
}

const fn agy(method: RpcMethod) -> Route {
    Route::runtime(
        method,
        Manage,
        handler!(async |rt, device, method, params| rt.agy_accounts_command(device, method, params).await),
    )
}

pub(super) const ROUTES: &[Route] = &[
    chatgpt(ChatGptStatus),
    chatgpt(ChatGptLogin),
    chatgpt(ChatGptImport),
    chatgpt(ChatGptLogout),
    chatgpt(ChatGptAdd),
    chatgpt(ChatGptSwitch),
    chatgpt(ChatGptSetAutoRotate),
    chatgpt(ChatGptSetFastMode),
    chatgpt(ChatGptDelete),
    agy(AgyStatus),
    agy(AgyAdd),
    agy(AgyImport),
    agy(AgySubmitCode),
    agy(AgyCancelLogin),
    agy(AgySwitch),
    agy(AgyDelete),
    agy(AgySetAutoRotate),
    Route::runtime(ClaudeChannelGet, Read, handler!(|rt, _, _, _| Ok(rt.registry.claude_channel_get()))),
    Route::runtime(
        ClaudeChannelSet,
        Manage,
        handler!(async |rt, device, _, params| {
            let registry = rt.registry.clone();
            let device = device.clone();
            let (before, saved) = crate::blocking(move || {
                let before = registry.claude_channel_get();
                Ok((before, registry.claude_channel_set(&device, params)?))
            })
            .await?;
            if saved != before {
                rt.registry.refresh_claude_catalog().await;
            }
            Ok(saved)
        }),
    ),
    Route::runtime(ProviderList, Read, handler!(|rt, _, _, _| Ok(rt.provider_list()))).parallel(),
    Route::runtime(
        ProviderSave,
        Manage,
        handler!(async |rt, device, _, params| rt.provider_save(device, params).await),
    ),
    Route::runtime(
        ProviderCheck,
        Manage,
        handler!(async |rt, device, _, params| rt.provider_check(device, params).await),
    ),
    Route::runtime(
        ProviderDelete,
        Manage,
        handler!(async |rt, device, _, params| rt.provider_delete(device, params).await),
    ),
    Route::runtime(
        ProviderSetContextWindow,
        Manage,
        handler!(async |rt, device, _, params| rt.provider_set_context_window(device, params).await),
    ),
    Route::runtime(ModelList, Read, handler!(|rt, _, _, params| Ok(rt.model_list(params)))),
    Route::runtime(
        ModelSetEnabled,
        Manage,
        handler!(async |rt, device, _, params| rt.model_set_enabled(device, params).await),
    ),
];
