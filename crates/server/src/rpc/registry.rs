//! The table of RPC methods: who may call each one, what answers it, and which ones a server offers.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use harness_types::{DeviceScope, RpcMethod};
use serde_json::Value;

use crate::{auth::Device, runtime_bridge::RuntimeService, Error, HotPermit, Result, Server};

pub(super) type Runtime = Arc<RuntimeService>;

/// `S` is what the handler works on: the server, or the runtime for a method that needs one.
pub(super) enum Handler<S: 'static> {
    Blocking(fn(&S, &Device, &'static str, Value) -> Result<Value>),
    Async(for<'a> fn(&'a S, &'a Device, &'static str, Value) -> BoxFuture<'a, Result<Value>>),
}

enum Target {
    Server(Handler<Server>),
    Runtime(Handler<Runtime>),
    /// Answered by the connection, because the call changes the state of the connection.
    Connection,
}

pub(super) struct Route {
    method: RpcMethod,
    scope: DeviceScope,
    target: Target,
    parallel: bool,
}

impl Route {
    const fn new(method: RpcMethod, scope: DeviceScope, target: Target) -> Self {
        Self { method, scope, target, parallel: false }
    }

    pub(super) const fn core(method: RpcMethod, scope: DeviceScope, handler: Handler<Server>) -> Self {
        Self::new(method, scope, Target::Server(handler))
    }

    pub(super) const fn runtime(method: RpcMethod, scope: DeviceScope, handler: Handler<Runtime>) -> Self {
        Self::new(method, scope, Target::Runtime(handler))
    }

    pub(super) const fn connection(method: RpcMethod, scope: DeviceScope) -> Self {
        Self::new(method, scope, Target::Connection)
    }

    /// For a read that changes nothing: it may finish before earlier reads of its connection, and it is
    /// answered while a hot deploy holds changes back. The Read scope alone does not say that:
    /// `session.get` can write an audit row, because it warms the decision pool.
    pub(super) const fn parallel(mut self) -> Self {
        self.parallel = true;
        self
    }

    const fn is_blocking(&self) -> bool {
        matches!(self.target, Target::Server(Handler::Blocking(_)) | Target::Runtime(Handler::Blocking(_)))
    }
}

const ROUTES: &[&[Route]] = &[
    super::connection::ROUTES,
    super::replay::ROUTES,
    super::devices::ROUTES,
    super::sessions::ROUTES,
    super::turns::ROUTES,
    super::settings::ROUTES,
    super::catalog::ROUTES,
    super::metering::ROUTES,
    super::decision::ROUTES,
    super::workbench::ROUTES,
    super::automation::ROUTES,
    super::system::ROUTES,
];

// Every method of the protocol has exactly one route.
const _: () = {
    let mut seen = [false; RpcMethod::ALL.len()];
    let mut count = 0;
    let mut i = 0;
    while i < ROUTES.len() {
        let mut j = 0;
        while j < ROUTES[i].len() {
            let route = &ROUTES[i][j];
            assert!(!seen[route.method as usize], "an RPC method has two routes");
            assert!(!route.parallel || route.is_blocking(), "a parallel read runs on a blocking thread");
            seen[route.method as usize] = true;
            j += 1;
        }
        count += ROUTES[i].len();
        i += 1;
    }
    assert!(count == seen.len(), "an RPC method has no route");
};

fn routes() -> impl Iterator<Item = &'static Route> {
    ROUTES.iter().copied().flatten()
}

fn find(method: &str) -> Option<&'static Route> {
    routes().find(|route| route.method.as_str() == method)
}

fn authorized(device: &Device, method: &str) -> Result<&'static Route> {
    let route = find(method).ok_or_else(|| Error::rpc(-32601, "METHOD_NOT_FOUND"))?;
    device.require(route.scope)?;
    Ok(route)
}

/// Clients disable a method for good when they get this code, so nothing but a missing part of the server
/// may answer with it. Use -32019 for an error of the call.
fn runtime(server: &Server) -> Result<&Runtime> {
    server.runtime.as_ref().ok_or_else(|| Error::rpc(-32007, "CAPABILITY_UNSUPPORTED"))
}

pub(super) fn is_parallel(method: &str) -> bool {
    find(method).is_some_and(|route| route.parallel)
}

/// The methods that `initialize` offers. It is not one of them: the client has just called it.
pub(super) fn offered(server: &Server) -> Vec<&'static str> {
    routes()
        .filter(|route| match route.target {
            Target::Server(_) => true,
            Target::Runtime(_) => server.runtime.is_some(),
            Target::Connection => route.method != RpcMethod::Initialize,
        })
        .map(|route| route.method.as_str())
        .collect()
}

/// Runs a parallel read on the current thread, which has to be a blocking one.
pub(super) fn dispatch_parallel(server: &Server, device: &Device, method: &str, params: Value) -> Result<Value> {
    let route = authorized(device, method)?;
    match &route.target {
        Target::Server(Handler::Blocking(handler)) => handler(server, device, route.method.as_str(), params),
        Target::Runtime(Handler::Blocking(handler)) => handler(runtime(server)?, device, route.method.as_str(), params),
        _ => Err(Error::internal()),
    }
}

pub(crate) async fn dispatch(server: &Server, device: &Device, method: &str, params: Value) -> Result<Value> {
    let route = authorized(device, method)?;
    match &route.target {
        Target::Server(handler) => {
            let permit = admit(server, route).await?;
            run(handler, server, device, route.method.as_str(), params, permit).await
        }
        Target::Runtime(handler) => {
            let runtime = runtime(server)?;
            // These two wait until a hot drain is over. That comes before the permit: the drain waits for permits.
            if matches!(route.method, RpcMethod::TurnSend | RpcMethod::InputCancel) {
                runtime.wait_hot_drain().await?;
            }
            let permit = admit(server, route).await?;
            run(handler, runtime, device, route.method.as_str(), params, permit).await
        }
        Target::Connection => Err(Error::rpc(-32600, "INVALID_REQUEST")),
    }
}

/// Keeps the snapshot of a hot deploy from being taken in the middle of a change.
async fn admit(server: &Server, route: &Route) -> Result<Option<HotPermit>> {
    match &server.hot_ingress {
        Some(gate) if !route.parallel => Ok(Some(gate.admit(format!("rpc {}", route.method.as_str())).await?)),
        _ => Ok(None),
    }
}

async fn run<S: Clone + Send + Sync + 'static>(
    handler: &Handler<S>,
    target: &S,
    device: &Device,
    method: &'static str,
    params: Value,
    permit: Option<HotPermit>,
) -> Result<Value> {
    match *handler {
        Handler::Blocking(handler) => {
            let (target, device) = (target.clone(), device.clone());
            crate::blocking(move || {
                let _permit = permit;
                handler(&target, &device, method, params)
            })
            .await
        }
        Handler::Async(handler) => {
            let held = permit.is_some();
            let _permit = permit;
            crate::HOLDS_HOT_PERMIT.scope(held, handler(target, device, method, params)).await
        }
    }
}

#[cfg(test)]
mod tests;
