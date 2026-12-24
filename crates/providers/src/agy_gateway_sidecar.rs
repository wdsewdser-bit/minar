//! On-demand ownership of the local AGY gateway. External gateways are never stopped.

mod pool;
mod process;

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::ProviderError;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub use pool::KeeperAgyGatewayPool;
pub use process::resolve_current_gateway_dir;
use process::{check_port, gateway_error, launch, wait_ready, Health, ManagedChild};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

type Launcher = dyn Fn(u16) -> Result<ManagedChild, String> + Send + Sync;

pub struct AgyGatewaySidecar {
    health: Health,
    state: tokio::sync::Mutex<State>,
    failure_epoch: AtomicU64,
    closed: CancellationToken,
    launcher: Box<Launcher>,
    startup_timeout: Duration,
    keeper_client: std::sync::RwLock<Option<Arc<dyn crate::keeper_http::KeeperAgyGatewayClient>>>,
}

#[derive(Default)]
struct State {
    owned: Option<ManagedChild>,
    failure: Option<(u64, u16, ProviderError)>,
}

impl Default for AgyGatewaySidecar {
    fn default() -> Self {
        Self::new(Box::new(|port| launch(&resolve_current_gateway_dir()?, port, None)), STARTUP_TIMEOUT)
    }
}

impl AgyGatewaySidecar {
    fn new(launcher: Box<Launcher>, startup_timeout: Duration) -> Self {
        Self {
            health: Health::new(),
            state: Default::default(),
            failure_epoch: AtomicU64::new(0),
            closed: CancellationToken::new(),
            launcher,
            startup_timeout,
            keeper_client: std::sync::RwLock::new(None),
        }
    }

    pub fn set_keeper_client(&self, client: Arc<dyn crate::keeper_http::KeeperAgyGatewayClient>) {
        *self.keeper_client.write().unwrap() = Some(client);
    }

    #[cfg(test)]
    pub(crate) async fn ensure_ready(&self, base_url: &str, cancel: &CancellationToken) -> Result<(), ProviderError> {
        let _ = self.ensure_ready_resolved(base_url, cancel).await?;
        Ok(())
    }

    pub(crate) async fn ensure_ready_resolved(
        &self,
        base_url: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<String>), ProviderError> {
        let Some(port) = managed_port(base_url) else {
            return Ok((base_url.to_owned(), None)); // Explicit nonlocal URLs / custom paths are externally managed.
        };
        check_port(port)?;
        let keeper = self.keeper_client.read().unwrap().clone();
        if let Some(keeper) = keeper {
            let dir = resolve_current_gateway_dir().map_err(gateway_error)?;
            let info = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = self.closed.cancelled() => return Err(ProviderError::Cancelled),
                res = keeper.ensure_gateway(dir, Some(port)) => res?,
            };
            let rewritten = rewrite_base_url_origin(base_url, &info.url);
            let gen_id = (!info.gen_id.is_empty()).then_some(info.gen_id);
            return Ok((rewritten, gen_id));
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ProviderError::Cancelled),
            _ = self.closed.cancelled() => Err(ProviderError::Cancelled),
            result = self.ensure_local(port) => result.map(|()| (base_url.to_owned(), None)),
        }
    }

    async fn ensure_local(&self, port: u16) -> Result<(), ProviderError> {
        let observed = self.failure_epoch.load(Ordering::Relaxed);
        // Lock-free fast-path: once the sidecar answers /health, concurrent requests
        // must not serialize behind `self.state` while waiting on HTTP probes.
        if self.health.ready(port, None).await {
            return Ok(());
        }
        let mut state = self.state.lock().await;
        if let Some((epoch, failed_port, error)) = &state.failure {
            if *epoch != observed && *failed_port == port {
                return Err(error.clone());
            }
        }
        let result = self.ensure_locked(port, &mut state.owned).await;
        if let Err(error) = &result {
            // Waiters on this attempt see its failure; a subsequent request can retry
            // after the user fixes the dependency or frees the port.
            let epoch = self.failure_epoch.fetch_add(1, Ordering::Relaxed) + 1;
            state.failure = Some((epoch, port, error.clone()));
        }
        result
    }

    async fn ensure_locked(&self, port: u16, owned: &mut Option<ManagedChild>) -> Result<(), ProviderError> {
        // Keep an unready child local so dropping a cancelled startup also drops the
        // process-tree guard. The registry retains only a child that became ready.
        if let Some(child) = owned.as_mut() {
            if child.status().map_err(|e| gateway_error(e.to_string()))?.is_some() {
                *owned = None;
            }
        }
        if self.health.ready(port, None).await {
            return Ok(());
        }
        if let Some(child) = owned.as_ref() {
            // Do not kill a still-running gateway just because a probe failed; it may have
            // active model requests. Reap/restart if it actually exits, on the next request.
            return Err(gateway_error(format!(
                "gateway on 127.0.0.1:{port} is running but /health is not ready{}",
                child.log_tail()
            )));
        }
        if matches!(
            timeout(Health::TIMEOUT, tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))).await,
            Ok(Ok(_))
        ) {
            return Err(gateway_error(format!(
                "port 127.0.0.1:{port} is occupied but /health did not report ready (no child was started)"
            )));
        }

        let child = (self.launcher)(port).map_err(gateway_error)?;
        *owned = Some(wait_ready(child, &self.health, port, self.startup_timeout).await.map_err(gateway_error)?);
        Ok(())
    }

    pub async fn shutdown(&self, grace: Duration) {
        self.closed.cancel();
        if let Some(mut child) = self.state.lock().await.owned.take() {
            child.stop(grace).await;
        }
    }
}

fn managed_port(base_url: &str) -> Option<u16> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    (url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && matches!(url.path().trim_end_matches('/'), "" | "/v1beta")
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.port_or_known_default())
    .flatten()
}

fn rewrite_base_url_origin(base_url: &str, new_origin: &str) -> String {
    let Ok(orig) = reqwest::Url::parse(base_url.trim()) else {
        return new_origin.trim_end_matches('/').to_owned();
    };
    let path = orig.path().trim_end_matches('/');
    let origin = new_origin.trim_end_matches('/');
    if path.is_empty() {
        origin.to_owned()
    } else {
        format!("{origin}{path}")
    }
}

#[cfg(test)]
mod tests;
