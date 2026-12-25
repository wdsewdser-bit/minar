use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::config::HARNESS_MCP_SERVER_NAME;
use super::protocol::{is_signed_out, tail_utf8_bytes};
use super::resident_stream::{spawn_system_resident, SpawnedAgyResident};

/// Starts `agy`. Tests use a fake one.
pub trait AgyCommandRunner: Send + Sync + 'static {
    fn version(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    fn usage(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    /// Test runners may return immediately; real processes enforce cancellation/deadline.
    fn usage_controlled(
        &self,
        agy_bin: &Path,
        cancel: &CancellationToken,
        _timeout: Duration,
    ) -> Result<String, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        self.usage(agy_bin)
    }
    /// Quota of one account. `account_dir` is its own login directory, `None` the default login of this machine.
    /// Quota of one account: `account_dir` is its isolated login, `None` the default login of the machine.
    fn usage_for_account(
        &self,
        agy_bin: &Path,
        account_dir: Option<&Path>,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<String, ProviderError> {
        if account_dir.is_some() {
            return Err(ProviderError::Transport {
                message: "account usage not supported by this runner".into(),
                retryable: true,
            });
        }
        self.usage_controlled(agy_bin, cancel, timeout)
    }
    fn mcp_add(&self, agy_bin: &Path, script_path: &str) -> Result<(), ProviderError>;
    fn spawn_turn(
        &self,
        agy_bin: &Path,
        args: &[String],
        cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError>;
    /// An error must mean AGY could not have received an argv-supplied prompt.
    fn spawn_resident(
        &self,
        _agy_bin: &Path,
        _args: &[String],
        _cwd: &Path,
        _env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        Err(ProviderError::Transport {
            message: "resident stream mode not supported by this runner".into(),
            retryable: true,
        })
    }
}

pub struct SpawnedAgyTurn {
    pub pid: u32,
    pub stdout_lines: mpsc::UnboundedReceiver<String>,
    pub stderr_handle: std::thread::JoinHandle<String>,
    pub wait_handle: std::thread::JoinHandle<Option<i32>>,
    pub kill_fn: Box<dyn Fn(u32) + Send + Sync>,
}

pub(super) type KillTree = Arc<dyn Fn(u32) + Send + Sync>;

/// The exit code, if there is one, and the last errors.
pub(super) type Exit = (Option<i32>, String);

pub(super) enum Output {
    Line(String),
    Exit(Exit),
}

/// A running `agy`. Dropped before its exit, it is killed together with everything it started. That includes a process
/// that nobody has taken over yet.
pub(super) struct AgyProcess {
    pub(super) pid: u32,
    lines: mpsc::UnboundedReceiver<String>,
    exit: oneshot::Receiver<Exit>,
    kill: KillTree,
    exited: bool,
}

impl AgyProcess {
    /// Starts the program on a thread that may wait.
    pub(super) fn start(
        runner: Arc<dyn AgyCommandRunner>,
        bin: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        input: String,
        env: Vec<(String, String)>,
    ) -> oneshot::Receiver<Result<Self, ProviderError>> {
        let (started, process) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = started.send(runner.spawn_turn(&bin, &args, &cwd, &input, &env).map(Self::new));
        });
        process
    }

    fn new(child: SpawnedAgyTurn) -> Self {
        let SpawnedAgyTurn { pid, stdout_lines, stderr_handle, wait_handle, kill_fn } = child;
        let (exited, exit) = oneshot::channel();
        std::thread::spawn(move || {
            let code = wait_handle.join().ok().flatten();
            let _ = exited.send((code, stderr_handle.join().unwrap_or_default()));
        });
        Self { pid, lines: stdout_lines, exit, kill: kill_fn.into(), exited: false }
    }

    /// The next line, or the exit after the last one. The exit comes only once.
    pub(super) async fn next(&mut self) -> Output {
        if let Some(line) = self.lines.recv().await {
            return Output::Line(line);
        }
        let exit = (&mut self.exit).await.unwrap_or_default();
        self.exited = true;
        Output::Exit(exit)
    }

    /// Waits for the exit and drops what is still printed.
    pub(super) async fn exited(&mut self) {
        while let Output::Line(_) = self.next().await {}
    }

    pub(super) async fn kill(&self) {
        kill_off_worker(&self.kill, self.pid).await;
    }
}

