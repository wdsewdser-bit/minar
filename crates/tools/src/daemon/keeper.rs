//! Daemon semantics stay in the brain. Only the shell process and raw byte tails live in the keeper.
use super::*;
use crate::exec::keeper::unanswered;
use harness_process::keeper::{KeeperProcesses, OutputStream, ProcessOutput};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::thread::JoinHandle;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DaemonHandoff(Vec<EntrySnapshot>);

impl DaemonHandoff {
    /// Read-only readiness check. A daemon may have finished during the gap; its
    /// process record and unread tails must still exist under the original identity.
    pub fn prepare(&self, host: &dyn KeeperProcesses) -> std::io::Result<()> {
        for e in &self.0 {
            if let Some(capture) = &e.capture {
                if Some(host.status(&capture.id)?.pid) != e.status.pid {
                    return Err(std::io::Error::other("keeper daemon PID differs from handoff"));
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
    ending: Option<Ending>,
}

/// A daemon whose root has exited. The rest of its tree and of its output gets a little time.
struct Ending {
    code: i32,
    since: Instant,
    heard: Instant,
}

impl Ending {
    /// Output that still comes prolongs the end only so far: a process that left the tree may write for ever.
    const LIMIT: Duration = Duration::from_secs(5);

    fn new(code: i32) -> Self {
        let now = Instant::now();
        Self { code, since: now, heard: now }
    }

    fn overdue(&mut self, progress: bool) -> bool {
        if progress {
            self.heard = Instant::now();
        }
        self.heard.elapsed() >= DEFAULT_CLEANUP_TIMEOUT || self.since.elapsed() >= Self::LIMIT
    }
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
        self.slots.lock().unwrap().get(id).cloned().ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_string() })
    }

    /// Moves a daemon forward and tells whether there may be more to read at once.
    fn update(&self, entry: &mut Entry) -> bool {
        let progress = match self.poll(entry) {
            Ok(progress) => progress,
            // Nothing is known about the process, and the keeper goes on buffering its output: ask again.
            Err(error) if unanswered(&error) => false,
            Err(error) => {
                entry.status.warnings.push(format!("the daemon is lost, its keeper says: {error}"));
                self.finish(entry, DaemonState::Failed, None);
                return false;
            }
        };
        let (Some(capture), Some(ending)) = (&entry.capture, &mut entry.ending) else {
            return progress;
        };
        if capture.exit.is_none() || !capture.stdout.eof || !capture.stderr.eof {
            if !ending.overdue(progress) {
                return progress;
            }
            entry.status.cleanup_incomplete = true;
            entry.status.warnings.push(
                "the daemon has ended, but something it started still holds its output; the last log lines may be missing"
                    .to_owned(),
            );
        }
        let code = ending.code;
        // Whatever the answer is, the daemon is over and its output is here.
        let _ = self.host.forget(&capture.id);
        if capture.explicit_stop {
            self.finish(entry, DaemonState::Stopped, None);
        } else {
            self.finish(entry, if code == 0 { DaemonState::Stopped } else { DaemonState::Failed }, Some(code));
        }
        false
    }

    /// Reads at most one chunk from each pipe, so stderr cannot starve behind continuous stdout.
    fn poll(&self, entry: &mut Entry) -> std::io::Result<bool> {
        let Some(capture) = &mut entry.capture else {
            return Ok(false);
        };
        if capture.exit.is_none() {
            let process = self.host.status(&capture.id)?;
            if !process.running {
                let code = process.exit_code.unwrap_or(-1);
                entry.ending.get_or_insert_with(|| Ending::new(code));
                // The root may leave children that hold a pipe. A tree that resists is stopped again at the next poll.
                if self.host.stop(&capture.id).is_ok() {
                    capture.exit = Some(code);
                }
            }
        }
        if let Some(code) = capture.exit {
            entry.ending.get_or_insert_with(|| Ending::new(code));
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
                let warning = format!("{origin:?} exceeded keeper log retention; some bytes were omitted");
                if !entry.status.warnings.contains(&warning) {
                    entry.status.warnings.push(warning);
                }
            }
            for bytes in chunk.data.chunks(4096) {
                feed_log_bytes(&mut cursor.pending, bytes, origin, &entry.ring, capture.max_line_bytes);
            }
            cursor.next = chunk.end;
            progress |= !chunk.data.is_empty();
            if chunk.eof {
                finish_log_bytes(&mut cursor.pending, origin, &entry.ring, capture.max_line_bytes);
                cursor.eof = true;
            }
        }
        Ok(progress)
    }

