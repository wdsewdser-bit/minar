//! The processes of one daemon: starting them, noticing their end, and ending them.

use super::*;
use crate::process_guard::{kill_child_bounded, terminate_tree};
use crate::process_tree::{
    join_until, spawn_reaper_thread, spawn_tree_with_hooks, JobObject, PipeThread, SpawnTreeOutcome,
};
#[cfg(windows)]
use crate::process_tree::{wait_process_or_stop_event, WinEvent};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;

pub(super) struct DaemonRuntime {
    pub(super) child: Child,
    job: Option<Arc<JobObject>>,
    cleanup_timeout: Duration,
    readers: Vec<PipeThread>,
    pub(super) watch: Option<ExitWatch>,
}

/// What ending the processes of a daemon has left behind.
pub(super) struct TeardownReport {
    pub(super) deadline_overrun: bool,
    /// Without a job, descendants that have detached themselves are not found.
    pub(super) untracked: bool,
}

impl DaemonRuntime {
    /// Starts the command; the warnings go into the status of the daemon.
    pub(super) fn spawn(
        mut command: Command,
        opts: &DaemonStartOptions,
        ring: &LogRingBuffer,
    ) -> Result<(Self, Vec<String>), ToolsError> {
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let (mut child, job, warnings) = match spawn_tree_with_hooks(&mut command, &opts.hooks)? {
            SpawnTreeOutcome::InJob { child, job } => (child, Some(job), Vec::new()),
            SpawnTreeOutcome::DegradedToolHelp { child, warning } => (child, None, vec![warning]),
        };
        let max_line_bytes = opts.max_line_bytes.unwrap_or(DEFAULT_DAEMON_MAX_LINE_BYTES).max(4);
        let copy = |stream: LogStream| {
            let ring = ring.clone();
            move |pipe: &mut dyn std::io::Read| copy_to_ring(pipe, stream, &ring, max_line_bytes)
        };
        let stdout = child.stdout.take().map(|pipe| PipeThread::spawn(pipe, false, copy(LogStream::Stdout)));
        let stderr = child.stderr.take().map(|pipe| PipeThread::spawn(pipe, false, copy(LogStream::Stderr)));
        let runtime = Self {
            child,
            job,
            cleanup_timeout: opts.cleanup_timeout.unwrap_or(DEFAULT_CLEANUP_TIMEOUT),
            readers: stdout.into_iter().chain(stderr).collect(),
            watch: None,
        };
        Ok((runtime, warnings))
    }

    /// Ends the processes within the time for cleaning up. Never call it with the registry locked.
    pub(super) fn teardown(mut self, exit_code: u32) -> TeardownReport {
        let deadline = Instant::now() + self.cleanup_timeout;
        let untracked = self.job.is_none();
        if let Some(watch) = self.watch.take() {
            watch.stop(deadline.min(Instant::now() + Duration::from_millis(250)));
        }
        let root_pid = self.child.id();
        let mut in_time = terminate_tree(self.job.as_deref(), root_pid, exit_code, deadline);
        if !kill_child_bounded(&mut self.child, deadline) {
            in_time = false;
            spawn_reaper_thread(Some(self.child), self.job.take(), root_pid);
        }
        for reader in &self.readers {
            in_time &= reader.has_ended_by(deadline) || reader.stop();
        }
        TeardownReport { deadline_overrun: !in_time, untracked }
    }
}

/// The thread that waits for a daemon to end by itself.
pub(super) struct ExitWatch {
    thread: JoinHandle<()>,
    begin: mpsc::SyncSender<()>,
    #[cfg(windows)]
    stop: Arc<WinEvent>,
}