impl Drop for AgyProcess {
    fn drop(&mut self) {
        if !self.exited {
            // Killing waits, and this can run on an async worker.
            let (kill, pid) = (KillTree::clone(&self.kill), self.pid);
            std::thread::spawn(move || kill(pid));
        }
    }
}

/// Kills the tree and waits for it off the async workers: `taskkill` takes 0.1 s, under load whole seconds.
pub(super) async fn kill_off_worker(kill: &KillTree, pid: u32) {
    let kill = KillTree::clone(kill);
    let _ = tokio::task::spawn_blocking(move || kill(pid)).await;
}

/// Reads the errors of a turn to their end and returns the last ones. Signed out, AGY would wait 60 seconds for a
/// sign-in that no one can give here, so it is stopped.
pub(super) fn watch_stderr(
    stderr: Option<ChildStderr>,
    stop: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        const MAX_STDERR_BUF: usize = 16 * 1024;
        const KEEP_STDERR_TAIL: usize = 8 * 1024;
        let mut buf = Vec::new();
        if let Some(mut err) = stderr {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = err.read(&mut chunk) {
                buf.extend_from_slice(&chunk[..n]);
                if is_signed_out(&String::from_utf8_lossy(&buf)) {
                    stop();
                }
                if buf.len() > MAX_STDERR_BUF {
                    buf.drain(..buf.len() - KEEP_STDERR_TAIL);
                }
            }
        }
        tail_utf8_bytes(&String::from_utf8_lossy(&buf), KEEP_STDERR_TAIL).to_owned()
    })
}

/// The programs through which AGY opens a page: it takes the first one on PATH.
const BROWSER_OPENERS: &[&str] = if cfg!(windows) {
    &["rundll32.cmd"]
} else if cfg!(target_os = "macos") {
    &["open"]
} else {
    &["xdg-open", "x-www-browser", "www-browser", "wslview"]
};

/// A signed-out AGY opens the browser by itself, which nobody wants during a turn: PATH starts with a program that does
/// nothing.
/// Signed out, AGY opens a browser by itself. No one asked for a sign-in during a turn: on PATH it first finds
/// programs that do nothing.
pub(super) fn without_browser() -> Option<(String, String)> {
    static SHIMS: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut shims = SHIMS.lock().ok()?;
    // Systems clean their temporary directory while the server runs.
    let complete = |dir: &PathBuf| BROWSER_OPENERS.iter().all(|name| dir.join(name).is_file());
    if !shims.as_ref().is_some_and(complete) {
        *shims = Some(browser_shims().ok()?);
    }
    let dirs = std::iter::once(shims.clone()?);
    let path = std::env::join_paths(dirs.chain(std::env::split_paths(&std::env::var_os("PATH")?))).ok()?;
    Some(("PATH".to_owned(), path.into_string().ok()?))
}

