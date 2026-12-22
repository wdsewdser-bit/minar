//! Bash state stays with the brain; the keeper owns the process tree and byte tails.
use super::*;
use crate::windows_process::{decode_raw_output, ProcessTreeOutcome};
use harness_process::keeper::{KeeperProcesses, OutputStream, ProcessOutput, SpawnProcess};
use std::io;
use std::sync::{Arc, Mutex};

pub(crate) type BashSlot = Arc<Mutex<Slot>>;

/// How long a process outlives a keeper that does not answer. The keeper runs it, enforces its
/// deadline and buffers its output meanwhile, so asking again loses nothing.
const KEEPER_SILENCE: Duration = Duration::from_secs(60);

/// Since when the keeper has left polls unanswered.
#[derive(Clone, Default)]
pub struct Silence(Option<std::time::Instant>);

impl Silence {
    /// Whether to put up with this result and poll again.
    pub fn forgives<T>(&mut self, result: &io::Result<T>) -> bool {
        let lost = result.as_ref().is_err_and(unanswered);
        if lost && self.0.get_or_insert_with(std::time::Instant::now).elapsed() < KEEPER_SILENCE {
            return true;
        }
        self.0 = None;
        false
    }
}

/// Whether a request or its answer got lost on the way, unlike one the keeper refused.
fn unanswered(err: &io::Error) -> bool {
    match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => false, // the keeper is gone
        io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof => true,
        _ => err.raw_os_error().is_some(),
    }
}

pub(crate) struct Slot {
    bash: Option<KeeperBash>,
    paused: bool,
}

impl Slot {
    pub(crate) fn active(&self) -> bool {
        self.bash.is_some()
    }

    pub(crate) fn pause(&mut self) -> Option<KeeperBash> {
        let bash = self.bash.as_ref()?.clone();
        self.paused = true;
        Some(bash)
    }

