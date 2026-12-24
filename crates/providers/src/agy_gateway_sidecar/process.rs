//! One gateway process: its command, its folders, its output and how it becomes ready.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, timeout_at, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const LOG_BYTES: usize = 8192;
/// Ports of other local services.
const RESERVED_PORTS: [u16; 5] = [8766, 18766, 18767, 8787, 8788];

pub(super) fn gateway_error(message: String) -> ProviderError {
    ProviderError::Transport { message: format!("AGY gateway startup/readiness: {message}"), retryable: false }
}

pub(super) fn check_port(port: u16) -> Result<(), ProviderError> {
    if port < 1024 || RESERVED_PORTS.contains(&port) {
        return Err(gateway_error(format!("port {port} is reserved or invalid")));
    }
    Ok(())
}

/// Asks gateways for `/health`.
pub(super) struct Health(reqwest::Client);

impl Health {
    pub(super) const TIMEOUT: Duration = Duration::from_millis(500);

    pub(super) fn new() -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Self::TIMEOUT)
            .build()
            .expect("AGY gateway health client");
        Self(client)
    }

    /// Another service could have won the race for the port of a new gateway: with `owner_pid`, only that process
    /// counts. Old gateways that someone started by hand do not report a PID.
    pub(super) async fn ready(&self, port: u16, owner_pid: Option<u32>) -> bool {
        async {
            let mut response = self.0.get(format!("http://127.0.0.1:{port}/health")).send().await.ok()?;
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
}

/// Waits until `child` answers on `port`. A child that does not within `limit` is stopped; the error ends with its
/// output.
pub(super) async fn wait_ready(
    mut child: ManagedChild,
    health: &Health,
    port: u16,
    limit: Duration,
) -> Result<ManagedChild, String> {
    let pid = child.id();
    let ready = async {
        loop {
            if let Some(status) = child.status().map_err(|e| format!("checking child: {e}"))? {
                return Err(format!("sidecar exited before readiness ({status})"));
            }
            if health.ready(port, Some(pid)).await {
                return Ok(());
            }
            sleep(POLL_INTERVAL).await;
        }
    };
    let reason = match timeout_at(Instant::now() + limit, ready).await {
        Ok(Ok(())) => return Ok(child),
        Ok(Err(reason)) => reason,
        Err(_) => format!("timed out after {limit:?} waiting for /health"),
    };
    child.stop(Duration::from_millis(500)).await;
    child.drain_logs().await;
    Err(format!("{reason} on 127.0.0.1:{port}{}", child.log_tail()))
}

pub(super) fn gateway_dir(exe: &Path, repo: &Path) -> PathBuf {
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
    Ok(gateway_dir(&exe, Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").as_path()))
}

/// The internal ports are those of the MITM proxy and of the Go forwarder.
pub(super) fn launch(dir: &Path, port: u16, internal: Option<(u16, u16)>) -> Result<ManagedChild, String> {
    spawn(&mut gateway_command(dir, port, internal)?)
}

pub(super) fn spawn(command: &mut Command) -> Result<ManagedChild, String> {
    ManagedChild::spawn(command).map_err(|e| {
        let script = command.get_args().next().unwrap_or_default();
        format!("could not start Node.js (node on PATH) for {}: {e}", Path::new(script).display())
    })
}

pub(super) fn gateway_command(dir: &Path, port: u16, internal: Option<(u16, u16)>) -> Result<Command, String> {
    // Keeper pool canonicalizes to a \\?\ verbatim path; Node ESM realpath rejects it (EISDIR lstat 'D:').
    let dir = harness_process::path_for_node(dir);
    let script = dir.join("server.mjs");
    if !script.is_file() {
        return Err(format!("sidecar entry point not found: {}", script.display()));
    }
    let mut command = harness_process::command("node");
    command.arg(&script).arg("--harness-managed").env("AGY_GW_PORT", port.to_string());
    if let Some((proxy, forwarder)) = internal {
        command.env("AGY_GW_PROXY_PORT", proxy.to_string());
        // The Node entry point binds AGY_GW_FORWARD_PORT. Up to 8c4c4eae only the second name was
        // passed and nothing read it, so every generation fought over the default 18878.
        command.env("AGY_GW_FORWARD_PORT", forwarder.to_string());
        command.env("AGY_GW_UPSTREAM_PORT", forwarder.to_string());
    }
    if let Some(state) = gateway_state_in(|name| std::env::var_os(name)) {
        command.env("AGY_GW_STATE", state);
    }
    command.env("AGY_GW_ACCOUNTS_ROOT", crate::agy_accounts::default_agy_accounts_root());
    if std::env::var_os("AGY_GW_BIN").is_none() {
        command.env("AGY_GW_BIN", crate::agy_bridge::resolve_agy_bin(None));
    }
    Ok(command)
}

/// The folder with the certificate and the built forwarder. By default the gateway would look next to its script,
/// where every release has a folder of its own. An instance with its own home uses the certificate of the user until
/// it has one itself.
pub(super) fn gateway_state_in(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(state) = var("AGY_GW_STATE").filter(|state| !state.is_empty()) {
        return Some(state.into());
    }
    let has_certificate = |dir: &Path| dir.join("tls/leaf.key").is_file();
    let own = harness_process::harness_home_in(&var)?.join("agy-gateway");
    if has_certificate(&own) {
        return Some(own);
    }
    let of_user = harness_process::user_home_in(&var).map(|home| home.join(".harness").join("agy-gateway"));
    Some(of_user.filter(|dir| has_certificate(dir)).unwrap_or(own))
}

type Log = Arc<Mutex<Vec<u8>>>;

pub(super) struct ManagedChild {
    child: Child,
    job: harness_tools::JobObject,
    stdout: Log,
    stderr: Log,
    readers: Vec<JoinHandle<()>>,
}

impl ManagedChild {
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        let job = harness_tools::JobObject::new()?;
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = harness_tools::spawn_in_job(command, &job)?;
        let mut owned =
            Self { child, job, stdout: Default::default(), stderr: Default::default(), readers: Vec::new() };
        let stdout = tokio::process::ChildStdout::from_std(owned.child.stdout.take().unwrap())?;
        let stderr = tokio::process::ChildStderr::from_std(owned.child.stderr.take().unwrap())?;
        owned.readers.push(tokio::spawn(read_log(stdout, Arc::clone(&owned.stdout))));
        owned.readers.push(tokio::spawn(read_log(stderr, Arc::clone(&owned.stderr))));
        Ok(owned)
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub(super) async fn stop(&mut self, grace: Duration) {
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

    pub(super) fn log_tail(&self) -> String {
        let mut tail = String::new();
        for (name, log) in [("stdout", &self.stdout), ("stderr", &self.stderr)] {
            let log = log.lock().unwrap();
            let text = String::from_utf8_lossy(&log);
            let lines: Vec<_> = text.lines().filter(|line| !line.trim().is_empty()).collect();
            if !lines.is_empty() {
                tail.push_str(&format!("\n{name} (tail):\n{}", lines[lines.len().saturating_sub(6)..].join("\n")));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_dir::TempDir;

    #[test]
    fn an_instance_borrows_the_certificate_of_the_user_until_it_has_its_own() {
        let temp = TempDir::new();
        let home = |name: &str| {
            ["HARNESS_HOME", "HOME"].iter().position(|key| *key == name).map(|i| temp.join(["own", "user"][i]).into())
        };
        let own = temp.join("own").join("agy-gateway");
        let of_user = temp.join("user").join(".harness").join("agy-gateway");
        for (certificate, expected) in [(None, &own), (Some(&of_user), &of_user), (Some(&own), &own)] {
            if let Some(dir) = certificate {
                std::fs::create_dir_all(dir.join("tls")).unwrap();
                std::fs::write(dir.join("tls/leaf.key"), "").unwrap();
            }
            assert_eq!(gateway_state_in(home).as_ref(), Some(expected));
        }
        assert_eq!(gateway_state_in(|name| (name == "AGY_GW_STATE").then(|| "set".into())), Some("set".into()));
    }

    #[test]
    fn the_gateway_uses_the_account_folder_of_the_server() {
        let command = gateway_command(&resolve_current_gateway_dir().unwrap(), 20_000, None).unwrap();
        let root = command.get_envs().find(|(name, _)| *name == "AGY_GW_ACCOUNTS_ROOT").and_then(|(_, root)| root);
        assert_eq!(root, Some(crate::agy_accounts::default_agy_accounts_root().as_os_str()));
    }
}
