//! Explicitly requested, time-limited foreground development services on Linux.
//! Nothing is installed or replayed: a receipt names an existing isolated process group.
use super::{
    group_members, kill_background_group, now_unix_ms, BackgroundOwner, Member, Record, Registry,
    MAX_GROUPS, REGISTRY, TTL_MS,
};
use crate::{spawn_in_job, DaemonStartOptions, DaemonStatus, JobObject, ToolsError};
use harness_types::events::DaemonState;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub(super) struct DaemonReceipt {
    status: DaemonStatus,
    log_id: u64,
}

impl DaemonReceipt {
    pub(super) fn log_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("daemon-{:016x}.log", self.log_id))
    }
}

// This independent deadline still applies when no brain, keeper or reaper is running.
// GNU timeout (without --foreground) signals the entire group on expiry. Pass the
// resolved shell and its original arguments verbatim; never interpolate shell source.
fn supervised(shell: Command, seconds: u64) -> Result<Command, ToolsError> {
    let bin = "/usr/bin/timeout";
    let supported = harness_process::command(bin)
        .arg("--version")
        .env("LC_ALL", "C")
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"timeout (GNU coreutils)"));
    if !supported || seconds == 0 {
        return Err(ToolsError::CapabilityUnsupported(
            "Linux persistent daemons require GNU coreutils /usr/bin/timeout".into(),
        ));
    }
    let mut cmd = harness_process::command(bin);
    cmd.args(["--signal=KILL", "--"])
        .arg(format!("{seconds}s"))
        .arg(shell.get_program())
        .args(shell.get_args());
    if let Some(cwd) = shell.get_current_dir() {
        cmd.current_dir(cwd);
    }
    for (name, value) in shell.get_envs() {
        if let Some(value) = value {
            cmd.env(name, value);
        } else {
            cmd.env_remove(name);
        }
    }
    Ok(cmd)
}

impl Registry {
    fn daemon_index(&self, owner: &BackgroundOwner, id: &str) -> Option<usize> {
        self.records.iter().position(|r| {
            r.session == owner.session
                && r.daemon
                    .as_ref()
                    .is_some_and(|d| d.status.daemon_id.as_str() == id)
        })
    }

    fn discard_stopped(&mut self, owner: &BackgroundOwner, id: &str) -> io::Result<bool> {
        let Some(i) = self.daemon_index(owner, id) else {
            return Ok(true);
        };
        if self.records[i].is_live(&self.boot_id)? {
            return Ok(false);
        }
        let receipt = self.records.remove(i).daemon.unwrap();
        self.save()?;
        let _ = fs::remove_file(receipt.log_path(&self.dir));
        Ok(true)
    }
}

impl BackgroundOwner {
    fn existing_registry(&self) -> io::Result<Option<Registry>> {
        // Ordinary session daemons don't create a registry or invoke a supervisor.
        if !self
            .root
            .join("background-jobs")
            .join(REGISTRY)
            .try_exists()?
        {
            return Ok(None);
        }
        Registry::open(&self.root).map(Some)
    }

    /// A deleted session can no longer issue daemon_stop. Unlike manager or
    /// server shutdown, deletion ends its explicitly persistent services too.
    pub fn delete_session_daemons(&self) -> io::Result<()> {
        let Some(mut registry) = self.existing_registry()? else {
            return Ok(());
        };
        let now = now_unix_ms();
        let mut changed = false;
        for record in &mut registry.records {
            if record.session == self.session && record.daemon.is_some() {
                record.expires = now;
                changed = true;
            }
        }
        if changed {
            registry.save()?;
            registry.prune(now, false)?;
        }
        Ok(())
    }

    pub(crate) fn discard_stopped_daemon(&self, id: &str) -> io::Result<bool> {
        match self.existing_registry()? {
            None => Ok(true),
            Some(mut registry) => registry.discard_stopped(self, id),
        }
    }