    pub(crate) fn resume(&mut self) {
        self.paused = false;
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperBash {
    id: JobId,
    pid: u32,
    started_ms: i64,
    max_capture_bytes: usize,
    cleanup_ms: u64,
    compress: bool,
    compress_config: BashCompressConfig,
    stdout: Capture,
    stderr: Capture,
    // A keeper with a registered group leaves descendants running on normal exit.
    #[serde(default)]
    retain_background: bool,
    exit: Option<Exit>,
    #[serde(skip)]
    silence: Silence,
    /// The keeper was asked to let go. It may have, even if its answer got lost: nothing more to read.
    #[serde(default)]
    released: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Exit {
    code: Option<i32>,
    status: ExecStatus,
    at_ms: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Capture {
    offset: u64,
    #[serde(with = "bytes")]
    data: Vec<u8>,
    eof: bool,
    truncated: bool,
}

impl Capture {
    fn decoded(&self) -> crate::windows_process::DecodedOutput {
        if !self.truncated { return decode_raw_output(&self.data); }
        let mut capture = crate::output_limit::Capture::default();
        let cap = self.data.len().saturating_sub(1);
        capture.push(&self.data, cap);
        decode_raw_output(&capture.finish(cap).0)
    }
}

mod bytes {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(data))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(serde::de::Error::custom)
    }
}

impl KeeperBash {
    pub fn prepare(&self, host: &dyn KeeperProcesses) -> io::Result<()> {
        if host.status(self.id.as_str())?.pid != self.pid {
            return Err(io::Error::other("keeper bash PID differs from handoff"));
        }
        Ok(())
    }

    pub(crate) fn slot(self) -> BashSlot {
        Arc::new(Mutex::new(Slot {
            bash: Some(self),
            paused: false,
        }))
    }

    pub fn poll(
        &mut self,
        host: &dyn KeeperProcesses,
        cancel: &crate::CancelToken,
    ) -> io::Result<(bool, Option<ProcessTreeOutcome>)> {
        let result = self.poll_once(host, cancel);
        if !cancel.is_cancelled() && self.silence.forgives(&result) {
            return Ok((false, None));
        }
        result
    }

    fn poll_once(
        &mut self,
        host: &dyn KeeperProcesses,
        cancel: &crate::CancelToken,
    ) -> io::Result<(bool, Option<ProcessTreeOutcome>)> {
        let id = self.id.as_str();
        if self.exit.is_none() {
            let process = host.status(id)?;
            if !process.running || cancel.is_cancelled() {
                let stopped = if self.retain_background && !process.running && !process.timed_out && !cancel.is_cancelled() { process.clone() } else { host.stop(id)? };
                self.exit = Some(Exit {
                    code: stopped.exit_code,
                    status: if stopped.timed_out {
                        ExecStatus::TimedOut
                    } else if cancel.is_cancelled() {
                        ExecStatus::Cancelled
                    } else if stopped.exit_code == Some(0) {
                        ExecStatus::Succeeded
                    } else {
                        ExecStatus::Failed
                    },
                    at_ms: crate::jobs::now_unix_ms(),
                });
            }
        }

        let mut progress = false;
        for (stream, capture) in [
            (OutputStream::Stdout, &mut self.stdout),
            (OutputStream::Stderr, &mut self.stderr),
        ] {
            if capture.eof || self.released {
                continue;
            }
            let chunk = host.read(id, stream, capture.offset)?;
            let cap = self.max_capture_bytes;
            capture.truncated |= chunk.start > capture.offset || capture.data.len() + chunk.data.len() > cap;
            capture.data.extend_from_slice(&chunk.data);
            if capture.data.len() > cap {
                let head = cap * 7 / 10;
                capture.data.drain(head..capture.data.len() - (cap - head));
            }
            if let Some(tail) = &cancel.job_output {
                tail.push(&chunk.data);
            }
            capture.offset = chunk.end;
            capture.eof = chunk.eof;
            progress |= !chunk.data.is_empty();
        }

        let Some(mut exit) = self.exit else {
            return Ok((progress, None));
        };
        if self.retain_background && cancel.is_cancelled() && matches!(exit.status, ExecStatus::Succeeded | ExecStatus::Failed) {
            host.stop(id)?;
            exit.status = ExecStatus::Cancelled;
            self.exit = Some(exit);
        }
        let drained = self.stdout.eof && self.stderr.eof;
        let now = crate::jobs::now_unix_ms();
        let keeping = self.retain_background && matches!(exit.status, ExecStatus::Succeeded | ExecStatus::Failed);
        let wait_ms = if keeping { self.cleanup_ms.min(150) } else { self.cleanup_ms };
        if !drained && ((!keeping && progress) || now.saturating_sub(exit.at_ms) < wait_ms as i64) {
            return Ok((progress, None));
        }
        let mut warnings = vec![];
        if !drained {
            warnings.push("keeper output drain did not finish before cleanup deadline".into());
        }
        self.released = true;
        match host.forget(id) {
            // The command itself is over and its output is here; only what it left behind is lost.
            Err(err) if self.retain_background && !unanswered(&err) => {
                warnings.push(format!("background group could not be retained: {err}"));
            }
            released => released?,
        }
        Ok((
            false,
            Some(ProcessTreeOutcome {
                status: match exit.status {
                    ExecStatus::Succeeded | ExecStatus::Failed => ProcessTreeStatus::Completed,
                    ExecStatus::Cancelled => ProcessTreeStatus::Cancelled,
                    ExecStatus::TimedOut => ProcessTreeStatus::TimedOut,
                },
                exit_code: match exit.status {
                    ExecStatus::Succeeded | ExecStatus::Failed => exit.code,
                    ExecStatus::Cancelled | ExecStatus::TimedOut => None,
                },
                exit_status: None,
                stdout: self.stdout.decoded(),
                stderr: self.stderr.decoded(),
                stdout_truncated: self.stdout.truncated,
                stderr_truncated: self.stderr.truncated,
                cleanup_incomplete: !drained,
                warnings,
                duration_ms: now.saturating_sub(self.started_ms).max(0) as u64,
                root_pid: self.pid,
            }),
        ))
    }
}

pub(super) fn capture(
    command: Command,
    cmd: &str,
    id: &JobId,
    opts: &BashOptions,
    features: &HarnessFeatures,
    jobs: &JobRegistry,
    host: &dyn KeeperProcesses,
    cancel: &crate::CancelToken,
    timeout: Duration,
) -> Result<ProcessTreeOutcome, ToolsError> {
    let bash = start(
        command,
        cmd,
        id.clone(),
        opts,
        features,
        host,
        cancel,
        timeout,
        jobs.background_owner(),
    )?;
    let pid = bash.pid;
    let slot = bash.slot();
    jobs.track_keeper_bash(id, pid, slot.clone());
    // Mark RunningUntil only after `slot` is tracked so hot_update promotion never races startup.
    let _execution = cancel.start_job_execution(std::time::Instant::now() + timeout);
    collect(host, &slot, cancel).map(|(outcome, _)| outcome)
}

fn start(
    command: Command,
    cmd: &str,
    id: JobId,
    opts: &BashOptions,
    features: &HarnessFeatures,
    host: &dyn KeeperProcesses,
    cancel: &crate::CancelToken,
    timeout: Duration,
    background: Option<crate::BackgroundOwner>,
) -> Result<KeeperBash, ToolsError> {
    if cancel.is_cancelled() {
        return Err(ToolsError::Cancelled("bash cancelled before spawn".into()));
    }
    let retain_background = background.is_some();
    let spec = shell_process_spec(
        command,
        cmd,
        opts.shell,
        id.to_string(),
        ProcessOutput::Job {
            timeout_ms: timeout.as_millis() as u64,
            background: background.map(|owner| harness_process::keeper::ShellBackground { root: owner.root, session: owner.session }),
        },
    );
    let started_ms = crate::jobs::now_unix_ms();
    let process = host.spawn(spec)?;
    Ok(KeeperBash {
        id,
        pid: process.pid,
        started_ms,
        max_capture_bytes: opts.max_capture_bytes.unwrap_or(DEFAULT_MAX_CAPTURE_BYTES),
        cleanup_ms: opts
            .cleanup_timeout
            .unwrap_or(DEFAULT_CLEANUP_TIMEOUT)
            .as_millis() as u64,
        compress: opts
            .compress_override
            .unwrap_or(features.enable_bash_compress),
        compress_config: opts.compress_config.clone().unwrap_or_default(),
        stdout: Capture::default(),
        stderr: Capture::default(),
        retain_background,
        exit: None,
        silence: Silence::default(),
        released: false,
    })
}

impl KeeperBash {
    pub fn start_nested(
        root: &Path,
        cmd: &str,
        id: JobId,
        opts: &BashOptions,
        features: &HarnessFeatures,
        host: &dyn KeeperProcesses,
        cancel: &crate::CancelToken,
        background: Option<crate::BackgroundOwner>,
    ) -> Result<Self, ToolsError> {
        if opts.timeout_ms == Some(0) {
            return Err(ToolsError::InvalidArgument(
                "timeout_ms must be >= 1".into(),
            ));
        }
        let cwd = resolve_workspace_cwd(root, opts.cwd.as_deref())?;
        let command = shell_command(cmd, &cwd, opts.shell, opts.pipefail)?;
        let timeout = opts
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_BASH_TIMEOUT);
        start(command, cmd, id, opts, features, host, cancel, timeout, background)
    }

    pub fn stop(&self, host: &dyn KeeperProcesses) {
        if host.stop(self.id.as_str()).is_ok() {
            let _ = host.forget(self.id.as_str());
        }
    }

    pub fn render(
        self,
        outcome: ProcessTreeOutcome,
        jobs: &JobRegistry,
        store: &Store,
    ) -> BashResult {
        let opts = BashOptions {
            max_capture_bytes: Some(self.max_capture_bytes),
            compress_override: Some(self.compress),
            compress_config: Some(self.compress_config),
            ..Default::default()
        };
        super::render_bash(
            outcome,
            opts,
            &HarnessFeatures::default(),
            jobs,
            Some(store),
            self.id,
            false,
        )
    }
}

fn collect(
    host: &dyn KeeperProcesses,
    slot: &BashSlot,
    cancel: &crate::CancelToken,
) -> Result<(ProcessTreeOutcome, KeeperBash), ToolsError> {
    let mut backoff_ms = 5u64;
    loop {
        let (paused, progress) = {
            let mut slot = slot.lock().unwrap();
            if slot.paused {
                (true, false)
            } else {
                let bash = slot.bash.as_mut().expect("one reader for keeper bash");
                match bash.poll(host, cancel) {
                    Ok((_, Some(outcome))) => return Ok((outcome, slot.bash.take().unwrap())),
                    Ok((progress, None)) => (false, progress),
                    Err(err) => {
                        if host.stop(bash.id.as_str()).is_ok() {
                            let _ = host.forget(bash.id.as_str());
                        }
                        slot.bash.take();
                        return Err(err.into());
                    }
                }
            }
        };
        if paused {
            std::thread::sleep(Duration::from_millis(50));
            backoff_ms = 5;
        } else if progress {
            backoff_ms = 5;
        } else {
            let _ = cancel.wait_timeout(Duration::from_millis(backoff_ms));
            backoff_ms = (backoff_ms * 2).min(100);
        }
    }
}

pub(crate) fn collect_adopted(
    host: &dyn KeeperProcesses,
    slot: &BashSlot,
    cancel: &crate::CancelToken,
    jobs: &JobRegistry,
    store: &Store,
) -> Result<BashResult, ToolsError> {
    let (outcome, bash) = collect(host, slot, cancel)?;
    Ok(bash.render(outcome, jobs, store))
}

/// Preserve Windows raw quoting; Command::get_args includes but does not identify raw arguments.
pub(crate) fn shell_process_spec(
    command: Command,
    cmd: &str,
    shell: BashShell,
    id: String,
    output: ProcessOutput,
) -> SpawnProcess {
    #[cfg(windows)]
    let raw = matches!(shell, BashShell::Auto | BashShell::Cmd).then(|| super::cmd_raw_arg(cmd));
    #[cfg(not(windows))]
    let raw = {
        let _ = (cmd, shell);
        None
    };
    SpawnProcess {
        id,
        program: PathBuf::from(command.get_program()),
        args: if raw.is_some() {
            vec![]
        } else {
            command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        },
        windows_raw_arg: raw,
        cwd: command.get_current_dir().map(Path::to_owned),
        env: command
            .get_envs()
            .filter_map(|(key, value)| {
                value.map(|v| {
                    (
                        key.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect(),
        output,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_process::keeper::{OutputChunk, ProcessStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Keeper {
        turn: AtomicUsize,
        forgotten: AtomicUsize,
    }

    impl KeeperProcesses for Keeper {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            panic!("reattachment must not spawn")
        }
        fn status(&self, id: &str) -> io::Result<ProcessStatus> {
            assert_eq!(id, "job-exec-original");
            let exited = self.turn.load(Ordering::Acquire) != 0;
            Ok(ProcessStatus {
                pid: 42,
                running: !exited,
                exit_code: exited.then_some(0),
                timed_out: false,
                endpoint: None,
            })
        }
        fn read(&self, _: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
            let eof = self.turn.load(Ordering::Acquire) != 0;
            let data = match (eof, stream) {
                // Split UTF-8 across brains as well as across chunks.
                (false, OutputStream::Stdout) => &b"before \xe6"[..],
                (true, OutputStream::Stdout) => &b"\xb1\x89 after\n"[..],
                (false, OutputStream::Stderr) => &b"old err\n"[..],
                (true, OutputStream::Stderr) => &b"new err\n"[..],
            };
            assert_eq!(offset, if eof { 8 } else { 0 });
            Ok(OutputChunk {
                start: offset,
                end: offset + data.len() as u64,
                data: data.into(),
                eof,
            })
        }
        fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
            let status = self.status(id)?;
            assert!(!status.running);
            Ok(status)
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            self.forgotten.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    /// A finished command behind a keeper whose first answers fail in transit.
    struct Unsteady {
        failures: AtomicUsize,
        failure: fn() -> io::Error,
        forget: Option<&'static str>,
        stopped: AtomicUsize,
    }

    impl KeeperProcesses for Unsteady {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            panic!("reattachment must not spawn")
        }
        fn status(&self, _: &str) -> io::Result<ProcessStatus> {
            if self
                .failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err((self.failure)());
            }
            Ok(ProcessStatus {
                pid: 42,
                running: false,
                exit_code: Some(7),
                timed_out: false,
                endpoint: None,
            })
        }
        fn read(&self, _: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
            let data = if matches!(stream, OutputStream::Stdout) {
                &b"kept\n"[offset as usize..]
            } else {
                b""
            };
            Ok(OutputChunk {
                start: offset,
                end: offset + data.len() as u64,
                data: data.into(),
                eof: true,
            })
        }
        fn stop(&self, _: &str) -> io::Result<ProcessStatus> {
            self.stopped.fetch_add(1, Ordering::AcqRel);
            Ok(ProcessStatus {
                pid: 42,
                running: false,
                exit_code: Some(7),
                timed_out: false,
                endpoint: None,
            })
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            self.forget
                .map_or(Ok(()), |reason| Err(io::Error::other(reason)))
        }
    }

    /// A command that is over while something it left behind holds its output open. The keeper lets
    /// go of it when asked, but the answer gets lost.
    #[derive(Default)]
    struct LostRelease(std::sync::atomic::AtomicBool);

    impl KeeperProcesses for LostRelease {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            panic!("reattachment must not spawn")
        }
        fn status(&self, _: &str) -> io::Result<ProcessStatus> {
            Ok(ProcessStatus {
                pid: 42,
                running: false,
                exit_code: Some(0),
                timed_out: false,
                endpoint: None,
            })
        }
        fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
            if self.0.load(Ordering::Acquire) {
                return Err(io::Error::other("unknown keeper process"));
            }
            let kept: &[u8] = match stream {
                OutputStream::Stdout => b"kept\n",
                OutputStream::Stderr => b"",
            };
            assert_eq!(id, "job-exec-unsteady");
            Ok(OutputChunk {
                start: offset,
                end: kept.len() as u64,
                data: kept[offset as usize..].into(),
                eof: false,
            })
        }
        fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
            self.status(id)
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            if self.0.swap(true, Ordering::AcqRel) {
                Ok(())
            } else {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
    }

    #[test]
    fn a_lost_answer_to_the_release_keeps_the_command_result() {
        let host = LostRelease::default();
        let (outcome, _) =
            collect(&host, &running_bash().slot(), &crate::CancelToken::new()).unwrap();
        assert_eq!(
            (outcome.exit_code, outcome.stdout.text.as_str()),
            (Some(0), "kept\n")
        );
        assert!(outcome.cleanup_incomplete);
    }

    fn running_bash() -> KeeperBash {
        KeeperBash {
            id: JobId::new("job-exec-unsteady"),
            pid: 42,
            started_ms: crate::jobs::now_unix_ms(),
            max_capture_bytes: 1024,
            cleanup_ms: 2000,
            compress: false,
            compress_config: Default::default(),
            stdout: Capture::default(),
            stderr: Capture::default(),
            retain_background: true,
            exit: None,
            silence: Silence::default(),
            released: false,
        }
    }

    #[test]
    fn an_unanswered_poll_does_not_end_the_command() {
        let host = Unsteady {
            failures: 3.into(),
            failure: || io::Error::from_raw_os_error(231), // all pipe instances are busy
            forget: None,
            stopped: 0.into(),
        };
        let (outcome, _) =
            collect(&host, &running_bash().slot(), &crate::CancelToken::new()).unwrap();
        assert_eq!(
            (outcome.exit_code, outcome.stdout.text.as_str()),
            (Some(7), "kept\n")
        );
        assert_eq!(host.stopped.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_keeper_that_refuses_a_poll_still_ends_it_at_once() {
        let host = Unsteady {
            failures: 1.into(),
            failure: || io::Error::other("unknown keeper process"),
            forget: None,
            stopped: 0.into(),
        };
        let err = collect(&host, &running_bash().slot(), &crate::CancelToken::new())
            .err()
            .unwrap();
        assert!(err.to_string().contains("unknown keeper process"), "{err}");
    }

    #[test]
    fn a_background_group_the_keeper_cannot_register_keeps_the_command_result() {
        let host = Unsteady {
            failures: 0.into(),
            failure: || unreachable!(),
            forget: Some("retained background group limit reached (64)"),
            stopped: 0.into(),
        };
        let (outcome, _) =
            collect(&host, &running_bash().slot(), &crate::CancelToken::new()).unwrap();
        assert_eq!(
            (outcome.exit_code, outcome.stdout.text.as_str()),
            (Some(7), "kept\n")
        );
        assert_eq!(outcome.warnings, ["background group could not be retained: retained background group limit reached (64)"]);
    }

    #[test]
    fn keeper_bash_exit_in_gap_resumes_both_byte_cursors() {
        let host = Keeper {
            turn: 0.into(),
            forgotten: 0.into(),
        };
        let cancel = crate::CancelToken::new();
        let mut old = KeeperBash {
            id: JobId::new("job-exec-original"),
            pid: 42,
            started_ms: crate::jobs::now_unix_ms(),
            max_capture_bytes: 1024,
            cleanup_ms: 2000,
            compress: false,
            compress_config: Default::default(),
            stdout: Capture::default(),
            stderr: Capture::default(),
            retain_background: false,
            exit: None,
            silence: Silence::default(),
            released: false,
        };
        assert!(old.poll(&host, &cancel).unwrap().1.is_none());
        let slot = old.slot();
        let handoff = slot.lock().unwrap().pause().unwrap();
        let wire = serde_json::to_vec(&handoff).unwrap();
        host.turn.store(1, Ordering::Release); // Exits before the next reader has attached.
        let new: KeeperBash = serde_json::from_slice(&wire).unwrap();
        new.prepare(&host).unwrap();
        assert_eq!(host.forgotten.load(Ordering::Acquire), 0);
        let (outcome, _) = collect(&host, &new.slot(), &cancel).unwrap();
        assert_eq!(outcome.root_pid, 42);
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stdout.text, "before 汉 after\n");
        assert_eq!(outcome.stderr.text, "old err\nnew err\n");
        assert_eq!(host.forgotten.load(Ordering::Acquire), 1);
    }
}