impl ExitWatch {
    /// It waits for `begin` first: the end of a daemon must not be reported before its start.
    #[cfg(windows)]
    pub(super) fn new(
        shared: &Arc<DaemonManagerShared>,
        id: &str,
        generation: u64,
        child: &Child,
    ) -> std::io::Result<Self> {
        use std::os::windows::io::AsHandle;
        let process = child.as_handle().try_clone_to_owned()?;
        let stop = Arc::new(WinEvent::new_manual_reset()?);
        let (shared, name, stopped) = (Arc::clone(shared), id.to_owned(), Arc::clone(&stop));
        let (begin, ready) = mpsc::sync_channel::<()>(1);
        let thread = std::thread::Builder::new().name(format!("daemon-watch-{id}")).spawn(move || {
            if ready.recv().is_err() {
                return;
            }
            if let Some(exit_code) = wait_process_or_stop_event(&process, &stopped) {
                on_daemon_process_exited(&shared, &name, generation, exit_code);
            }
        })?;
        Ok(Self { thread, begin, stop })
    }

    #[cfg(not(windows))]
    pub(super) fn new(
        shared: &Arc<DaemonManagerShared>,
        id: &str,
        generation: u64,
        _child: &Child,
    ) -> std::io::Result<Self> {
        let (shared, name) = (Arc::clone(shared), id.to_owned());
        let (begin, ready) = mpsc::sync_channel::<()>(1);
        let thread = std::thread::Builder::new().name(format!("daemon-watch-{id}")).spawn(move || {
            if ready.recv().is_err() {
                return;
            }
            loop {
                // A stop takes the runtime out of the registry before it waits for this thread.
                let exit = match shared.registry().get_mut(&name).filter(|entry| entry.generation == generation) {
                    Some(ManagedDaemon { runtime: Some(runtime), .. }) => runtime.child.try_wait(),
                    _ => return,
                };
                match exit {
                    Ok(None) => std::thread::sleep(Duration::from_millis(40)),
                    Ok(Some(status)) => {
                        return on_daemon_process_exited(&shared, &name, generation, status.code().unwrap_or(-1));
                    }
                    Err(_) => return,
                }
            }
        })?;
        Ok(Self { thread, begin })
    }

    /// To be told once the start has been reported.
    pub(super) fn begin(&self) -> mpsc::SyncSender<()> {
        self.begin.clone()
    }

    fn stop(self, deadline: Instant) {
        #[cfg(windows)]
        self.stop.signal();
        drop(self.begin);
        let _ = join_until(self.thread, deadline);
    }
}

/// A daemon has ended by itself: ends what it has left behind, then tells the session.
fn on_daemon_process_exited(shared: &DaemonManagerShared, id: &str, generation: u64, exit_code: i32) {
    let runtime = match shared.registry().get_mut(id).filter(|entry| entry.generation == generation) {
        Some(entry) => entry.runtime.take(),
        None => None,
    };
    // Without a runtime somebody else is stopping it already.
    let Some(mut runtime) = runtime else { return };
    // This is the thread of the watch: it must not wait for itself.
    runtime.watch = None;
    let teardown = runtime.teardown(exit_code as u32);

    let ended = shared.registry().get_mut(id).filter(|entry| entry.generation == generation).map(|entry| {
        entry.finish(Some(exit_code), teardown);
        (entry.status.clone(), entry.notification_id.clone())
    });
    if let Some((status, notification_id)) = ended {
        shared.complete_daemon(&status, &notification_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_whose_end_was_not_noticed_does_not_keep_its_name() {
        let work = tempfile::tempdir().unwrap();
        let daemons = DaemonManager::new(work.path(), None);
        let command = if cfg!(windows) { "ping -n 60 127.0.0.1" } else { "sleep 60" };
        daemons.start("web", command, DaemonStartOptions::default()).unwrap();
        {
            let mut registry = daemons.shared.registry();
            let entry = registry.get_mut("web").unwrap();
            // The watch reports only the launch that it belongs to.
            entry.generation = 0;
            let child = &mut entry.runtime.as_mut().unwrap().child;
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let nowhere = DaemonStartOptions { cwd: Some("missing".to_owned()), ..Default::default() };
        daemons.start("web", command, nowhere).unwrap_err();
        assert_eq!(daemons.status("web").unwrap().state, DaemonState::Failed);
        daemons.start("web", command, DaemonStartOptions::default()).unwrap();
    }
}