#[cfg(windows)]
fn browser_shims() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join("minar-no-browser");
    std::fs::create_dir_all(&dir)?;
    for name in BROWSER_OPENERS {
        std::fs::write(dir.join(name), "")?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn browser_shims() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    // Everyone can write to /tmp. A new directory of our own: nobody else can put programs on our PATH.
    let created = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = std::env::temp_dir().join(format!("minar-no-browser-{}-{created}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    for name in BROWSER_OPENERS {
        let mut shim = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(dir.join(name))?;
        shim.write_all(b"#!/bin/sh\n")?;
    }
    Ok(dir)
}

/// Own Child until reaped; kill tree before joining pipe readers.
pub fn run_usage_command(
    build: impl Fn() -> Command,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<String, ProviderError> {
    run_command(build, cancel, timeout, false)
}

/// `alone`: the system refuses any other process it tries to start.
#[cfg_attr(not(windows), allow(unused_variables))]
fn run_command(
    build: impl Fn() -> Command,
    cancel: &CancellationToken,
    timeout: Duration,
    alone: bool,
) -> Result<String, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    let command = || {
        let mut cmd = build();
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    };
    // A dedicated job also kills descendants after the root exits.
    #[cfg(windows)]
    let job = if alone { harness_tools::JobObject::single_process() } else { harness_tools::JobObject::new() }
        .map_err(|e| ProviderError::Transport { message: format!("usage job unavailable: {e}"), retryable: true })?;
    #[cfg(windows)]
    let spawned = harness_tools::spawn_in_job(&mut command(), &job);
    #[cfg(not(windows))]
    let spawned = crate::process_job::spawn_child(command);
    let mut child = spawned
        .map_err(|e| ProviderError::Transport { message: format!("failed to spawn usage: {e}"), retryable: true })?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_pipe = |pipe: Option<std::process::ChildStdout>| {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    };
    let out = std::thread::spawn(move || read_pipe(stdout));
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let deadline = std::time::Instant::now() + timeout;
    let mut failure = None;
    let terminate = || {
        #[cfg(windows)]
        if job.terminate(1).is_ok() {
            return;
        }
        harness_process::kill_process_tree(pid);
    };
    let status = loop {
        if cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            failure = Some(if cancel.is_cancelled() {
                ProviderError::Cancelled
            } else {
                ProviderError::Transport { message: "agy usage deadline exceeded".into(), retryable: true }
            });
            terminate();
            let _ = child.kill();
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) if out.is_finished() && err.is_finished() => break Some(status),
            Ok(_) => {}
            Err(e) => {
                failure = Some(ProviderError::Transport { message: e.to_string(), retryable: true });
                terminate();
                let _ = child.kill();
                break child.wait().ok();
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    // Successful roots must also leave no background descendants.
    #[cfg(windows)]
    {
        let _ = job.terminate(1);
        let reap_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while job.active_process_count().unwrap_or(0) > 0 && std::time::Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if !status.is_some_and(|s| s.success()) {
        return Err(ProviderError::Transport {
            message: format!("agy usage failed: {}", String::from_utf8_lossy(&stderr)),
            retryable: true,
        });
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub struct SystemAgyCommandRunner;

impl AgyCommandRunner for SystemAgyCommandRunner {
    fn version(&self, agy_bin: &Path) -> Result<String, ProviderError> {
        run_usage_command(
            || {
                let mut cmd = harness_process::command(agy_bin);
                cmd.arg("--version");
                cmd
            },
            &CancellationToken::new(),
            crate::process_job::START_LIMIT,
        )
    }

    fn usage(&self, agy_bin: &Path) -> Result<String, ProviderError> {
        self.usage_controlled(agy_bin, &CancellationToken::new(), Duration::from_secs(20))
    }

    fn usage_controlled(
        &self,
        agy_bin: &Path,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<String, ProviderError> {
        self.usage_for_account(agy_bin, None, cancel, timeout)
    }

    fn usage_for_account(
        &self,
        agy_bin: &Path,
        account_dir: Option<&Path>,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<String, ProviderError> {
        // Not `--print=/usage`: signed out, that opens a browser and waits, while `usage` just fails. No child processes either.
        // Not `--print=/usage`: signed out, that opens a browser and waits for a sign-in, while `usage` only reports it; nor may it start any other process.
        run_command(
            || {
                let mut cmd = harness_process::command(agy_bin);
                // Isolated the way the gateway runs a turn of that account.
                if let Some(dir) = account_dir {
                    cmd.arg(format!("--gemini_dir={}", dir.display())).env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
                }
                cmd.args(["usage", "--json"]).envs(without_browser());
                cmd
            },
            cancel,
            timeout,
            true,
        )
        .map_err(|error| match error {
            ProviderError::Transport { message, .. } if message.contains("sign in") => {
                ProviderError::AuthRequired { message }
            }
            error => error,
        })
    }

    fn mcp_add(&self, agy_bin: &Path, script_path: &str) -> Result<(), ProviderError> {
        run_usage_command(
            || {
                let mut cmd = harness_process::command(agy_bin);
                cmd.args(["mcp", "add", HARNESS_MCP_SERVER_NAME]).arg(harness_process::node_bin()).arg(script_path);
                cmd
            },
            &CancellationToken::new(),
            crate::process_job::START_LIMIT,
        )
        .map(|_| ())
    }

    fn spawn_turn(
        &self,
        agy_bin: &Path,
        args: &[String],
        cwd: &Path,
        stdin_payload: &str,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        // In a kill-on-close job object the system ends the whole tree even if this server is killed.
        let build_cmd = || {
            let mut cmd = harness_process::command(agy_bin);
            cmd.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            for (k, v) in env_vars {
                cmd.env(k, v);
            }
            cmd
        };
        let mut child: Child = crate::process_job::spawn_child(build_cmd).map_err(|e| ProviderError::Transport {
            message: format!("failed to spawn agy ({}): {e}", agy_bin.display()),
            retryable: false,
        })?;
        let pid = child.id();

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = mpsc::unbounded_channel();

        // Spawn stdout & stderr drainers before feeding stdin to prevent Windows 4KiB pipe deadlocks.
        std::thread::spawn(move || {
            if let Some(out) = stdout {
                for line in crate::child_output::lines(out).map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        });

        let stderr_handle = watch_stderr(stderr, move || harness_process::kill_process_tree(pid));

        if let Some(mut stdin) = stdin {
            let payload = stdin_payload.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&payload);
                let _ = stdin.flush();
                drop(stdin);
            });
        }

        let wait_handle = std::thread::spawn(move || child.wait().ok().and_then(|st| st.code()));

        Ok(SpawnedAgyTurn {
            pid,
            stdout_lines: rx,
            stderr_handle,
            wait_handle,
            kill_fn: Box::new(harness_process::kill_process_tree),
        })
    }

    fn spawn_resident(
        &self,
        agy_bin: &Path,
        args: &[String],
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        spawn_system_resident(agy_bin, args, cwd, env_vars)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Starts a process that never ends by itself and counts how often it is killed.
    struct Endless(Arc<AtomicUsize>);

    impl AgyCommandRunner for Endless {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            unreachable!()
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            unreachable!()
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            let (stop, stopped) = std::sync::mpsc::channel();
            let kills = Arc::clone(&self.0);
            let (lines, stdout_lines) = mpsc::unbounded_channel();
            Ok(SpawnedAgyTurn {
                pid: 1,
                stdout_lines,
                stderr_handle: std::thread::spawn(|| "last words".to_owned()),
                wait_handle: std::thread::spawn(move || {
                    let _lines = lines;
                    let _ = stopped.recv();
                    Some(1)
                }),
                kill_fn: Box::new(move |_| {
                    kills.fetch_add(1, Ordering::SeqCst);
                    let _ = stop.send(());
                }),
            })
        }
    }

    #[tokio::test]
    async fn a_process_that_nobody_takes_over_is_killed() {
        let kills = Arc::new(AtomicUsize::new(0));
        let start = || {
            let runner = Arc::new(Endless(Arc::clone(&kills)));
            AgyProcess::start(runner, "agy".into(), vec![], ".".into(), String::new(), vec![])
        };
        let mut process = start().await.unwrap().unwrap();
        process.kill().await;
        assert!(matches!(process.next().await, Output::Exit((Some(1), stderr)) if stderr == "last words"));
        drop(process);

        let mut started = start();
        let limit = std::time::Instant::now() + Duration::from_secs(30);
        // The process has arrived, and only then the turn that asked for it ends.
        while started.is_empty() && std::time::Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        started.close();
        drop(started);
        while kills.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(kills.load(Ordering::SeqCst), 2, "once by us, once because it was dropped, never after its exit");
    }
}
