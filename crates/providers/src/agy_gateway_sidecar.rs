//! On-demand ownership of the Windows AGY gateway. External gateways are never stopped.

use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(5);
const DEFAULT_PROXY_PORT: u16 = 18877;
const DEFAULT_UPSTREAM_PORT: u16 = 18878;
const LOG_BYTES: usize = 8192;
/// Launches of one gateway generation before a port conflict is reported to the caller.
const PORT_ATTEMPTS: usize = 3;

type Launcher = dyn Fn(u16) -> Result<ManagedChild, String> + Send + Sync;
/// (gateway dir, service port, MITM proxy port, Go forwarder port)
type PoolLauncher = dyn Fn(&Path, u16, u16, u16) -> Result<ManagedChild, String> + Send + Sync;

pub struct AgyGatewaySidecar {
    client: reqwest::Client,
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
        Self::new(Box::new(launch), STARTUP_TIMEOUT)
    }
}

impl AgyGatewaySidecar {
    fn new(launcher: Box<Launcher>, startup_timeout: Duration) -> Self {
        Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PROBE_TIMEOUT)
                .build()
                .expect("AGY gateway health client"),
            state: Default::default(),
            failure_epoch: AtomicU64::new(0),
            closed: CancellationToken::new(),
            launcher,
            startup_timeout,
            keeper_client: std::sync::RwLock::new(None),
        }
    }

    pub fn set_keeper_client(
        &self,
        client: Arc<dyn crate::keeper_http::KeeperAgyGatewayClient>,
    ) {
        *self.keeper_client.write().unwrap() = Some(client);
    }

    #[cfg(test)]
    pub(crate) async fn ensure_ready(
        &self,
        base_url: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ProviderError> {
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
        if port < 1024 || [8766, 18766, 18767, 8787, 8788].contains(&port) {
            return Err(gateway_error(format!("port {port} is reserved or invalid")));
        }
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
        if self.healthy(port, None).await {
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

    async fn ensure_locked(
        &self,
        port: u16,
        owned: &mut Option<ManagedChild>,
    ) -> Result<(), ProviderError> {
        // Keep an unready child local so dropping a cancelled startup also drops the
        // process-tree guard. The registry retains only a child that became ready.
        if let Some(child) = owned.as_mut() {
            if child
                .status()
                .map_err(|e| gateway_error(e.to_string()))?
                .is_some()
            {
                *owned = None;
            }
        }
        if self.healthy(port, None).await {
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
            timeout(
                PROBE_TIMEOUT,
                tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            )
            .await,
            Ok(Ok(_))
        ) {
            return Err(gateway_error(format!(
                "port 127.0.0.1:{port} is occupied but /health did not report ready (no child was started)"
            )));
        }

        let deadline = Instant::now() + self.startup_timeout;
        let mut child = (self.launcher)(port).map_err(gateway_error)?;
        let pid = child.child.id();
        let wait = async {
            loop {
                if let Some(status) = child.status().map_err(|e| format!("checking child: {e}"))? {
                    return Err(format!("sidecar exited before readiness ({status})"));
                }
                if self.healthy(port, Some(pid)).await {
                    return Ok(());
                }
                sleep(POLL_INTERVAL).await;
            }
        };
        let reason = match tokio::time::timeout_at(deadline, wait).await {
            Ok(Ok(())) => {
                *owned = Some(child);
                return Ok(());
            }
            Ok(Err(reason)) => reason,
            Err(_) => format!(
                "timed out after {:?} waiting for /health",
                self.startup_timeout
            ),
        };
        child.stop(Duration::from_millis(500)).await;
        child.drain_logs().await;
        Err(gateway_error(format!(
            "{reason} on 127.0.0.1:{port}{}",
            child.log_tail()
        )))
    }

    async fn healthy(&self, port: u16, owner_pid: Option<u32>) -> bool {
        async {
            let mut response = self
                .client
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if body.len() + chunk.len() > 1024 {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            let health: serde_json::Value = serde_json::from_slice(&body).ok()?;
            // Old manually launched versions only returned {ok:true}. For a new owned
            // child require its PID, since another service could have won the bind race.
            Some(
                health["ok"].as_bool() == Some(true)
                    && owner_pid.is_none_or(|pid| health["pid"].as_u64() == Some(u64::from(pid))),
            )
        }
        .await
        .unwrap_or(false)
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

/// Whether a gateway that exited early blamed a taken (or, on Windows, reserved) port.
fn is_port_conflict(log_tail: &str) -> bool {
    ["already in use", "listen EACCES", "bind:"]
        .iter()
        .any(|needle| log_tail.contains(needle))
}

fn gateway_error(message: String) -> ProviderError {
    ProviderError::Transport {
        message: format!("AGY gateway startup/readiness: {message}"),
        retryable: false,
    }
}

fn gateway_dir(exe: &Path, repo: &Path) -> PathBuf {
    let relative = Path::new("sidecars/agy-gateway");
    let packaged = exe.with_file_name("sidecars").join("agy-gateway");
    if packaged.join("server.mjs").is_file() {
        packaged
    } else {
        repo.join(relative)
    }
}

pub fn resolve_current_gateway_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("locating Harness executable: {e}"))?;
    Ok(gateway_dir(
        &exe,
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .as_path(),
    ))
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

fn launch(port: u16) -> Result<ManagedChild, String> {
    let dir = resolve_current_gateway_dir()?;
    launch_from_dir_with_ports(&dir, port, None, None)
}

fn allocate_internal_ports(
    used_ports: &std::collections::HashSet<u16>,
    preferred_proxy: u16,
    preferred_upstream: u16,
) -> Result<(u16, u16), ProviderError> {
    let pick = |preferred: u16,
                reserved: &std::collections::HashSet<u16>|
     -> Result<(u16, std::net::TcpListener), ProviderError> {
        if !reserved.contains(&preferred) {
            if let Ok(listener) = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, preferred)) {
                return Ok((preferred, listener));
            }
        }
        for _ in 0..8 {
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .map_err(|e| gateway_error(format!("allocating internal loopback port: {e}")))?;
            let port = listener
                .local_addr()
                .map_err(|e| gateway_error(format!("reading internal loopback port: {e}")))?
                .port();
            if !reserved.contains(&port) {
                return Ok((port, listener));
            }
        }
        Err(gateway_error("could not allocate distinct internal loopback port".to_owned()))
    };

    let (proxy_port, _proxy_guard) = pick(preferred_proxy, used_ports)?;
    let mut reserved_for_up = used_ports.clone();
    reserved_for_up.insert(proxy_port);
    let (upstream_port, _up_guard) = pick(preferred_upstream, &reserved_for_up)?;
    Ok((proxy_port, upstream_port))
}

fn launch_from_dir_with_ports(
    dir: &Path,
    port: u16,
    proxy_port: Option<u16>,
    upstream_port: Option<u16>,
) -> Result<ManagedChild, String> {
    spawn_gateway(&mut gateway_command(dir, port, proxy_port, upstream_port)?)
}

fn spawn_gateway(command: &mut Command) -> Result<ManagedChild, String> {
    ManagedChild::spawn(command).map_err(|e| {
        let script = command.get_args().next().unwrap_or_default();
        format!(
            "could not start Node.js (node on PATH) for {}: {e}",
            Path::new(script).display()
        )
    })
}

fn gateway_command(
    dir: &Path,
    port: u16,
    proxy_port: Option<u16>,
    upstream_port: Option<u16>,
) -> Result<Command, String> {
    if !cfg!(windows) {
        return Err("automatic launch requires Windows; start a gateway externally".into());
    }
    // Keeper pool canonicalizes to a \\?\ verbatim path; Node ESM realpath rejects it (EISDIR lstat 'D:').
    let dir = harness_process::path_for_node(dir);
    let script = dir.join("server.mjs");
    if !script.is_file() {
        return Err(format!(
            "sidecar entry point not found: {}",
            script.display()
        ));
    }
    let mut command = harness_process::command("node");
    command
        .arg(&script)
        .arg("--harness-managed")
        .env("AGY_GW_PORT", port.to_string());
    if let Some(p) = proxy_port {
        command.env("AGY_GW_PROXY_PORT", p.to_string());
    }
    if let Some(p) = upstream_port {
        // The Node entry point binds AGY_GW_FORWARD_PORT. Up to 8c4c4eae only the second name was
        // passed and nothing read it, so every generation fought over the default 18878.
        command.env("AGY_GW_FORWARD_PORT", p.to_string());
        command.env("AGY_GW_UPSTREAM_PORT", p.to_string());
    }
    // 部署版本各自一个目录，默认 .runtime 会随版本变化、找不到证书；未显式设置时固定到 ~/.harness/agy-gateway。
    // Releases live in per-version dirs; pin the state (TLS leaf, logs) to a stable per-user dir unless overridden.
    if std::env::var_os("AGY_GW_STATE").is_none() {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            command.env("AGY_GW_STATE", Path::new(&home).join(".harness").join("agy-gateway"));
        }
    }
    if std::env::var_os("AGY_GW_ACCOUNTS_ROOT").is_none() {
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            command.env(
                "AGY_GW_ACCOUNTS_ROOT",
                Path::new(&home).join(".harness").join("agy-accounts"),
            );
        }
    }
    if std::env::var_os("AGY_GW_BIN").is_none() {
        command.env("AGY_GW_BIN", crate::agy_bridge::resolve_agy_bin(None));
    }
    Ok(command)
}

