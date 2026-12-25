mod credential;
mod mcp_config;
mod quota;
mod rpc;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};

use harness_types::ProviderError;

use credential::Credential;

pub(crate) use mcp_config::{build_mcp_bundle, McpBundle};
pub(crate) use quota::{apply_turn_sample, update_quota_cache, QuotaCache};
pub(crate) use rpc::{BridgeOutputFrame, BridgeProcessClient, RunningKills, StartingClaudeTurn};

/// Spawned Claude Node bridge handle.
pub struct SpawnedClaudeBridge {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub kill: Arc<dyn Fn() + Send + Sync>,
}

/// Starts the bridge process. Tests give it a recorded one.
pub trait ClaudeBridgeRunner: Send + Sync + 'static {
    fn supports_hot_attach(&self) -> bool {
        false
    }

    /// Only a keeper-owned SDK turn carries a stable bridge identity. Probes
    /// remain anonymous, so they can never be mistaken for a parked query.
    fn spawn_session(
        &self,
        _session_id: &str,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.spawn(node, script, cwd, env)
    }

    fn attach_session(&self, _session_id: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
        Err(ProviderError::CapabilityUnsupported { capability: "running Claude bridge attach".into() })
    }

    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError>;
}

/// Production `ClaudeBridgeRunner` spawning `node bridge/claude/main.mjs`.
pub struct SystemClaudeBridgeRunner;

/// Opt in with a mounted file; the parent never exports the credential.
pub fn claude_api_key_mode() -> bool {
    std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE").is_some()
}

impl ClaudeBridgeRunner for SystemClaudeBridgeRunner {
    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, false)
    }
}

impl SystemClaudeBridgeRunner {
    /// The keeper must own the whole Windows tree through the bridge's own Job.
    /// Do not fall back to an unmanaged spawn when it cannot be created or assigned.
    pub fn spawn_keeper_owned(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, true)
    }

    fn spawn_system(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
        own_job: bool,
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        if !script_path.is_file() {
            return Err(ProviderError::Protocol {
                message: format!("claude-bridge script not found: {}", script_path.display()),
            });
        }
        let credential = Credential::mounted()?;
        let failed = |message: String| ProviderError::Transport { message, retryable: false };
        let command = || bridge_command(node_bin, script_path, cwd, env_vars, credential.as_ref());
        let (mut child, tree) = ProcessTree::spawn(command, own_job).map_err(|e| {
            let node_bin = harness_process::path_for_node(node_bin);
            failed(format!("failed to spawn claude-bridge ({} {}): {e}", node_bin.display(), script_path.display()))
        })?;
        let pid = tree.pid;
        let stdin = child.stdin.take().ok_or_else(|| failed("claude-bridge stdin pipe unavailable".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| failed("claude-bridge stdout pipe unavailable".into()))?;
        let stderr = child.stderr.take();

        let child = Arc::new(Mutex::new(Some(child)));
        let running = Arc::clone(&child);
        std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                log_stderr(pid, stderr, credential.as_ref());
            }
            if let Some(mut child) = running.lock().expect("child").take() {
                if let Ok(status) = child.wait() {
                    eprintln!("[claude-bridge {pid}] exited: {status}");
                }
            }
        });
        let kill = move || {
            // Tell a requested kill apart from a crash.
            eprintln!("[claude-bridge {pid}] kill requested");
            tree.kill();
            if let Some(mut child) = child.lock().expect("child").take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        };
        Ok(SpawnedClaudeBridge { stdin: Box::new(stdin), stdout: Box::new(stdout), kill: Arc::new(kill) })
    }
}

