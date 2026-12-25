//! A child process with everything it started.

use super::tail::{drain, Tail};
use harness_process::keeper::{ProcessStatus, ShellBackground};
use harness_tools::JobObject;
use std::{
    io,
    process::{Child, ChildStdin, Command, ExitStatus},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// How long a killed process may take to end. One that hangs in the kernel must not hold up the keeper.
const END_LIMIT: Duration = Duration::from_secs(5);

pub(super) struct Tree {
    child: Child,
    #[cfg(windows)]
    pub(super) job: JobObject,
    /// Ends the group when it goes, and goes before the process is reaped: from then on the id of the group is free
    /// for strangers.
    #[cfg(unix)]
    pub(super) job: Option<JobObject>,
    pub(super) stdin: Option<Arc<Mutex<ChildStdin>>>,
    pub(super) reliable_stdout: bool,
    pub(super) stdout: Option<Tail>,
    pub(super) stderr: Option<Tail>,
    pub(super) endpoint: Option<String>,
    stopped: bool,
    pub(super) timed_out: bool,
    background: Option<ShellBackground>,
    #[cfg(windows)]
    browser: bool,
}

/// What a shell left running can be found again on these systems. Elsewhere it ends with the shell.
const KEEPS_BACKGROUND: bool = cfg!(any(windows, target_os = "linux"));

impl Tree {
    pub(super) fn spawn(
        cmd: &mut Command,
        #[cfg_attr(not(windows), allow(unused_variables))] browser: bool,
        reliable_stdout: bool,
        background: Option<ShellBackground>,
    ) -> io::Result<Self> {
        let background = background.filter(|_| KEEPS_BACKGROUND);
        #[cfg(any(windows, target_os = "linux"))]
        let job = if background.is_some() { JobObject::retention_candidate()? } else { JobObject::new()? };
        #[cfg(not(any(windows, target_os = "linux")))]
        let job = JobObject::new()?;
        let mut child = harness_tools::spawn_in_job(cmd, &job)?;
        let stdin = child.stdin.take().map(|pipe| Arc::new(Mutex::new(pipe)));
        #[allow(unused_mut)]
        let stdout = child.stdout.take().map(|mut p| {
            #[cfg(any(windows, target_os = "linux"))]
            if background.is_some() {
                return super::tail::drain_background(move |buf| {
                    harness_tools::windows_process::read_available(&mut p, buf)
                });
            }
            drain(p, reliable_stdout)
        });
        #[allow(unused_mut)]
        let stderr = child.stderr.take().map(|mut p| {
            #[cfg(any(windows, target_os = "linux"))]
            if background.is_some() {
                return super::tail::drain_background(move |buf| {
                    harness_tools::windows_process::read_available(&mut p, buf)
                });
            }
            drain(p, false)
        });
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
            #[cfg(unix)]
            job: Some(job),
            stdin,
            reliable_stdout,
            stdout,
            stderr,
            endpoint: None,
            stopped: false,
            timed_out: false,
            background,
            #[cfg(windows)]
            browser,
        })
    }

    pub(super) fn status(&mut self) -> io::Result<ProcessStatus> {
        let exit = self.exit()?;
        // Chromium's launcher can exit while the browser is still in its job.
        #[cfg(windows)]
        let running = if self.browser { self.job.active_process_count()? > 0 } else { exit.is_none() };
        #[cfg(not(windows))]
        let running = exit.is_none();
        Ok(ProcessStatus {
            pid: self.child.id(),
            running,
            exit_code: exit.filter(|_| !running).and_then(exit_code),
            endpoint: self.endpoint.clone(),
            timed_out: self.timed_out,
        })
    }

    /// How the process ended, once it has. On Unix it is not reaped by this.
    fn exit(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        if !self.stopped {
            return unix::ended(self.child.id());
        }
        self.child.try_wait()
    }

    pub(super) fn keeps_background(&self) -> bool {
        self.background.is_some()
    }

    /// Hands what a completed shell left running to the registry of background jobs.
    pub(super) fn retain_background(&self) -> io::Result<()> {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(background) = self.background.as_ref().filter(|_| !self.stopped && !self.timed_out) {
            let owner = harness_tools::BackgroundOwner {
                root: background.root.clone(),
                session: background.session.clone(),
                policy: Default::default(),
                breakaway: false,
            };
            #[cfg(windows)]
            owner.retain_child(&self.job, &self.child)?;
            #[cfg(target_os = "linux")]
            if let Some(job) = &self.job {
                owner.retain_child(job, &self.child)?;
            }
        }
        Ok(())
    }

    pub(super) fn terminate(&mut self) -> io::Result<ProcessStatus> {
        if self.stopped {
            return self.status();
        }
        #[cfg(windows)]
        {
            if self.job.active_process_count()? > 0 {
                self.job.terminate(1)?;
            }
            if !self.job.wait_until_empty(Duration::from_secs(2)) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "keeper process tree did not stop"));
            }
        }
        #[cfg(unix)]
        drop(self.job.take());
        let _ = self.child.kill();
        self.reap(END_LIMIT)?;
        self.stopped = true;
        self.status()
    }

    fn reap(&mut self, limit: Duration) -> io::Result<()> {
        let deadline = Instant::now() + limit;
        while self.child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                let reason = format!("process {} still runs after it was killed", self.child.id());
                return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.reliable_stdout || self.keeps_background() {
            for tail in self.stdout.iter().chain(self.stderr.iter()) {
                tail.0.lock().unwrap().abandoned = true;
                tail.1.notify_all();
            }
        }
        // On Unix also when the process has ended: it is not reaped yet, and the rest of its group has no owner any
        // more, unless the registry of background jobs took it over. Windows does the same when the job handle closes.
        if cfg!(unix) || self.status().is_ok_and(|s| s.running) {
            let _ = self.terminate();
        }
    }
}

