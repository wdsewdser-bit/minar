mod mcp_config;
mod quota;
mod rpc;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;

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

pub(super) fn read_claude_api_key(path: &Path) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let raw = std::fs::read_to_string(path).map_err(|_| invalid())?;
    parse_claude_api_key(&raw)
}

pub(super) fn parse_claude_api_key(raw: &str) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let key = raw.trim_end_matches(['\r', '\n']);
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    Ok(key.to_owned())
}

#[test]
fn claude_api_key_file_fails_closed() {
    for bad in ["", "  ", "dummy\nsecond"] {
        assert!(parse_claude_api_key(bad).is_err());
    }
    assert_eq!(parse_claude_api_key("offline-example\r\n").unwrap(), "offline-example");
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

    pub(super) fn spawn_system(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
        #[cfg_attr(not(windows), allow(unused_variables))] require_job: bool,
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        if !script_path.is_file() {
            return Err(ProviderError::Protocol {
                message: format!("claude-bridge script not found: {}", script_path.display()),
            });
        }
        let api_file = std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE");
        let oauth_file = std::env::var_os("HARNESS_CLAUDE_OAUTH_TOKEN_FILE");
        if api_file.is_some() && oauth_file.is_some() {
            return Err(ProviderError::Protocol { message: "choose only one mounted Claude credential".into() });
        }
        let api_key = api_file.map(|file| read_claude_api_key(Path::new(&file))).transpose()?;
        let oauth_token = oauth_file
            .map(|file| {
                read_claude_api_key(Path::new(&file)).map_err(|_| ProviderError::Protocol {
                    message: "Claude OAuth token file is unreadable or invalid".into(),
                })
            })
            .transpose()?;
        let cleaned_script = harness_process::path_for_node(script_path);
        let node_bin = harness_process::path_for_node(node_bin);
        // The Node process is in a kill-on-close job object too, together with the claude process it starts.
        let build_cmd = || {
            let mut cmd = harness_process::command(node_bin.as_os_str());
            cmd.arg(cleaned_script.as_os_str());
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
                cmd.env_remove(key);
            }
            if cwd.is_dir() {
                cmd.current_dir(harness_process::path_for_node(cwd).as_ref());
            }
            for (k, v) in env_vars {
                if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
                    cmd.env(k, harness_process::path_for_node(Path::new(v)).as_os_str());
                } else {
                    cmd.env(k, v);
                }
            }
            if let Some(token) = &oauth_token {
                // Resolve mounted benchmark credentials only at the bridge boundary.
                // Never put them on a process command line or into provider logs.
                for name in [
                    "HARNESS_CLAUDE_OAUTH_TOKEN_FILE",
                    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_API_KEY",
                    "HARNESS_CLAUDE_API_KEY_MODE",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                ] {
                    cmd.env_remove(name);
                }
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", token);
            }
            if let Some(key) = &api_key {
                for name in [
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_BASE_URL",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                    "HARNESS_CLAUDE_API_KEY_FILE",
                ] {
                    cmd.env_remove(name);
                }
                cmd.env("ANTHROPIC_API_KEY", key).env("HARNESS_CLAUDE_API_KEY_MODE", "1");
            }
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd
        };

        #[cfg(windows)]
        let mut job = None;
        #[cfg(windows)]
        let spawn = if require_job {
            crate::process_job::spawn_child_own_job(build_cmd).map(|(child, own)| {
                job = Some(own);
                child
            })
        } else {
            crate::process_job::spawn_child(build_cmd)
        };
        #[cfg(not(windows))]
        let spawn = crate::process_job::spawn_child(build_cmd);
        let mut child: Child = spawn.map_err(|e| ProviderError::Transport {
            message: format!("failed to spawn claude-bridge ({} {}): {e}", node_bin.display(), script_path.display()),
            retryable: false,
        })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdin pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdout pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stderr = child.stderr.take();

        let child_arc = Arc::new(Mutex::new(Some(child)));
        let child_reap = Arc::clone(&child_arc);
        std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                drain_claude_stderr(BufReader::new(stderr), |line, truncated| {
                    let suffix = if truncated { " [truncated]" } else { "" };
                    let safe = redact_claude_stderr_line(line, api_key.as_deref(), oauth_token.as_deref());
                    eprintln!("[claude-bridge {pid}] {safe}{suffix}");
                });
            }
            if let Some(mut c) = child_reap.lock().expect("child").take() {
                if let Ok(status) = c.wait() {
                    eprintln!("[claude-bridge {pid}] exited: {status}");
                }
            }
        });

        let child_kill = Arc::clone(&child_arc);
        let kill_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // Tell a requested kill apart from a crash.
            eprintln!("[claude-bridge {pid}] kill requested");
            #[cfg(windows)]
            if let Some(job) = &job {
                // The reaper thread usually owns `Child`; confirm exit through the job.
                let _ = job.terminate(1);
                if !job.wait_until_empty(Duration::from_secs(2)) {
                    eprintln!("[claude-bridge {pid}] job still has processes after terminate");
                }
            } else {
                harness_process::kill_process_tree(pid);
            }
            #[cfg(not(windows))]
            harness_process::kill_process_tree(pid);
            if let Some(mut c) = child_kill.lock().expect("child").take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        });

        Ok(SpawnedClaudeBridge { stdin: Box::new(stdin), stdout: Box::new(stdout), kill: kill_fn })
    }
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
    api_key: Option<&str>,
    oauth_token: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(line);
    for secret in [api_key, oauth_token].into_iter().flatten() {
        if !secret.is_empty() && out.contains(secret) {
            out = std::borrow::Cow::Owned(out.replace(secret, "[REDACTED]"));
        }
    }
    out
}
