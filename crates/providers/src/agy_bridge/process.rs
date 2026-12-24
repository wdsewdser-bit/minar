use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use harness_types::ProviderError;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::config::HARNESS_MCP_SERVER_NAME;
use super::protocol::{is_signed_out, tail_utf8_bytes};
use super::resident_stream::{spawn_system_resident, SpawnedAgyResident};
/// 进程树终止 / Kill process tree（共享实现在 harness-process）。
pub use harness_process::kill_process_tree;

/// 抽象进程执行接口，便于单元测试注入假 `agy` 进程与 `/usage` 输出。
pub trait AgyCommandRunner: Send + Sync + 'static {
    fn version(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    fn usage(&self, agy_bin: &Path) -> Result<String, ProviderError>;
    /// 测试 runner 可复用即时结果；真实进程必须尊重取消与截止时间 / Test runners may return immediately; real processes enforce cancellation/deadline.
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
    /// 查询一个账号的额度：`account_dir` 是它独立的登录目录，`None` 为本机默认登录。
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

pub(super) type KillTree = std::sync::Arc<dyn Fn(u32) + Send + Sync>;

/// Kills the tree and waits for it off the async workers: `taskkill` takes 0.1 s, under load whole seconds.
pub(super) async fn kill_off_worker(kill: &KillTree, pid: u32) {
    let kill = KillTree::clone(kill);
    let _ = tokio::task::spawn_blocking(move || kill(pid)).await;
}

/// 没登录的 AGY 会自己打开浏览器，靠的是 PATH 里的 rundll32。回合里没人要它登录，让它先找到一个空的。
/// Signed out, AGY opens a browser by itself through the rundll32 on PATH. No one asked for a sign-in during a turn: it finds an empty one first.
pub(super) fn without_browser() -> Option<(String, String)> {
    if !cfg!(windows) {
        return None;
    }
    let dir = std::env::temp_dir().join("minar-no-browser");
    let shim = dir.join("rundll32.cmd");
    if !shim.is_file() {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(&shim, "").ok()?;
    }
    let path = std::env::var("PATH").ok()?;
    Some(("PATH".to_owned(), format!("{};{path}", dir.display())))
}

/// 拥有 Child 直到 wait 回收；取消后先杀树再回收输出 / Own Child until reaped; kill tree before joining pipe readers.
pub fn run_usage_command(
    build: impl Fn() -> Command,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<String, ProviderError> {
    run_command(build, cancel, timeout, false)
}

/// `alone`：系统不许它再起别的进程 / `alone`: the system refuses any other process it tries to start.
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
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd
    };
    // 独立 Job 保证父进程先退出时也能回收持有管道的后代 / A dedicated job also kills descendants after the root exits.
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
        // Unix 也按独立进程组终止，覆盖父进程先退出的情形 / Kill the Unix process group even when its root has exited.
        #[cfg(unix)]
        {
            let _ = harness_process::command("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        kill_process_tree(pid);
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
    // 正常退出也清理后台后代，并等待 Job 清空 / Successful roots must also leave no background descendants.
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
            Duration::from_secs(10),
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
        // 不能用 `--print=/usage`：没登录时它会打开浏览器等人登录，`usage` 只报错；再起进程也一律不许。
        // Not `--print=/usage`: signed out, that opens a browser and waits for a sign-in, while `usage` only reports it; nor may it start any other process.
        run_command(
            || {
                let mut cmd = harness_process::command(agy_bin);
                // 与网关为该账号起回合时的隔离方式一致 / Isolated the way the gateway runs a turn of that account.
                if let Some(dir) = account_dir {
                    cmd.arg(format!("--gemini_dir={}", dir.display())).env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
                }
                cmd.args(["usage", "--json"]);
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
                cmd.args(["mcp", "add", HARNESS_MCP_SERVER_NAME, "node", script_path]);
                cmd
            },
            &CancellationToken::new(),
            Duration::from_secs(10),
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
        // 子进程统一在 kill-on-close Job Object 内启动：即使服务被强杀也由 OS 清理整棵进程树。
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
                let mut reader = BufReader::new(out);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let stderr_handle = std::thread::spawn(move || {
            const MAX_STDERR_BUF: usize = 16 * 1024;
            const KEEP_STDERR_TAIL: usize = 8 * 1024;
            let mut buf = Vec::new();
            if let Some(mut err) = stderr {
                let mut chunk = [0u8; 4096];
                loop {
                    match err.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            // 没登录：AGY 会等 60 秒，这里没人能登录 / Signed out: AGY would wait 60 seconds for a sign-in no one can give here.
                            if is_signed_out(&String::from_utf8_lossy(&buf)) {
                                kill_process_tree(pid);
                            }
                            if buf.len() > MAX_STDERR_BUF {
                                let drop_len = buf.len() - KEEP_STDERR_TAIL;
                                buf.drain(..drop_len);
                            }
                        }
                    }
                }
            }
            tail_utf8_bytes(&String::from_utf8_lossy(&buf), KEEP_STDERR_TAIL).to_owned()
        });

        if let Some(mut stdin) = stdin {
            let payload = stdin_payload.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&payload);
                let _ = stdin.flush();
                drop(stdin);
            });
        }

        let wait_handle = std::thread::spawn(move || child.wait().ok().and_then(|st| st.code()));

        Ok(SpawnedAgyTurn { pid, stdout_lines: rx, stderr_handle, wait_handle, kill_fn: Box::new(kill_process_tree) })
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