/// A process that a signal ended has no exit code. Shells report 128 and the number of the signal, and so does this.
fn exit_code(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(128 + signal);
    }
    status.code()
}

#[cfg(unix)]
mod unix {
    use std::{io, os::unix::process::ExitStatusExt, process::ExitStatus};

    /// How a child ended, once it has. The child is not reaped, so its id stays taken.
    pub(super) fn ended(pid: u32) -> io::Result<Option<ExitStatus>> {
        // SAFETY: all fields of this C struct are plain numbers and pointers, for which zero is a value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: `info` can be written to, and the child belongs to this process.
        while unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        // SAFETY: waitid fills the fields that belong to a child, or leaves them zero while it runs.
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        if pid == 0 {
            return Ok(None);
        }
        let raw = if info.si_code == libc::CLD_EXITED { (status & 0xff) << 8 } else { status };
        Ok(Some(ExitStatus::from_raw(raw)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn node(script: &str) -> Tree {
        let mut cmd = harness_process::command("node");
        cmd.args(["-e", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        Tree::spawn(&mut cmd, false, false, None).unwrap()
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_process_that_does_not_end_holds_nobody_up() {
        let mut tree = node("setInterval(() => {}, 500)");
        let error = tree.reap(Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!tree.terminate().unwrap().running);
    }

    #[cfg(unix)]
    #[test]
    fn the_id_of_a_process_stays_taken_until_its_group_is_ended() {
        let mut tree = node(
            "const child = require('node:child_process').spawn('sleep', ['60'], { stdio: 'ignore' }); \
             console.log(child.pid); child.unref()",
        );
        wait_for("the process did not end", || !tree.status().unwrap().running);
        let pid = tree.child.id();
        // SAFETY: signal zero only asks whether the process is there.
        let taken = || unsafe { libc::kill(pid as i32, 0) } == 0;
        assert!(taken(), "the status reaped the process");
        let left = {
            let tail = tree.stdout.clone().unwrap();
            let text = || String::from_utf8(tail.0.lock().unwrap().read(0).unwrap().data).unwrap();
            wait_for("no pid in the output", || text().ends_with('\n'));
            text().trim().parse().unwrap()
        };
        assert!(harness_tools::is_process_alive(left), "the rest of the group runs until somebody ends it");
        drop(tree);
        wait_for("the rest of the group survived", || !harness_tools::is_process_alive(left));
        assert!(!taken(), "the process was not reaped");
    }

    #[track_caller]
    fn assert_exit_code(script: &str, code: i32) {
        let mut tree = node(script);
        wait_for("the process did not end", || !tree.status().unwrap().running);
        assert_eq!(tree.status().unwrap().exit_code, Some(code));
        assert_eq!(tree.terminate().unwrap().exit_code, Some(code), "after it is reaped");
    }

    #[test]
    fn the_exit_code_is_the_one_that_a_shell_reports() {
        assert_exit_code("process.exit(3)", 3);
        #[cfg(unix)]
        assert_exit_code("process.kill(process.pid, 'SIGKILL')", 137);
    }
}
