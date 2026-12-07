//! Daemon semantics stay in the brain. Only the shell process and raw byte tails live in the keeper.
use super::*;
use harness_process::keeper::{KeeperProcesses, OutputStream, ProcessOutput, SpawnProcess};
use std::sync::atomic::AtomicBool;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DaemonHandoff(Vec<EntrySnapshot>);

impl DaemonHandoff {
    /// Read-only readiness check. A daemon may have finished during the gap; its
    /// process record and unread tails must still exist under the original identity.
    pub fn prepare(&self, host: &dyn KeeperProcesses) -> std::io::Result<()> {
        for e in &self.0 {
            if let Some(capture) = &e.capture {
                if Some(host.status(&capture.id)?.pid) != e.status.pid {
                    return Err(std::io::Error::other(
                        "keeper daemon PID differs from handoff",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Cursor {
    next: u64,
    pending: Vec<u8>,
    eof: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Capture {
    // Unique per spawn, including same-named daemons in different sessions.
    id: String,
    max_line_bytes: usize,
    stdout: Cursor,
    stderr: Cursor,
    // Once the root exits, stop its remaining tree before draining both tails to EOF.
    exit: Option<i32>,
    explicit_stop: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EntrySnapshot {
    status: DaemonStatus,
    ring: RingBufferInner,
    capture: Option<Capture>,
}

struct Entry {
    status: DaemonStatus,
    changed: tokio::sync::watch::Sender<DaemonStatus>,
    ring: LogRingBuffer,
    capture: Option<Capture>,
}

type Slot = Arc<Mutex<Option<Entry>>>;

/// Only the daemon manager for this session can produce a launch handle.
#[derive(Clone)]
pub struct KeeperDaemonJobs(std::sync::Weak<Remote>);

impl KeeperDaemonJobs {
    pub(crate) fn subscribe(&self, job_id: &str) -> Option<tokio::sync::watch::Receiver<DaemonStatus>> {
        self.0.upgrade()?.slots().into_iter().find_map(|slot| {
            let slot = slot.lock().unwrap();
            let e = slot.as_ref()?;
            (e.status.job_id.as_deref() == Some(job_id)).then(|| e.changed.subscribe())
        })
    }
}

struct Remote {
    host: Arc<dyn KeeperProcesses>,
    local: Arc<DaemonManagerShared>,
    slots: Mutex<HashMap<String, Slot>>,
}

impl Remote {
    fn slots(&self) -> Vec<Slot> {
        self.slots.lock().unwrap().values().cloned().collect()
    }

    fn get(&self, id: &str) -> Result<Slot, ToolsError> {
        self.slots
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_string() })
    }

    // At most one chunk from each pipe, so stderr cannot starve behind continuous stdout.
    fn update(&self, entry: &mut Entry) -> Result<bool, ToolsError> {
        let Some(capture) = &mut entry.capture else {
            return Ok(false);
        };
        if capture.exit.is_none() {
            let process = self.host.status(&capture.id)?;
            if !process.running {
                let _ = self.host.stop(&capture.id)?; // the root may leave children holding a pipe
                capture.exit = Some(process.exit_code.unwrap_or(-1));
            }
        }
        let mut progress = false;
        for (stream, origin, cursor) in [
            (OutputStream::Stdout, LogStream::Stdout, &mut capture.stdout),
            (OutputStream::Stderr, LogStream::Stderr, &mut capture.stderr),
        ] {
            if cursor.eof {
                continue;
            }
            let chunk = self.host.read(&capture.id, stream, cursor.next)?;
            if chunk.start > cursor.next {
                // The byte ring is allowed to evict, never splice two partial lines across a gap.
                cursor.pending.clear();
                let warning =
                    format!("{origin:?} exceeded keeper log retention; some bytes were omitted");
                if !entry.status.warnings.contains(&warning) {
                    entry.status.warnings.push(warning);
                }
            }
            for bytes in chunk.data.chunks(4096) {
                feed_log_bytes(
                    &mut cursor.pending,
                    bytes,
                    origin,
                    &entry.ring,
                    capture.max_line_bytes,
                );
            }
            cursor.next = chunk.end;
            progress |= !chunk.data.is_empty();
            if chunk.eof {
                finish_log_bytes(
                    &mut cursor.pending,
                    origin,
                    &entry.ring,
                    capture.max_line_bytes,
                );
                cursor.eof = true;
            }
        }
        if let Some(code) = capture
            .exit
            .filter(|_| capture.stdout.eof && capture.stderr.eof)
        {
            self.host.forget(&capture.id)?;
            let capture = entry.capture.take().unwrap();
            entry.status.pid = None;
            entry.status.stopped_at_ms = Some(now_unix_ms());
            if capture.explicit_stop {
                entry.status.state = DaemonState::Stopped;
                self.local.emit_daemon_changed(&entry.status);
            } else {
                entry.status.state = if code == 0 {
                    DaemonState::Stopped
                } else {
                    DaemonState::Failed
                };
                entry.status.exit_code = Some(code);
                // The same identity crosses detach. The existing notification store is idempotent.
                self.local.complete_daemon(&entry.status, &capture.id);
            }
            entry.changed.send_replace(entry.status.clone());
            return Ok(false);
        }
        Ok(progress)
    }
}

pub(super) struct KeeperDaemons {
    remote: Arc<Remote>,
    monitor: Mutex<Option<(mpsc::Sender<()>, JoinHandle<()>)>>,
    detached: AtomicBool,
}

impl KeeperDaemons {
    pub(super) fn new(host: Arc<dyn KeeperProcesses>, local: Arc<DaemonManagerShared>) -> Self {
        Self {
            remote: Arc::new(Remote {
                host,
                local,
                slots: Mutex::new(HashMap::new()),
            }),
            monitor: Mutex::new(None),
            detached: AtomicBool::new(false),
        }
    }

    pub(super) fn job_source(&self) -> KeeperDaemonJobs {
        KeeperDaemonJobs(Arc::downgrade(&self.remote))
    }

    fn start_monitor(&self) {
        let mut monitor = self.monitor.lock().unwrap();
        if monitor.is_some() {
            return;
        }
        let remote = Arc::clone(&self.remote);
        let (stop, stopped) = mpsc::channel();
        let worker = std::thread::spawn(move || loop {
            let mut progress = false;
            for slot in remote.slots() {
                if let Some(entry) = slot.lock().unwrap().as_mut() {
                    progress |= remote.update(entry).unwrap_or(false);
                }
            }
            let wait = if progress {
                Duration::ZERO
            } else {
                Duration::from_millis(200)
            };
            match stopped.recv_timeout(wait) {
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                _ => return,
            }
        });
        *monitor = Some((stop, worker));
    }

    fn stop_monitor(&self) {
        if let Some((stop, worker)) = self.monitor.lock().unwrap().take() {
            let _ = stop.send(());
            let _ = worker.join();
        }
    }

    pub(super) fn on_drop(&self) -> bool {
        self.stop_monitor();
        self.detached.load(Ordering::Acquire)
    }

    pub(super) fn start(
        &self,
        id: &str,
        cmd: &str,
        opts: DaemonStartOptions,
        ring: LogRingBuffer,
    ) -> Result<DaemonStatus, ToolsError> {
        let cwd = resolve_workspace_cwd(&self.remote.local.workspace_root, opts.cwd.as_deref())?;
        let command = build_shell_command(cmd, &cwd, opts.shell)?;
        let slot = self
            .remote
            .slots
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_default()
            .clone();
        let mut slot = slot.lock().unwrap();
        if let Some(entry) = slot.as_mut() {
            self.remote.update(entry)?;
            if entry.capture.is_some() {
                return Err(ToolsError::DaemonAlreadyRunning { id: id.to_string() });
            }
        }
        let key = crate::journal::persistent_id("notif-daemon", 0);
        #[cfg(windows)]
        let raw = matches!(opts.shell, BashShell::Auto | BashShell::Cmd)
            .then(|| format!("/D /S /C \"chcp 65001 >nul & {cmd}\""));
        #[cfg(not(windows))]
        let raw = None;
        let process = self.remote.host.spawn(SpawnProcess {
            id: key.clone(),
            program: PathBuf::from(command.get_program()),
            // std::process::Command::get_args does not preserve raw Windows command-line quoting.
            args: if raw.is_some() {
                vec![]
            } else {
                command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect()
            },
            cwd: Some(cwd),
            windows_raw_arg: raw,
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
            output: ProcessOutput::Capture,
        })?;
        let status = DaemonStatus {
            job_id: Some(key.clone()),
            daemon_id: DaemonId::new(id),
            cmd: cmd.to_owned(),
            state: DaemonState::Running,
            pid: Some(process.pid),
            port: opts.port,
            exit_code: None,
            cleanup_incomplete: false,
            warnings: vec![],
            started_at_ms: now_unix_ms(),
            stopped_at_ms: None,
        };
        *slot = Some(Entry {
            changed: tokio::sync::watch::channel(status.clone()).0,
            status: status.clone(),
            ring,
            capture: Some(Capture {
                id: key,
                max_line_bytes: opts
                    .max_line_bytes
                    .unwrap_or(DEFAULT_DAEMON_MAX_LINE_BYTES)
                    .max(4),
                stdout: Cursor::default(),
                stderr: Cursor::default(),
                exit: None,
                explicit_stop: false,
            }),
        });
        self.remote.local.emit_daemon_changed(&status);
        drop(slot);
        self.start_monitor();
        Ok(status)
    }

    pub(super) fn logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        let slot = self.remote.get(id)?;
        let mut guard = slot.lock().unwrap();
        let entry = guard
            .as_mut()
            .ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        self.remote.update(entry)?;
        let (lines, total_lines, dropped_lines, truncated) = entry.ring.tail(opts.lines);
        Ok(DaemonLogs {
            daemon_id: entry.status.daemon_id.clone(),
            state: entry.status.state,
            pid: entry.status.pid,
            text: lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            lines,
            total_lines,
            dropped_lines,
            truncated,
        })
    }

    pub(super) fn status(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        let slot = self.remote.get(id)?;
        let mut guard = slot.lock().unwrap();
        let entry = guard
            .as_mut()
            .ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        self.remote.update(entry)?;
        Ok(entry.status.clone())
    }

    pub(super) fn list(&self) -> Vec<DaemonStatus> {
        let mut list: Vec<_> = self
            .remote
            .slots()
            .into_iter()
            .filter_map(|slot| slot.lock().unwrap().as_ref().map(|e| e.status.clone()))
            .collect();
        list.sort_by_key(|s| s.started_at_ms);
        list
    }

    pub(super) fn stop(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        let slot = self.remote.get(id)?;
        let mut guard = slot.lock().unwrap();
        let entry = guard
            .as_mut()
            .ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        if let Some(cap) = &mut entry.capture {
            let stopped = self.remote.host.stop(&cap.id)?;
            cap.explicit_stop = true;
            cap.exit = Some(stopped.exit_code.unwrap_or(-1));
            let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
            while entry.capture.is_some() {
                let progress = self.remote.update(entry)?;
                if entry.capture.is_none() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "daemon stopped; draining final keeper output",
                    )
                    .into());
                }
                if !progress {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        Ok(entry.status.clone())
    }

    pub(super) fn stop_all(&self) {
        if self.detached.load(Ordering::Acquire) {
            return;
        }
        for s in self.list() {
            if s.state == DaemonState::Running {
                let _ = self.stop(s.daemon_id.as_str());
            }
        }
    }

    pub(super) fn detach(&self) -> Result<DaemonHandoff, ToolsError> {
        self.stop_monitor(); // no completion writer or raw cursor can advance after this joins
        self.detached.store(true, Ordering::Release);
        let items = self
            .remote
            .slots()
            .into_iter()
            .filter_map(|slot| {
                let slot = slot.lock().unwrap();
                let e = slot.as_ref()?;
                let ring = e.ring.inner.lock().unwrap().clone();
                Some(EntrySnapshot {
                    status: e.status.clone(),
                    ring,
                    capture: e.capture.clone(),
                })
            })
            .collect();
        Ok(DaemonHandoff(items))
    }

    pub(super) fn attach(&self, snapshot: DaemonHandoff) -> Result<(), ToolsError> {
        let mut slots = self.remote.slots.lock().unwrap();
        slots.clear();
        let mut active = false;
        for e in snapshot.0 {
            active |= e.capture.is_some();
            slots.insert(
                e.status.daemon_id.to_string(),
                Arc::new(Mutex::new(Some(Entry {
                    changed: tokio::sync::watch::channel(e.status.clone()).0,
                    status: e.status,
                    ring: LogRingBuffer {
                        inner: Arc::new(Mutex::new(e.ring)),
                    },
                    capture: e.capture,
                }))),
            );
        }
        drop(slots);
        self.detached.store(false, Ordering::Release);
        if active {
            self.start_monitor();
        }
        Ok(())
    }
}