    pub(crate) fn start_daemon(
        &self,
        id: &str,
        cmd: &str,
        opts: &DaemonStartOptions,
        shell: Command,
    ) -> Result<DaemonStatus, ToolsError> {
        self.start_for(id, cmd, opts, shell, (TTL_MS / 1000) as u64)
    }

    fn start_for(
        &self,
        id: &str,
        cmd: &str,
        opts: &DaemonStartOptions,
        shell: Command,
        seconds: u64,
    ) -> Result<DaemonStatus, ToolsError> {
        let mut command = supervised(shell, seconds)?;
        let mut registry = Registry::open(&self.root)?;
        registry.prune(now_unix_ms(), true)?;
        if !registry.discard_stopped(self, id)? {
            return Err(ToolsError::DaemonAlreadyRunning { id: id.into() });
        }
        if registry.records.len() >= MAX_GROUPS {
            return Err(io::Error::other("retained background group limit reached (64)").into());
        }

        let mut bytes = [0u8; 8];
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let started = now_unix_ms();
        let expires = started.saturating_add(seconds as i64 * 1000);
        let mut receipt = DaemonReceipt {
            log_id: u64::from_le_bytes(bytes),
            status: DaemonStatus {
                daemon_id: harness_types::DaemonId::new(id), job_id: None,
                cmd: cmd.into(), state: DaemonState::Running, pid: None, port: opts.port,
                exit_code: None, cleanup_incomplete: false,
                warnings: vec![format!("Persistent foreground service: PID is GNU timeout supervisor, expires_at_ms={expires}; stop with daemon_stop")],
                started_at_ms: started, stopped_at_ms: None,
            },
        };
        let log_path = receipt.log_path(&registry.dir);
        let log = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&log_path)?;
        let result = (|| {
            command
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log);
            let job = JobObject::retention_candidate()?;
            // Allocate a waiter before launching: on registration failure the original
            // Child still pins the PID until the entire group is torn down.
            let (send, recv) = std::sync::mpsc::channel::<Child>();
            thread::Builder::new()
                .name("daemon-wait".into())
                .spawn(move || {
                    if let Ok(mut child) = recv.recv() {
                        let _ = child.wait();
                    }
                })?;
            let mut child = spawn_in_job(&mut command, &job)?;
            let pid = child.id();
            receipt.status.pid = Some(pid);
            let status = receipt.status.clone();
            if let Err(error) = job.register_background(pid, |start| {
                let record = Record {
                    group: Member { pid, start },
                    members: group_members(pid, true)?,
                    boot_id: registry.boot_id.clone(),
                    session: self.session.clone(),
                    expires,
                    daemon: Some(receipt),
                };
                if !record.is_live(&registry.boot_id)? {
                    return Err(io::Error::other(
                        "persistent service exited before registration",
                    ));
                }
                registry.records.push(record);
                registry.save()
            }) {
                let _ = job.terminate(1);
                let _ = child.wait();
                return Err(error.into());
            }
            let _ = send.send(child);
            Ok(status)
        })();
        if result.is_err() {
            let _ = fs::remove_file(log_path);
        }
        result
    }

    pub(crate) fn daemon(
        &self,
        id: &str,
        stop: bool,
    ) -> io::Result<Option<(DaemonStatus, PathBuf)>> {
        let Some(mut registry) = self.existing_registry()? else {
            return Ok(None);
        };
        let Some(i) = registry.daemon_index(self, id) else {
            return Ok(None);
        };
        let record = &registry.records[i];
        let live = record.is_live(&registry.boot_id)?;
        if stop && live {
            let pgid = record.group.pid;
            kill_background_group(pgid)?;
            let deadline = Instant::now() + Duration::from_secs(2);
            while !group_members(pgid, true)?.is_empty() {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "service group has not stopped",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let receipt = registry.records[i].daemon.as_mut().unwrap();
        let path = receipt.log_path(&registry.dir);
        let mut status = receipt.status.clone();
        if stop || !live {
            status.state = DaemonState::Stopped;
            if stop && status.stopped_at_ms.is_none() {
                status.stopped_at_ms = Some(now_unix_ms());
                receipt.status = status.clone();
                registry.save()?;
            }
        }
        Ok(Some((status, path)))
    }

    pub(crate) fn list_daemons(&self) -> io::Result<Vec<DaemonStatus>> {
        let Some(registry) = self.existing_registry()? else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        for record in registry
            .records
            .iter()
            .filter(|r| r.session == self.session)
        {
            if let Some(receipt) = &record.daemon {
                let mut status = receipt.status.clone();
                if !record.is_live(&registry.boot_id)? {
                    status.state = DaemonState::Stopped;
                }
                out.push(status);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{is_process_alive, reap_background, BackgroundOnSessionEnd, DaemonManager};
    use harness_store::{Store, StoreConfig};
    use harness_types::{SessionId, WorkspaceId};
    use std::os::unix::fs::PermissionsExt;

    fn owner(root: &Path) -> BackgroundOwner {
        BackgroundOwner {
            root: root.to_owned(),
            session: "linux-service".into(),
            policy: BackgroundOnSessionEnd::Stop,
            breakaway: false,
        }
    }

    fn options() -> DaemonStartOptions {
        DaemonStartOptions {
            persist: true,
            ..Default::default()
        }
    }

    fn wait_for(mut check: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(6);
        while !check() {
            assert!(Instant::now() < end, "service deadline exceeded");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn service_is_explicit_scoped_survives_manager_and_stops_without_replay() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let store = Store::open(StoreConfig::new(&data)).unwrap();
        let manager = || DaemonManager::new(root.path(), Some(store.clone()));
        let first = manager();
        let name = "local-web";
        assert!(matches!(
            first.start(name, "exit 1", options()),
            Err(ToolsError::CapabilityUnsupported(_))
        ));
        first.attach_session(
            WorkspaceId::new("ws"),
            SessionId::new("linux-service"),
            None,
        );
        let status = first
            .start(
                name,
                "echo x >> starts; echo ready; echo message >&2; exec sleep 30",
                options(),
            )
            .unwrap();
        let pid = status.pid.unwrap();
        assert!(status.warnings[0].contains("expires_at_ms="));
        assert!(matches!(
            first.start(name, "exit 1", options()),
            Err(ToolsError::DaemonAlreadyRunning { .. })
        ));
        assert!(matches!(
            first.start(name, "exit 1", Default::default()),
            Err(ToolsError::DaemonAlreadyRunning { .. })
        ));
        let handoff = first.detach_for_handoff().unwrap();
        drop(first);
        owner(&data).close().unwrap();
        assert!(is_process_alive(pid));

        let other = manager();
        other.attach_session(WorkspaceId::new("ws"), SessionId::new("unrelated"), None);
        assert!(other.list().is_empty() && other.stop(name).is_err());
        let next = manager();
        next.attach_session(
            WorkspaceId::new("ws"),
            SessionId::new("linux-service"),
            None,
        );
        next.attach_after_go(handoff).unwrap();
        assert_eq!(next.list(), vec![status]);
        wait_for(|| {
            next.logs(name, Default::default())
                .unwrap()
                .text
                .contains("message")
        });
        assert!(next
            .logs(name, Default::default())
            .unwrap()
            .text
            .contains("ready"));
        let path = owner(&data).daemon(name, false).unwrap().unwrap().1;
        for file in [&path, &data.join("background-jobs").join(REGISTRY)] {
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
        }
        wait_for(|| group_members(pid, true).unwrap().len() >= 2);
        let stopped = next.stop(name).unwrap();
        assert_eq!(stopped.state, DaemonState::Stopped);
        assert_eq!(next.status(name).unwrap(), stopped);
        assert!(group_members(pid, true).unwrap().is_empty());
        assert_eq!(
            fs::read_to_string(root.path().join("starts")).unwrap(),
            "x\n"
        );
        assert!(next
            .logs(name, Default::default())
            .unwrap()
            .text
            .contains("ready"));
        // An ordinary session-owned replacement doesn't inherit lifetime or log path.
        let replacement = next.start(name, "sleep 30", Default::default()).unwrap();
        assert!(!path.exists());
        assert_ne!(replacement.pid, Some(pid));
        next.stop(name).unwrap();
        assert!(!is_process_alive(replacement.pid.unwrap()));
    }

    #[test]
    fn mixed_concurrent_starts_share_a_single_slot_and_release_it() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let store = Store::open(StoreConfig::new(&data)).unwrap();
        let manager = DaemonManager::new(root.path(), Some(store));
        manager.attach_session(
            WorkspaceId::new("ws"),
            SessionId::new("linux-service"),
            None,
        );
        let gate = std::sync::Barrier::new(2);
        let start = |opts| {
            gate.wait();
            manager.start("single", "sleep 30", opts)
        };
        let (a, b) = thread::scope(|scope| {
            let a = scope.spawn(|| start(options()));
            let b = start(Default::default());
            (a.join().unwrap(), b)
        });
        let (ok, error) = if a.is_ok() { (a, b) } else { (b, a) };
        let pid = ok.unwrap().pid.unwrap();
        let stopped = manager.stop("single").unwrap();
        assert!(matches!(
            error,
            Err(ToolsError::DaemonAlreadyRunning { .. })
        ));
        assert_eq!(stopped.state, DaemonState::Stopped);
        assert!(!is_process_alive(pid));
        let next = manager.start("single", "sleep 30", options()).unwrap();
        assert_eq!(manager.list(), vec![next]);
        manager.stop("single").unwrap();
    }

    #[test]
    fn pid_identity_mismatch_fails_closed_for_stop_and_replacement() {
        let root = tempfile::tempdir().unwrap();
        let owner = owner(root.path());
        let mut command = Command::new("sleep");
        command.arg("30");
        let status = owner
            .start_for("fixture", "sleep 30", &options(), command, 10)
            .unwrap();
        let pid = status.pid.unwrap();
        {
            let mut registry = Registry::open(root.path()).unwrap();
            registry.records[0].group.start += 1;
            registry.save().unwrap();
        }
        assert_eq!(
            owner.daemon("fixture", true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(owner.discard_stopped_daemon("fixture").is_err());
        assert!(is_process_alive(pid));
        {
            let mut registry = Registry::open(root.path()).unwrap();
            registry.records[0].group.start -= 1;
            registry.save().unwrap();
        }
        owner.daemon("fixture", true).unwrap();
        assert!(!is_process_alive(pid));
    }

    #[test]
    fn supervisor_expires_service_after_launcher_exit_without_reaper() {
        // Run the launch half in a fresh test process, not an inherited Minar runtime.
        const KEY: &str = "MINAR_TEST_LINUX_DAEMON_ROOT";
        if let Some(dir) = std::env::var_os(KEY) {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "echo $$ > pid; exec sleep 30"])
                .current_dir(&dir);
            owner(Path::new(&dir))
                .start_for("ttl", "sleep 30", &options(), command, 2)
                .unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::supervisor_expires_service_after_launcher_exit_without_reaper",
            module_path!().split_once("::").unwrap().1
        );
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(name)
            .arg("--test-threads=1")
            .env(KEY, root.path())
            .status()
            .unwrap();
        assert!(status.success());
        let (pid, log) = {
            let registry = Registry::open(root.path()).unwrap();
            let record = &registry.records[0];
            (
                record.group.pid,
                record.daemon.as_ref().unwrap().log_path(&registry.dir),
            )
        };
        wait_for(|| fs::metadata(root.path().join("pid")).is_ok_and(|m| m.len() > 0));
        let service: u32 = fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(service != pid && is_process_alive(pid) && is_process_alive(service));
        // No Minar calls intervening: both processes die under the external deadline.
        wait_for(|| !is_process_alive(service) && !is_process_alive(pid));
        assert!(group_members(pid, true).unwrap().is_empty() && log.exists());
        reap_background(root.path()).unwrap();
        assert!(!log.exists() && Registry::open(root.path()).unwrap().records.is_empty());
    }
}
