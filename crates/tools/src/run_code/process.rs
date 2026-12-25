//! The Node process of a resident runner: its start, its pipes, and its end together with everything it started.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::protocol::{cancelled, frame_line, parse_frame, run_code_error, runner_not_started, stderr_summary};
use super::RunCodeConfig;
use crate::process_tree::{
    bounded_wait_child, join_until, spawn_reaper_thread, spawn_tree_with_hooks, terminate_process_tree_toolhelp,
    JobObject, ProcessControlHooks, SpawnTreeOutcome,
};
use crate::{CancelToken, ToolsError};

/// Time for a runner without a program to leave by itself.
const POLITE_EXIT: Duration = Duration::from_millis(250);
/// More stderr than this is cut at its start.
const MAX_STDERR_BYTES: usize = 64 * 1024;

pub(super) enum RunnerEvent {
    Frame(Result<Value, ToolsError>),
    /// It closed its stdout.
    Exited,
    /// Its tree is being killed.
    Killed,
}

/// Kills the process tree of a runner from any thread.
pub(super) struct KillHandle {
    root_pid: u32,
    job: Option<Arc<JobObject>>,
    cleanup_timeout: Duration,
    killed: AtomicBool,
    events: mpsc::Sender<RunnerEvent>,
}

impl KillHandle {
    pub(super) fn kill_tree(&self) {
        if self.killed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.events.send(RunnerEvent::Killed);
        let deadline = Instant::now() + self.cleanup_timeout;
        if let Some(job) = &self.job {
            let _ = job.terminate(1);
            #[cfg(windows)]
            let _ = job.wait_until_empty_deadline(deadline);
        } else {
            let _ = terminate_process_tree_toolhelp(self.root_pid, 1, deadline);
        }
    }
}

pub(super) struct RunnerProcess {
    child: Option<Child>,
    /// `None` once nothing more is to come.
    stdin: Option<ChildStdin>,
    kill: Arc<KillHandle>,
    events: mpsc::Receiver<RunnerEvent>,
    stderr: Arc<Mutex<Vec<u8>>>,
    readers: Vec<JoinHandle<()>>,
}

impl RunnerProcess {
    /// Starts Node and waits until it can take a program. Cancelling `caller` ends the wait.
    pub(super) fn start(config: &RunCodeConfig, caller: &CancelToken) -> Result<Self, ToolsError> {
        let process = Self::spawn(config)?;
        let on_cancel = {
            let kill = process.kill_handle();
            caller.on_cancel(move || kill.kill_tree())
        };
        let ready = process.wait_ready(config.startup_timeout);
        drop(on_cancel);
        match ready {
            Ok(()) => Ok(process),
            Err(error) => {
                process.terminate();
                Err(error)
            }
        }
    }

    fn spawn(config: &RunCodeConfig) -> Result<Self, ToolsError> {
        let mut cmd = harness_process::command(&config.node_binary);
        cmd.arg(resolve_runner_script(config.runner_script.as_deref())?);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (mut child, job) = match spawn_tree_with_hooks(&mut cmd, &ProcessControlHooks::default())? {
            SpawnTreeOutcome::InJob { child, job } => (child, Some(job)),
            SpawnTreeOutcome::DegradedToolHelp { child, .. } => (child, None),
        };
        let stdout = child.stdout.take().expect("stdout is piped");
        let errors = child.stderr.take().expect("stderr is piped");
        let (tx, events) = mpsc::channel();
        let kill = Arc::new(KillHandle {
            root_pid: child.id(),
            job,
            cleanup_timeout: config.cleanup_timeout,
            killed: AtomicBool::new(false),
            events: tx.clone(),
        });
        let stderr = Arc::default();
        let kept = Arc::clone(&stderr);
        let reader = |name: &str| std::thread::Builder::new().name(format!("harness-runcode-{name}"));
        let readers = vec![
            reader("stdout").spawn(move || read_frames(stdout, &tx))?,
            reader("stderr").spawn(move || keep_tail(errors, &kept))?,
        ];
        Ok(Self { stdin: child.stdin.take(), child: Some(child), kill, events, stderr, readers })
    }

    fn wait_ready(&self, limit: Duration) -> Result<(), ToolsError> {
        let deadline = Instant::now() + limit;
        loop {
            match self.next_event(deadline) {
                Some(RunnerEvent::Frame(Ok(frame))) if frame["type"] == "ready" => return Ok(()),
                Some(RunnerEvent::Frame(_)) => {}
                Some(RunnerEvent::Exited) => {
                    let message = format!("node run_code runner exited before ready: {}", self.last_words());
                    return Err(run_code_error("STARTUP_FAILED", message));
                }
                Some(RunnerEvent::Killed) => return Err(cancelled()),
                None => return Err(runner_not_started(limit)),
            }
        }
    }

