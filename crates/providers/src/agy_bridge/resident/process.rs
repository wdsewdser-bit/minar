//! A resident `agy` as a process of the system.

use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex};

use harness_types::ProviderError;
use tokio::sync::mpsc;

use super::super::process::watch_stderr;

pub trait ResidentStdin: Send + Sync {
    fn write_line(&self, line: &str) -> std::io::Result<()>;
}

struct Pipe(Mutex<ChildStdin>);

impl ResidentStdin for Pipe {
    fn write_line(&self, line: &str) -> std::io::Result<()> {
        let mut pipe = self.0.lock().expect("resident stdin");
        pipe.write_all(line.as_bytes())?;
        pipe.flush()
    }
}

/// A running resident. Dropped, it is killed together with everything it started.
pub struct SpawnedAgyResident {
    pub pid: u32,
    pub stdin: Arc<dyn ResidentStdin>,
    pub stdout: mpsc::UnboundedReceiver<String>,
    pub kill: Box<dyn Fn() + Send + Sync>,
}

impl Drop for SpawnedAgyResident {
    fn drop(&mut self) {
        (self.kill)();
    }
}

pub(in crate::agy_bridge) fn spawn_system_resident(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> Result<SpawnedAgyResident, ProviderError> {
    fn unavailable(error: impl std::fmt::Display) -> ProviderError {
        ProviderError::Transport { message: format!("resident spawn: {error}"), retryable: true }
    }
    let mut cmd = harness_process::command(bin);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    let (mut child, kill, root_exited): (Child, Box<dyn Fn() + Send + Sync>, _) = {
        let job = harness_tools::JobObject::new().map_err(unavailable)?;
        let child = harness_tools::spawn_in_job(&mut cmd, &job).map_err(unavailable)?;
        let job = Arc::new(Mutex::new(Some(job)));
        let waiter = Arc::downgrade(&job);
        let cleanup = |job: &Mutex<Option<harness_tools::JobObject>>| {
            if let Some(job) = job.lock().expect("resident job").take() {
                let _ = job.terminate(1);
            }
        };
        (child, Box::new(move || cleanup(&job)), move || {
            if let Some(job) = waiter.upgrade() {
                cleanup(&job);
            }
        })
    };
    #[cfg(unix)]
    let (mut child, kill, root_exited): (Child, Box<dyn Fn() + Send + Sync>, _) = {
        use std::os::unix::process::CommandExt;
        let child = cmd.process_group(0).spawn().map_err(unavailable)?;
        let pid = child.id();
        let kill_group = move || harness_process::kill_process_tree(pid);
        (child, Box::new(kill_group), kill_group)
    };
    let pid = child.id();
    let stdin = Arc::new(Pipe(Mutex::new(child.stdin.take().expect("piped stdin"))));
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::unbounded_channel();
    let stop = Arc::new(root_exited);
    let stop_signed_out = Arc::clone(&stop);
    watch_stderr(child.stderr.take(), move || stop_signed_out());
    std::thread::spawn(move || {
        let _ = child.wait();
        stop();
    });
    std::thread::spawn(move || {
        for line in crate::child_output::lines(stdout).map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
        drop(tx);
    });
    Ok(SpawnedAgyResident { pid, stdin, stdout: rx, kill })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::oneshot;

    use super::*;

    struct NoInput;
    impl ResidentStdin for NoInput {
        fn write_line(&self, _: &str) -> std::io::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn process_owner_is_dropped_even_when_spawn_result_has_already_been_sent() {
        for drop_first in [false, true] {
            let killed = Arc::new(AtomicUsize::new(0));
            let flags = killed.clone();
            let (_, stdout) = mpsc::unbounded_channel();
            let process = SpawnedAgyResident {
                pid: 0,
                stdin: Arc::new(NoInput),
                stdout,
                kill: Box::new(move || {
                    flags.fetch_add(1, Ordering::SeqCst);
                }),
            };
            let (tx, rx) = oneshot::channel();
            if drop_first {
                drop(rx);
                assert!(tx.send(process).is_err());
            } else {
                assert!(tx.send(process).is_ok());
                assert_eq!(killed.load(Ordering::SeqCst), 0);
                drop(rx);
            }
            assert_eq!(killed.load(Ordering::SeqCst), 1);
        }
    }
}
