//! Combine method fragments for dispatch and the initialize capability list.

use std::{future::Future, pin::Pin};

use harness_types::{DeviceScope, RpcMethod};
use serde_json::Value;

use crate::{auth::Device, Error, Result, Server};

type AsyncHandler = for<'a> fn(
    &'a Server,
    &'a Device,
    &'static str,
    Value,
) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;

#[derive(Clone, Copy)]
pub(super) enum Handler {
    Blocking(fn(&Server, &Device, &'static str, Value) -> Result<Value>),
    Async(AsyncHandler),
}

#[derive(Clone, Copy)]
enum Availability {
    Always,
    Runtime,
    Hidden,
}

pub(super) struct Route {
    method: RpcMethod,
    scope: DeviceScope,
    availability: Availability,
    handler: Option<Handler>,
}

impl Route {
    pub(super) const fn core(method: RpcMethod, scope: DeviceScope, handler: Handler) -> Self {
        Self {
            method,
            scope,
            availability: Availability::Always,
            handler: Some(handler),
        }
    }

    pub(super) const fn runtime(method: RpcMethod, scope: DeviceScope, handler: Handler) -> Self {
        Self {
            method,
            scope,
            availability: Availability::Runtime,
            handler: Some(handler),
        }
    }

    pub(super) const fn transport(method: RpcMethod, scope: DeviceScope, advertised: bool) -> Self {
        let availability = if advertised {
            Availability::Always
        } else {
            Availability::Hidden
        };
        Self {
            method,
            scope,
            availability,
            handler: None,
        }
    }

    pub(super) const fn unsupported(method: RpcMethod, scope: DeviceScope) -> Self {
        Self {
            method,
            scope,
            availability: Availability::Hidden,
            handler: None,
        }
    }
}

// Preserve the order of advertised capabilities independently of the protocol enum order.
const FRAGMENTS: &[&[Route]] = &[
    super::transport::ROUTES,
    super::replay::ROUTES,
    super::devices::ROUTES,
    super::sessions::ROUTES,
    super::turns::ROUTES,
    super::settings::ROUTES,
    super::catalog::ROUTES,
    super::metering::ROUTES,
    super::decision::ROUTES,
    super::keepalive::ROUTES,
    super::mcp::ROUTES,
    super::unwired::ROUTES,
];

// Every protocol method must appear exactly once, even if this server cannot handle it.
const _: () = {
    let mut seen = [false; RpcMethod::ALL.len()];
    let mut count = 0;
    let mut i = 0;
    while i < FRAGMENTS.len() {
        let fragment = FRAGMENTS[i];
        let mut j = 0;
        while j < fragment.len() {
            let id = fragment[j].method as usize;
            assert!(!seen[id], "duplicate RPC method registration");
            seen[id] = true;
            j += 1;
        }
        count += fragment.len();
        i += 1;
    }
    assert!(count == seen.len(), "missing RPC method registration");
};

fn routes() -> impl Iterator<Item = &'static Route> {
    FRAGMENTS.iter().flat_map(|fragment| fragment.iter())
}

pub(super) fn advertised_methods(runtime_available: bool) -> Vec<&'static str> {
    routes()
        .filter(|route| match route.availability {
            Availability::Always => true,
            Availability::Runtime => runtime_available,
            Availability::Hidden => false,
        })
        .map(|route| route.method.as_str())
        .collect()
}

fn authorized_route(device: &Device, method: &str) -> Result<&'static Route> {
    let route = routes()
        .find(|route| route.method.as_str() == method)
        .ok_or_else(|| Error::rpc(-32601, "METHOD_NOT_FOUND"))?;
    // Known but unwired methods still require their original scope before rejection.
    device.require(route.scope)?;
    Ok(route)
}

pub(super) fn dispatch_blocking(server: &Server, device: &Device, method: &str, params: Value) -> Result<Value> {
    let route = authorized_route(device, method)?;
    match route.handler {
        Some(Handler::Blocking(handler)) => handler(server, device, route.method.as_str(), params),
        _ => Err(Error::internal()),
    }
}

pub(crate) async fn dispatch(server: &Server, device: &Device, method: &str, params: Value) -> Result<Value> {
    let route = authorized_route(device, method)?;
    let method = route.method.as_str();
    // Reuse the existing known-pure read list. Read scope alone is insufficient
    // (session.get can enqueue a decision warm-up).
    let write=if !super::is_parallel_read(method) {
        // These wait for a hot drain to end; do that before taking a permit, never while holding one.
        if matches!(method,"turn.send"|"input.cancel") {
            if let Some(rt)=&server.runtime { rt.wait_hot_drain().await?; }
        }
        match &server.hot_ingress {Some(g)=>Some(g.admit(format!("rpc {method}")).await?), None=>None}
    } else {None};
    match route.handler {
        Some(Handler::Blocking(handler)) => {
            let server = server.clone();
            let device = device.clone();
            crate::blocking(move || {let _permit=write;handler(&server, &device, method, params)}).await
        }
        Some(Handler::Async(handler)) => {
            let held=write.is_some();
            let _permit=write;
            crate::HOLDS_HOT_PERMIT.scope(held,handler(server, device, method, params)).await
        },
        None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    }
}