    /// The next thing the runner does, or `None` at the deadline.
    pub(super) fn next_event(&self, deadline: Instant) -> Option<RunnerEvent> {
        self.events.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
    }

    pub(super) fn pid(&self) -> u32 {
        self.kill.root_pid
    }

    pub(super) fn kill_handle(&self) -> Arc<KillHandle> {
        Arc::clone(&self.kill)
    }

    pub(super) fn is_alive(&mut self) -> bool {
        !self.kill.killed.load(Ordering::Acquire)
            && self.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    pub(super) fn send(&mut self, frame: &Value) -> Result<(), ToolsError> {
        let stdin = self.stdin.as_mut().ok_or(std::io::ErrorKind::BrokenPipe).map_err(std::io::Error::from)?;
        Ok(stdin.write_all(&frame_line(frame)?)?)
    }

    /// The end of stderr after stdout is closed. The other pipe may take a moment longer.
    pub(super) fn last_words(&self) -> String {
        let deadline = Instant::now() + POLITE_EXIT;
        while self.readers.iter().any(|reader| !reader.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let stderr = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        stderr_summary(&String::from_utf8_lossy(&stderr))
    }

    /// Kills the tree and waits for its end; what takes longer than the limit is left to a thread of its own.
    pub(super) fn terminate(mut self) {
        self.stdin.take();
        self.kill.kill_tree();
        let deadline = Instant::now() + self.kill.cleanup_timeout;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            if bounded_wait_child(&mut child, deadline).is_none() {
                spawn_reaper_thread(Some(child), self.kill.job.clone(), self.pid());
            }
        }
        self.join_readers(deadline);
    }

    /// Lets a runner without a program leave by itself, and kills it if that takes too long.
    pub(super) fn shutdown(mut self) {
        let _ = self.send(&json!({ "type": "shutdown" }));
        self.stdin.take();
        let deadline = Instant::now() + POLITE_EXIT;
        if self.child.as_mut().is_some_and(|child| bounded_wait_child(child, deadline).is_none()) {
            return self.terminate();
        }
        #[cfg(not(windows))]
        if let Some(job) = &self.kill.job {
            let _ = job.terminate(0);
        }
        self.join_readers(deadline);
    }

    fn join_readers(&mut self, deadline: Instant) {
        for reader in self.readers.drain(..) {
            let _ = join_until(reader, deadline);
        }
    }
}

/// Passes on the frames of stdout. A line that is not UTF-8 must not end the reading.
fn read_frames(stdout: impl Read, events: &mpsc::Sender<RunnerEvent>) {
    for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
        if let Some(frame) = parse_frame(&line) {
            if events.send(RunnerEvent::Frame(frame)).is_err() {
                return;
            }
        }
    }
    let _ = events.send(RunnerEvent::Exited);
}

fn keep_tail(mut pipe: impl Read, kept: &Mutex<Vec<u8>>) {
    let mut buffer = [0; 4096];
    loop {
        let read = match pipe.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        let surplus = (kept.len() + read).saturating_sub(MAX_STDERR_BYTES);
        kept.drain(..surplus);
        kept.extend_from_slice(&buffer[..read]);
    }
}

/// Resolve `runners/run-code/runner.mjs` path.
pub fn resolve_runner_script(explicit: Option<&Path>) -> Result<PathBuf, ToolsError> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(ToolsError::NotFound { path: p.display().to_string() });
    }
    if let Some(env_path) = std::env::var_os("HARNESS_RUN_CODE_RUNNER").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
        return Err(ToolsError::NotFound { path: p.display().to_string() });
    }

    let rel = Path::new("runners").join("run-code").join("runner.mjs");
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(5) {
            let candidate = ancestor.join(&rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(6) {
            let candidate = ancestor.join(&rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let manifest_fallback = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join(&rel);
    if manifest_fallback.is_file() {
        return Ok(manifest_fallback);
    }

    Err(ToolsError::NotFound { path: rel.display().to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_that_is_not_text_does_not_end_the_reading() {
        let kept = Mutex::default();
        keep_tail(&b"first\r\nbad \xff byte\nlast"[..], &kept);
        assert_eq!(stderr_summary(&String::from_utf8_lossy(&kept.lock().unwrap())), "first | bad \u{fffd} byte | last");
        let (tx, rx) = mpsc::channel();
        read_frames(&b"\xff\n{\"type\":\"ready\"}\n"[..], &tx);
        assert!(matches!(rx.recv().unwrap(), RunnerEvent::Frame(Ok(frame)) if frame["type"] == "ready"));
    }

    #[test]
    fn a_talkative_stderr_keeps_its_end() {
        let kept = Mutex::default();
        let lines: String = (0..20_000).map(|line| format!("line {line}\n")).collect();
        keep_tail(lines.as_bytes(), &kept);
        let kept = kept.lock().unwrap();
        assert!(kept.len() <= MAX_STDERR_BYTES && kept.ends_with(b"line 19999\n"));
    }
}