/// `node main.mjs` with the environment of the caller, and with nothing of the user's own Claude settings that would
/// change the account, the address or the models.
fn bridge_command(
    node_bin: &Path,
    script_path: &Path,
    cwd: &Path,
    env_vars: &[(String, String)],
    credential: Option<&Credential>,
) -> Command {
    let mut command = harness_process::command(harness_process::path_for_node(node_bin).as_os_str());
    command.arg(harness_process::path_for_node(script_path).as_os_str());
    for key in [
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL",
    ] {
        command.env_remove(key);
    }
    if cwd.is_dir() {
        command.current_dir(harness_process::path_for_node(cwd).as_ref());
    }
    for (name, value) in env_vars {
        if name.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            command.env(name, harness_process::path_for_node(Path::new(value)).as_os_str());
        } else {
            command.env(name, value);
        }
    }
    if let Some(credential) = credential {
        credential.give_to(&mut command);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// The bridge with every process it starts, such as the Claude program.
struct ProcessTree {
    pid: u32,
    #[cfg(windows)]
    job: Option<harness_tools::JobObject>,
}

impl ProcessTree {
    /// With `own_job` the tree gets a Windows job object of its own, or the start fails. Other systems have none.
    fn spawn(
        command: impl Fn() -> Command,
        #[cfg_attr(not(windows), allow(unused_variables))] own_job: bool,
    ) -> std::io::Result<(Child, Self)> {
        #[cfg(windows)]
        if own_job {
            let (child, job) = crate::process_job::spawn_child_own_job(command)?;
            let tree = Self { pid: child.id(), job: Some(job) };
            return Ok((child, tree));
        }
        let child = crate::process_job::spawn_child(command)?;
        let tree = Self {
            pid: child.id(),
            #[cfg(windows)]
            job: None,
        };
        Ok((child, tree))
    }

    fn kill(&self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            // The thread that reads stderr usually owns the `Child`; the job confirms the exit.
            let _ = job.terminate(1);
            if !job.wait_until_empty(std::time::Duration::from_secs(2)) {
                eprintln!("[claude-bridge {}] job still has processes after terminate", self.pid);
            }
            return;
        }
        harness_process::kill_process_tree(self.pid);
    }
}

/// Copies what the bridge complains about to our own log, until it ends.
fn log_stderr(pid: u32, stderr: ChildStderr, credential: Option<&Credential>) {
    drain_claude_stderr(BufReader::new(stderr), |line, truncated| {
        let suffix = if truncated { " [truncated]" } else { "" };
        let safe = redact_claude_stderr_line(line, credential.map(Credential::secret));
        eprintln!("[claude-bridge {pid}] {safe}{suffix}");
    });
}

/// Preserve local stderr diagnostics, including arbitrary Node loader errors.
/// Windows output need not be UTF-8. Drain every byte without constructing an
/// unbounded line or copying it into session events.
pub(super) fn drain_claude_stderr(mut stderr: impl BufRead, mut emit: impl FnMut(&str, bool)) {
    const LINE_BYTES: usize = 2000;
    let mut line = Vec::with_capacity(LINE_BYTES);
    let mut truncated = false;
    loop {
        let buf = match stderr.fill_buf() {
            Ok(buf) if !buf.is_empty() => buf,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        };
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(buf.len());
        let keep = end.min(LINE_BYTES - line.len());
        line.extend_from_slice(&buf[..keep]);
        truncated |= keep < end;
        stderr.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            emit(String::from_utf8_lossy(&line).trim_end(), truncated);
            line.clear();
            truncated = false;
        }
    }
    if !line.is_empty() || truncated {
        emit(String::from_utf8_lossy(&line).trim_end(), truncated);
    }
}

#[test]
fn claude_stderr_preserves_loader_errors_after_invalid_utf8_and_large_lines() {
    let mut stderr = vec![0xff; 200_000];
    stderr.extend_from_slice(b"\nUnexpected loader failure: synthetic fixture\r\nlast diagnostic");
    let mut captured = Vec::new();
    drain_claude_stderr(BufReader::with_capacity(257, &stderr[..]), |line, truncated| {
        captured.push((line.to_owned(), truncated));
    });
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0], ("�".repeat(2000), true));
    assert_eq!(captured[1], ("Unexpected loader failure: synthetic fixture".into(), false));
    assert_eq!(captured[2], ("last diagnostic".into(), false));
}

pub(super) fn redact_claude_stderr_line<'a>(
    line: &'a str,
    secrets: impl IntoIterator<Item = &'a str>,
) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(line);
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret) {
            out = std::borrow::Cow::Owned(out.replace(secret, "[REDACTED]"));
        }
    }
    out
}