    /// Ends a daemon in the brain: its name is free again, and whoever waits for it is told.
    fn finish(&self, entry: &mut Entry, state: DaemonState, exit_code: Option<i32>) {
        let Some(mut capture) = entry.capture.take() else { return };
        for (origin, cursor) in [(LogStream::Stdout, &mut capture.stdout), (LogStream::Stderr, &mut capture.stderr)] {
            finish_log_bytes(&mut cursor.pending, origin, &entry.ring, capture.max_line_bytes);
        }
        entry.status.state = state;
        entry.status.exit_code = exit_code;
        entry.status.pid = None;
        entry.status.stopped_at_ms = Some(now_unix_ms());
        if capture.explicit_stop {
            self.local.emit_daemon_changed(&entry.status);
        } else {
            // The same identity crosses detach. The existing notification store is idempotent.
            self.local.complete_daemon(&entry.status, &capture.id);
        }
        entry.changed.send_replace(entry.status.clone());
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
            remote: Arc::new(Remote { host, local, slots: Mutex::new(HashMap::new()) }),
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
                    progress |= remote.update(entry);
                }
            }
            let wait = if progress { Duration::ZERO } else { Duration::from_millis(200) };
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
        let slot = self.remote.slots.lock().unwrap().entry(id.to_owned()).or_default().clone();
        let mut slot = slot.lock().unwrap();
        if let Some(entry) = slot.as_mut() {
            self.remote.update(entry);
            if entry.capture.is_some() {
                return Err(ToolsError::DaemonAlreadyRunning { id: id.to_string() });
            }
        }
        let key = crate::journal::persistent_id("notif-daemon");
        let process = self.remote.host.spawn(crate::exec::keeper::shell_process_spec(
            command,
            cmd,
            opts.shell,
            key.clone(),
            ProcessOutput::Capture,
        ))?;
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
                max_line_bytes: opts.max_line_bytes.unwrap_or(DEFAULT_DAEMON_MAX_LINE_BYTES).max(4),
                stdout: Cursor::default(),
                stderr: Cursor::default(),
                exit: None,
                explicit_stop: false,
            }),
            ending: None,
        });
        self.remote.local.emit_daemon_changed(&status);
        drop(slot);
        self.start_monitor();
        Ok(status)
    }

    pub(super) fn logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        let slot = self.remote.get(id)?;
        let mut guard = slot.lock().unwrap();
        let entry = guard.as_mut().ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        self.remote.update(entry);
        Ok(DaemonLogs::tail(&entry.status, &entry.ring, opts.lines))
    }

    pub(super) fn status(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        let slot = self.remote.get(id)?;
        let mut guard = slot.lock().unwrap();
        let entry = guard.as_mut().ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        self.remote.update(entry);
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
        let entry = guard.as_mut().ok_or_else(|| ToolsError::DaemonNotFound { id: id.to_owned() })?;
        if let Some(capture) = &mut entry.capture {
            match self.remote.host.stop(&capture.id) {
                Ok(stopped) => {
                    capture.explicit_stop = true;
                    capture.exit = Some(stopped.exit_code.unwrap_or(-1));
                }
                Err(error) => {
                    self.remote.update(entry); // finds out whether the keeper still has it
                    if entry.capture.is_some() {
                        return Err(error.into());
                    }
                }
            }
            while entry.capture.is_some() {
                if !self.remote.update(entry) {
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
                Some(EntrySnapshot { status: e.status.clone(), ring, capture: e.capture.clone() })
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
                    ring: LogRingBuffer { inner: Arc::new(Mutex::new(e.ring)) },
                    capture: e.capture,
                    ending: None,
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