type Log = Arc<Mutex<Vec<u8>>>;

struct ManagedChild {
    child: Child,
    job: harness_tools::JobObject,
    stdout: Log,
    stderr: Log,
    readers: Vec<JoinHandle<()>>,
}

impl ManagedChild {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        let job = harness_tools::JobObject::new()?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = harness_tools::spawn_in_job(command, &job)?;
        let mut owned = Self {
            child,
            job,
            stdout: Default::default(),
            stderr: Default::default(),
            readers: Vec::new(),
        };
        let stdout = tokio::process::ChildStdout::from_std(owned.child.stdout.take().unwrap())?;
        let stderr = tokio::process::ChildStderr::from_std(owned.child.stderr.take().unwrap())?;
        owned
            .readers
            .push(tokio::spawn(read_log(stdout, Arc::clone(&owned.stdout))));
        owned
            .readers
            .push(tokio::spawn(read_log(stderr, Arc::clone(&owned.stderr))));
        Ok(owned)
    }

    fn status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    async fn stop(&mut self, grace: Duration) {
        // The managed Node entry point treats EOF as shutdown, not a request to an
        // HTTP listener that might belong to another process.
        drop(self.child.stdin.take());
        let _ = timeout(grace, async {
            while matches!(self.status(), Ok(None)) {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        self.terminate();
    }

    fn terminate(&mut self) {
        let _ = self.job.terminate(1);
        if matches!(self.status(), Ok(None)) {
            let _ = self.child.kill();
        }
    }

    async fn drain_logs(&mut self) {
        let _ = timeout(Duration::from_millis(500), async {
            for reader in &mut self.readers {
                let _ = reader.await;
            }
        })
        .await;
    }

    fn log_tail(&self) -> String {
        let mut tail = String::new();
        for (name, log) in [("stdout", &self.stdout), ("stderr", &self.stderr)] {
            let log = log.lock().unwrap();
            let text = String::from_utf8_lossy(&log);
            let lines: Vec<_> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            if !lines.is_empty() {
                tail.push_str(&format!(
                    "\n{name} (tail):\n{}",
                    lines[lines.len().saturating_sub(6)..].join("\n")
                ));
            }
        }
        if tail.is_empty() {
            tail.push_str(" (sidecar produced no output)");
        }
        tail
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.terminate();
        for reader in &self.readers {
            reader.abort();
        }
    }
}

async fn read_log(mut pipe: impl AsyncRead + Unpin, log: Log) {
    let mut chunk = [0; 1024];
    while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
        let mut log = log.lock().unwrap();
        let overflow = (log.len() + n).saturating_sub(LOG_BYTES);
        log.drain(..overflow);
        log.extend_from_slice(&chunk[..n]);
    }
}

struct GatewayGeneration {
    gen_id: String,
    gateway_dir: PathBuf,
    port: u16,
    proxy_port: u16,
    upstream_port: u16,
    child: ManagedChild,
    draining: bool,
    last_healthy_at: Instant,
}

/// Keeper-owned generational AGY gateway pool (Option C).
///
/// Survives brain restarts across hot-deploys so in-flight HTTP SSE streams through the local
/// AGY gateway never drop. When a new release ships an updated `sidecars/agy-gateway`, the old
/// generation stays alive while `active_streams > 0` and auto-reaps as soon as its last stream
/// finishes, while new requests immediately start on a new generation bound to a free loopback port.
pub struct KeeperAgyGatewayPool {
    client: reqwest::Client,
    generations: tokio::sync::Mutex<std::collections::HashMap<String, GatewayGeneration>>,
    refcounts: Arc<Mutex<std::collections::HashMap<String, usize>>>,
    draining_gens: Arc<Mutex<std::collections::HashSet<String>>>,
    seq: AtomicU64,
    startup_timeout: Duration,
    launcher: Box<PoolLauncher>,
    /// Preferred MITM proxy and Go forwarder ports; a busy one is replaced by a free port.
    internal_ports: (u16, u16),
}

impl Default for KeeperAgyGatewayPool {
    fn default() -> Self {
        Self::new()
    }
}

impl KeeperAgyGatewayPool {
    pub fn new() -> Self {
        let env_port = |names: &[&str], default: u16| {
            names
                .iter()
                .find_map(|name| std::env::var(name).ok()?.parse::<u16>().ok())
                .unwrap_or(default)
        };
        Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PROBE_TIMEOUT)
                .build()
                .expect("keeper AGY gateway health client"),
            generations: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            refcounts: Arc::new(Mutex::new(std::collections::HashMap::new())),
            draining_gens: Arc::new(Mutex::new(std::collections::HashSet::new())),
            seq: AtomicU64::new(1),
            startup_timeout: STARTUP_TIMEOUT,
            launcher: Box::new(|dir, port, proxy, upstream| {
                launch_from_dir_with_ports(dir, port, Some(proxy), Some(upstream))
            }),
            internal_ports: (
                env_port(&["AGY_GW_PROXY_PORT"], DEFAULT_PROXY_PORT),
                env_port(
                    &["AGY_GW_FORWARD_PORT", "AGY_GW_UPSTREAM_PORT"],
                    DEFAULT_UPSTREAM_PORT,
                ),
            ),
        }
    }

    pub fn gen_ref_hooks(self: &Arc<Self>) -> crate::keeper_http::GenRefHooks {
        let acquire_pool = Arc::clone(self);
        let release_pool = Arc::clone(self);
        crate::keeper_http::GenRefHooks {
            on_acquire: Arc::new(move |gen_id: &str| {
                acquire_pool.acquire_gen(gen_id);
            }),
            on_release: Arc::new(move |gen_id: &str| {
                release_pool.release_gen(gen_id);
            }),
        }
    }

    pub fn acquire_gen(&self, gen_id: &str) {
        if gen_id.is_empty() {
            return;
        }
        let mut counts = self.refcounts.lock().unwrap();
        *counts.entry(gen_id.to_owned()).or_insert(0) += 1;
    }

    pub fn release_gen(self: &Arc<Self>, gen_id: &str) {
        if gen_id.is_empty() {
            return;
        }
        let should_reap = {
            let mut counts = self.refcounts.lock().unwrap();
            let remaining = match counts.get_mut(gen_id) {
                Some(c) if *c > 1 => {
                    *c -= 1;
                    *c
                }
                _ => {
                    counts.remove(gen_id);
                    0
                }
            };
            remaining == 0 && self.draining_gens.lock().unwrap().contains(gen_id)
        };
        if should_reap {
            let pool = Arc::clone(self);
            let gid = gen_id.to_owned();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    pool.reap_draining_gen(&gid).await;
                });
            }
        }
    }

    /// Marks a generation for `release_gen` to reap with its last stream; false if it has none.
    /// Both sides decide under the refcount lock: a last stream ending right here is either
    /// already gone or finds the mark, so no generation is left behind.
    fn mark_draining_if_active(&self, gen_id: &str) -> bool {
        let counts = self.refcounts.lock().unwrap();
        let active = counts.get(gen_id).copied().unwrap_or(0) > 0;
        if active {
            self.draining_gens.lock().unwrap().insert(gen_id.to_owned());
        }
        active
    }

    async fn reap_draining_gen(&self, gen_id: &str) {
        let removed = {
            let still_zero = self.refcounts.lock().unwrap().get(gen_id).copied().unwrap_or(0) == 0;
            if !still_zero {
                return;
            }
            let mut gens = self.generations.lock().await;
            if gens.get(gen_id).is_some_and(|g| g.draining) {
                self.draining_gens.lock().unwrap().remove(gen_id);
                gens.remove(gen_id)
            } else {
                None
            }
        };
        if let Some(mut gen) = removed {
            gen.child.stop(Duration::from_secs(2)).await;
        }
    }

    async fn healthy(&self, port: u16, owner_pid: Option<u32>) -> bool {
        async {
            let mut response = self
                .client
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if body.len() + chunk.len() > 1024 {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            let health: serde_json::Value = serde_json::from_slice(&body).ok()?;
            Some(
                health["ok"].as_bool() == Some(true)
                    && owner_pid.is_none_or(|pid| health["pid"].as_u64() == Some(u64::from(pid))),
            )
        }
        .await
        .unwrap_or(false)
    }

    pub async fn ensure_gateway(
        &self,
        gateway_dir: PathBuf,
        preferred_port: Option<u16>,
    ) -> Result<crate::keeper_http::KeeperAgyGatewayInfo, ProviderError> {
        let canonical_dir = std::fs::canonicalize(&gateway_dir).unwrap_or(gateway_dir);
        let preferred = preferred_port.unwrap_or(8790);
        if preferred < 1024 || [8766, 18766, 18767, 8787, 8788].contains(&preferred) {
            return Err(gateway_error(format!(
                "port {preferred} is reserved or invalid"
            )));
        }

        // Fast path: check cached healthy generation without holding the mutex across HTTP I/O.
        let probe_candidate = {
            let mut gens = self.generations.lock().await;
            let dead_ids: Vec<String> = gens
                .iter_mut()
                .filter_map(|(id, g)| {
                    matches!(g.child.status(), Ok(Some(_))).then(|| id.clone())
                })
                .collect();
            for id in dead_ids {
                gens.remove(&id);
                self.draining_gens.lock().unwrap().remove(&id);
            }
            if let Some(g) = gens
                .values()
                .find(|g| !g.draining && g.gateway_dir == canonical_dir)
            {
                if g.last_healthy_at.elapsed() < HEALTH_CACHE_TTL {
                    return Ok(crate::keeper_http::KeeperAgyGatewayInfo {
                        url: format!("http://127.0.0.1:{}", g.port),
                        port: g.port,
                        gen_id: g.gen_id.clone(),
                    });
                }
                Some((g.gen_id.clone(), g.port, g.child.child.id()))
            } else {
                None
            }
        };

        if let Some((gen_id, port, pid)) = probe_candidate {
            // Probe /health outside the generations lock; retry once to absorb brief Node GC pauses.
            let ok = if self.healthy(port, Some(pid)).await {
                true
            } else {
                sleep(Duration::from_millis(150)).await;
                self.healthy(port, Some(pid)).await
            };
            if ok {
                let mut gens = self.generations.lock().await;
                if let Some(g) = gens.get_mut(&gen_id) {
                    if !g.draining {
                        g.last_healthy_at = Instant::now();
                        return Ok(crate::keeper_http::KeeperAgyGatewayInfo {
                            url: format!("http://127.0.0.1:{port}"),
                            port,
                            gen_id,
                        });
                    }
                }
            } else {
                // Generation failed two consecutive health probes: retire or drain it and fall
                // through to spawn a fresh generation so new requests self-heal immediately.
                let mut gens = self.generations.lock().await;
                if gens.contains_key(&gen_id) && self.mark_draining_if_active(&gen_id) {
                    gens.get_mut(&gen_id).unwrap().draining = true;
                } else if let Some(mut g) = gens.remove(&gen_id) {
                    self.draining_gens.lock().unwrap().remove(&gen_id);
                    g.child.stop(Duration::from_secs(2)).await;
                }
            }
        }

        let mut gens = self.generations.lock().await;

        // Reap any dead generations first.
        let dead_ids: Vec<String> = gens
            .iter_mut()
            .filter_map(|(id, g)| {
                matches!(g.child.status(), Ok(Some(_))).then(|| id.clone())
            })
            .collect();
        for id in dead_ids {
            gens.remove(&id);
            self.draining_gens.lock().unwrap().remove(&id);
        }

        // Another concurrent caller may have just spawned a healthy generation while we waited.
        if let Some(g) = gens
            .values()
            .find(|g| !g.draining && g.gateway_dir == canonical_dir)
        {
            if g.last_healthy_at.elapsed() < HEALTH_CACHE_TTL {
                return Ok(crate::keeper_http::KeeperAgyGatewayInfo {
                    url: format!("http://127.0.0.1:{}", g.port),
                    port: g.port,
                    gen_id: g.gen_id.clone(),
                });
            }
        }

        // If no keeper-owned generation holds preferred_port and an external gateway is already
        // healthy there, reuse the external gateway without fighting over the port.
        let preferred_owned_by_us = gens.values().any(|g| g.port == preferred);
        if !preferred_owned_by_us && self.healthy(preferred, None).await {
            return Ok(crate::keeper_http::KeeperAgyGatewayInfo {
                url: format!("http://127.0.0.1:{preferred}"),
                port: preferred,
                gen_id: String::new(),
            });
        }

        // Retire previous active generations for other gateway_dirs:
        // stop immediately if idle (0 active streams), otherwise mark draining so in-flight
        // streams finish uninterrupted.
        let mut to_stop = Vec::new();
        for (id, g) in gens.iter_mut() {
            if !g.draining && g.gateway_dir != canonical_dir {
                g.draining = self.mark_draining_if_active(id);
                if !g.draining {
                    to_stop.push(id.clone());
                }
            }
        }
        for id in to_stop {
            if let Some(mut g) = gens.remove(&id) {
                g.child.stop(Duration::from_secs(2)).await;
            }
        }

        // Ports of our own live generations, plus those a failed attempt found taken.
        let mut used_ports: std::collections::HashSet<u16> = gens
            .values()
            .flat_map(|g| [g.port, g.proxy_port, g.upstream_port])
            .collect();
        let mut attempt = 1;
        loop {
            // Pick preferred_port if free; otherwise pick a fresh free loopback port so the new
            // generation runs alongside draining generations without port collision.
            let preferred_busy = used_ports.contains(&preferred)
                || matches!(
                    timeout(
                        PROBE_TIMEOUT,
                        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, preferred))
                    )
                    .await,
                    Ok(Ok(_))
                );
            let port = if !preferred_busy {
                preferred
            } else {
                let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .map_err(|e| gateway_error(format!("allocating loopback port: {e}")))?;
                let free = listener
                    .local_addr()
                    .map_err(|e| gateway_error(format!("reading loopback port: {e}")))?
                    .port();
                drop(listener);
                free
            };

            // Allocate distinct internal MITM proxy & Go forwarder ports so concurrent draining and
            // active generations never collide on default ports 18877/18878.
            used_ports.insert(port);
            let (pref_proxy, pref_upstream) = self.internal_ports;
            let (proxy_port, upstream_port) =
                allocate_internal_ports(&used_ports, pref_proxy, pref_upstream)?;

            let deadline = Instant::now() + self.startup_timeout;
            let mut child = (self.launcher)(&canonical_dir, port, proxy_port, upstream_port)
                .map_err(gateway_error)?;
            let pid = child.child.id();
            let wait = async {
                loop {
                    if let Some(status) =
                        child.status().map_err(|e| format!("checking child: {e}"))?
                    {
                        return Err(format!("sidecar exited before readiness ({status})"));
                    }
                    if self.healthy(port, Some(pid)).await {
                        return Ok(());
                    }
                    sleep(POLL_INTERVAL).await;
                }
            };
            let reason = match tokio::time::timeout_at(deadline, wait).await {
                Ok(Ok(())) => {
                    let gen_id = format!("agygw-{}", self.seq.fetch_add(1, Ordering::Relaxed));
                    gens.insert(
                        gen_id.clone(),
                        GatewayGeneration {
                            gen_id: gen_id.clone(),
                            gateway_dir: canonical_dir,
                            port,
                            proxy_port,
                            upstream_port,
                            child,
                            draining: false,
                            last_healthy_at: Instant::now(),
                        },
                    );
                    return Ok(crate::keeper_http::KeeperAgyGatewayInfo {
                        url: format!("http://127.0.0.1:{port}"),
                        port,
                        gen_id,
                    });
                }
                Ok(Err(reason)) => reason,
                Err(_) => format!(
                    "timed out after {:?} waiting for /health",
                    self.startup_timeout
                ),
            };
            child.stop(Duration::from_millis(500)).await;
            child.drain_logs().await;
            let log = child.log_tail();
            // Someone took a port between the check above and the bind: move to fresh ports instead
            // of failing the turn that is waiting for this gateway.
            if attempt < PORT_ATTEMPTS && is_port_conflict(&log) {
                attempt += 1;
                used_ports.extend([proxy_port, upstream_port]);
                continue;
            }
            return Err(gateway_error(format!("{reason} on 127.0.0.1:{port}{log}")));
        }
    }

    pub async fn shutdown(&self, grace: Duration) {
        let mut gens = self.generations.lock().await;
        let all: Vec<_> = gens.drain().collect();
        drop(gens);
        self.draining_gens.lock().unwrap().clear();
        for (_, mut gen) in all {
            gen.child.stop(grace).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FAKE_MODE: &str = "HARNESS_TEST_GATEWAY_MODE";
    const FAKE_PORT: &str = "HARNESS_TEST_GATEWAY_PORT";

    // The test executable itself acts as the fake sidecar, so the Rust tests need
    // neither Node nor Go, AGY, a certificate, or an existing server.
    #[test]
    fn fake_sidecar_child() {
        let Ok(mode) = std::env::var(FAKE_MODE) else {
            return;
        };
        if mode == "fail" {
            for i in 1..=10 {
                eprintln!("startup log {i}");
            }
            eprintln!("missing fake forwarder executable");
            std::process::exit(17);
        }
        std::thread::spawn(|| {
            let mut buffer = [0; 1];
            let _ = std::io::stdin().read(&mut buffer);
            std::process::exit(0);
        });
        if mode == "hang" {
            eprintln!("fake is not going to listen");
            loop {
                std::thread::park();
            }
        }
        let port: u16 = std::env::var(FAKE_PORT).unwrap().parse().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 4096];
            if !matches!(stream.read(&mut request), Ok(1..)) {
                continue;
            }
            let body = if mode == "legacy" {
                r#"{"ok":true}"#.to_owned()
            } else {
                format!(r#"{{"ok":true,"pid":{}}}"#, std::process::id())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    }

    fn fake(port: u16, mode: &str) -> ManagedChild {
        let mut command = harness_process::command(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "agy_gateway_sidecar::tests::fake_sidecar_child",
                "--nocapture",
            ])
            .env(FAKE_MODE, mode)
            .env(FAKE_PORT, port.to_string());
        ManagedChild::spawn(&mut command).unwrap()
    }

    fn manager(
        mode: &'static str,
        startup_timeout: Duration,
    ) -> (AgyGatewaySidecar, Arc<AtomicUsize>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&starts);
        let manager = AgyGatewaySidecar::new(
            Box::new(move |port| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(fake(port, mode))
            }),
            startup_timeout,
        );
        (manager, starts)
    }

    fn free_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn url(port: u16) -> String {
        format!("http://127.0.0.1:{port}")
    }

    const TEST_WAIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn starts_on_first_request_and_stops_owned_child() {
        let (manager, starts) = manager("ready", TEST_WAIT);
        let port = free_port();
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        manager
            .ensure_ready(&url(port), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        manager.shutdown(TEST_WAIT).await;
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }

    #[tokio::test]
    async fn reuses_external_gateway_without_stopping_it() {
        let (manager, starts) = manager("ready", TEST_WAIT);
        let port = free_port();
        let mut external = fake(port, "legacy");
        timeout(TEST_WAIT, async {
            while !manager.healthy(port, None).await {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        manager
            .ensure_ready(&url(port), &CancellationToken::new())
            .await
            .unwrap();
        manager.shutdown(TEST_WAIT).await;
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert!(manager.healthy(port, None).await);
        external.stop(TEST_WAIT).await;
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_launch() {
        let (manager, starts) = manager("ready", TEST_WAIT);
        let addr = url(free_port());
        let cancel = CancellationToken::new();
        let (a, b, c) = tokio::join!(
            manager.ensure_ready(&addr, &cancel),
            manager.ensure_ready(&addr, &cancel),
            manager.ensure_ready(&addr, &cancel)
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        manager.shutdown(TEST_WAIT).await;
    }

    #[tokio::test]
    async fn concurrent_failures_share_one_launch_but_a_later_request_retries() {
        let (manager, starts) = manager("fail", TEST_WAIT);
        let addr = url(free_port());
        let cancel = CancellationToken::new();
        let (a, b) = tokio::join!(
            manager.ensure_ready(&addr, &cancel),
            manager.ensure_ready(&addr, &cancel)
        );
        assert_eq!(a.unwrap_err(), b.unwrap_err());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(manager.ensure_ready(&addr, &cancel).await.is_err());
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn early_exit_reports_reason_and_bounded_output_tail() {
        let (manager, _) = manager("fail", TEST_WAIT);
        let err = manager
            .ensure_ready(&url(free_port()), &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("exited before readiness") && err.contains("17"),
            "{err}"
        );
        assert!(
            err.contains("missing fake forwarder executable") && err.contains("startup log 10"),
            "{err}"
        );
        assert!(!err.contains("startup log 2"), "{err}");
    }

    #[tokio::test]
    async fn timeout_reports_reason_and_output() {
        let (manager, _) = manager("hang", Duration::from_secs(1));
        let err = manager
            .ensure_ready(&url(free_port()), &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("timed out") && err.contains("fake is not going to listen"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn occupied_port_is_not_replaced() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (manager, starts) = manager("ready", TEST_WAIT);
        let err = manager
            .ensure_ready(
                &url(listener.local_addr().unwrap().port()),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("occupied"), "{err}");
        assert_eq!(starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn healthy_fast_path_does_not_serialize_behind_state_mutex() {
        let (manager, starts) = manager("ready", TEST_WAIT);
        let port = free_port();
        let addr = url(port);
        let cancel = CancellationToken::new();
        manager.ensure_ready(&addr, &cancel).await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // Hold the async startup mutex explicitly; a healthy sidecar must STILL answer
        // concurrently without blocking behind `self.state`.
        let _held = manager.state.lock().await;
        timeout(Duration::from_secs(2), manager.ensure_ready(&addr, &cancel))
            .await
            .expect("healthy fast-path must not block on self.state mutex")
            .unwrap();
        drop(_held);
        manager.shutdown(TEST_WAIT).await;
    }

    #[test]
    fn allocate_internal_ports_avoids_reserved_ports_and_returns_distinct_pair() {
        let mut reserved = std::collections::HashSet::new();
        reserved.insert(DEFAULT_PROXY_PORT);
        reserved.insert(DEFAULT_UPSTREAM_PORT);
        let (p1, u1) =
            allocate_internal_ports(&reserved, DEFAULT_PROXY_PORT, DEFAULT_UPSTREAM_PORT).unwrap();
        assert_ne!(p1, DEFAULT_PROXY_PORT);
        assert_ne!(u1, DEFAULT_UPSTREAM_PORT);
        assert_ne!(p1, u1);
        assert!(!reserved.contains(&p1));
        assert!(!reserved.contains(&u1));
    }

    /// Real Node gateways for `KeeperAgyGatewayPool`. The command is the production one; only the
    /// state dir, the `agy` and forwarder executables and the preferred ports are replaced, so a
    /// test never touches ~/.harness or the default 18877/18878 of a gateway in use.
    #[cfg(windows)]
    struct RealGateways {
        root: PathBuf,
        ports: Arc<Mutex<Vec<u16>>>,
    }

    #[cfg(windows)]
    impl RealGateways {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("harness-agy-pool-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("state/tls")).unwrap();
            std::fs::create_dir_all(root.join("accounts")).unwrap();
            // Only read at startup; a handshake would need a real pair.
            for name in ["state/tls/leaf.key", "state/tls/leaf.crt", "agy.exe"] {
                std::fs::write(root.join(name), "unused by these tests").unwrap();
            }
            std::fs::write(
                root.join("forwarder.rs"),
                r#"fn main() {
                    let addr = std::env::args().nth(2).unwrap();
                    for _ in std::net::TcpListener::bind(addr).unwrap().incoming() {}
                }"#,
            )
            .unwrap();
            let built = harness_process::command("rustc")
                .args(["--edition=2021", "forwarder.rs"])
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(built.success());
            Self {
                root,
                ports: Default::default(),
            }
        }

        /// A release dir: `old` is the gateway of 8c4c4eae as shipped, otherwise the current one.
        fn release(&self, name: &str, old: bool) -> PathBuf {
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
            let from = if old {
                manifest.join("tests/fixtures/agy-gateway-8c4c4eae")
            } else {
                manifest.join("../../sidecars/agy-gateway")
            };
            let to = self.root.join(name);
            std::fs::create_dir_all(&to).unwrap();
            for file in ["server.mjs", "protocol.mjs"] {
                std::fs::copy(from.join(file), to.join(file)).unwrap();
            }
            to
        }

        /// `tweak` sees the finished production command and the forwarder port it was given.
        fn pool(
            &self,
            tweak: impl Fn(&mut Command, u16) + Send + Sync + 'static,
        ) -> Arc<KeeperAgyGatewayPool> {
            let root = self.root.clone();
            let ports = Arc::clone(&self.ports);
            Arc::new(KeeperAgyGatewayPool {
                launcher: Box::new(move |dir, port, proxy, upstream| {
                    let mut command = gateway_command(dir, port, Some(proxy), Some(upstream))?;
                    command
                        .env("AGY_GW_STATE", root.join("state"))
                        .env("AGY_GW_ACCOUNTS_ROOT", root.join("accounts"))
                        .env("AGY_GW_BIN", root.join("agy.exe"))
                        .env("AGY_GW_FORWARD_EXE", root.join("forwarder.exe"));
                    tweak(&mut command, upstream);
                    ports.lock().unwrap().push(upstream);
                    spawn_gateway(&mut command)
                }),
                internal_ports: (free_port(), free_port()),
                ..KeeperAgyGatewayPool::new()
            })
        }

        fn forwarder_ports(&self) -> Vec<u16> {
            self.ports.lock().unwrap().clone()
        }
    }

    #[cfg(windows)]
    impl Drop for RealGateways {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(windows)]
    fn listening(port: u16) -> bool {
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn old_and_new_gateways_run_side_by_side_across_a_hot_deploy() {
        let fixture = RealGateways::new("deploy");
        let (old, new) = (fixture.release("old", true), fixture.release("new", false));
        let pool = fixture.pool(|_, _| {});
        let preferred = free_port();

        // A stream still running on the old release keeps its gateway while the new one starts.
        let first = pool
            .ensure_gateway(old.clone(), Some(preferred))
            .await
            .unwrap();
        pool.acquire_gen(&first.gen_id);
        let second = pool.ensure_gateway(new, Some(preferred)).await.unwrap();
        pool.acquire_gen(&second.gen_id);
        // Rolling back runs the old entry point next to both.
        let third = pool.ensure_gateway(old, Some(preferred)).await.unwrap();

        for gateway in [&first, &second, &third] {
            assert!(pool.healthy(gateway.port, None).await, "{gateway:?}");
        }
        let forwarders = fixture.forwarder_ports();
        assert_eq!(forwarders.len(), 3, "no launch needed a second attempt");
        assert!(forwarders.iter().all(|port| listening(*port)));

        pool.release_gen(&first.gen_id);
        timeout(TEST_WAIT, async {
            while listening(first.port) {
                sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("the drained old gateway stops with its last stream");
        assert!(pool.healthy(second.port, None).await);
        assert!(pool.healthy(third.port, None).await);
        pool.shutdown(TEST_WAIT).await;
    }

    /// Signed out, agy opens a browser by itself through the rundll32 on PATH; in a turn the first
    /// one it finds must be empty. This agy only asks `where`, it never runs it.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_turn_gives_agy_no_way_to_open_a_browser() {
        let fixture = RealGateways::new("browser");
        std::fs::write(
            fixture.root.join("agy.rs"),
            r#"fn main() {
                let found = std::process::Command::new("where").arg("rundll32").output().unwrap();
                let exe = std::env::current_exe().unwrap();
                std::fs::write(exe.with_file_name("found"), found.stdout).unwrap();
            }"#,
        )
        .unwrap();
        let built = harness_process::command("rustc")
            .args(["--edition=2021", "agy.rs"])
            .current_dir(&fixture.root)
            .status()
            .unwrap();
        assert!(built.success());
        let pool = fixture.pool(|_, _| {});
        let gateway = pool
            .ensure_gateway(fixture.release("new", false), Some(free_port()))
            .await
            .unwrap();
        let answer = reqwest::Client::new()
            .post(format!(
                "{}/v1beta/models/gemini-4-hydrogen-low:generateContent",
                url(gateway.port)
            ))
            .body(r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#)
            .send()
            .await
            .unwrap();
        let answer = answer.text().await.unwrap();
        let found = std::fs::read_to_string(fixture.root.join("found")).expect(&answer);
        let first = std::fs::read(found.lines().next().unwrap()).unwrap();
        assert_eq!(first.len(), 0, "{found}");
        pool.shutdown(TEST_WAIT).await;
    }

    /// The keeper outlives hot deploys: one started from 8c4c4eae launches the new entry point but
    /// names the forwarder port only as AGY_GW_UPSTREAM_PORT.
    #[cfg(windows)]
    #[tokio::test]
    async fn new_gateways_run_side_by_side_under_an_old_keeper() {
        let fixture = RealGateways::new("keeper");
        let pool = fixture.pool(|command, _| {
            command.env_remove("AGY_GW_FORWARD_PORT");
        });
        let preferred = free_port();
        let first = pool
            .ensure_gateway(fixture.release("a", false), Some(preferred))
            .await
            .unwrap();
        pool.acquire_gen(&first.gen_id);
        let second = pool
            .ensure_gateway(fixture.release("b", false), Some(preferred))
            .await
            .unwrap();
        assert!(pool.healthy(first.port, None).await);
        assert!(pool.healthy(second.port, None).await);
        let forwarders = fixture.forwarder_ports();
        assert_eq!(forwarders.len(), 2);
        assert!(forwarders.iter().all(|port| listening(*port)));
        pool.shutdown(TEST_WAIT).await;
    }

    /// Another process grabs the forwarder port after it was picked and before the gateway binds.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_port_taken_during_startup_is_replaced_instead_of_failing_the_turn() {
        for old in [false, true] {
            let fixture = RealGateways::new(if old { "race-old" } else { "race-new" });
            let taken: Arc<Mutex<Option<TcpListener>>> = Default::default();
            let slot = Arc::clone(&taken);
            let pool = fixture.pool(move |_, upstream| {
                let mut slot = slot.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(TcpListener::bind((Ipv4Addr::LOCALHOST, upstream)).unwrap());
                }
            });
            let gateway = pool
                .ensure_gateway(fixture.release("r", old), Some(free_port()))
                .await
                .unwrap_or_else(|e| panic!("old={old}: {e}"));
            assert!(pool.healthy(gateway.port, None).await);
            pool.shutdown(TEST_WAIT).await;
        }
    }
}
