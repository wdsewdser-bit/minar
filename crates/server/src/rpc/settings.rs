//! Tier and feature configuration routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::Error;

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        ClaudeChannelGet, Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => Ok(rt.registry.claude_channel_get()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        ClaudeChannelSet, Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => {
                let registry = rt.registry.clone();
                let device = device.clone();
                let (before, saved) = crate::blocking(move || {
                    let before = registry.claude_channel_get();
                    Ok((before, registry.claude_channel_set(&device, params)?))
                }).await?;
                if saved != before { rt.registry.refresh_claude_catalog().await; }
                Ok(saved)
            },
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        TierList,
        Read,
        handler!(|server, _, _, _| match &server.runtime {
            Some(rt) => rt.tier_list(),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        TierSet,
        Manage,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.tier_set(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        FeaturesGet,
        Read,
        handler!(|server, _, _, params| match &server.runtime {
            Some(rt) => rt.features_get(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
    Route::runtime(
        FeaturesSet,
        Send,
        handler!(async |server, device, _, params| match &server.runtime {
            Some(rt) => rt.features_set(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        }),
    ),
];
