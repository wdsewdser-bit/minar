//! Persistent ownership of detached shell groups.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundOnSessionEnd {
    #[default]
    Keep,
    Stop,
    StopAfterTtl,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackgroundOwner {
    pub root: PathBuf,
    pub session: String,
    pub policy: BackgroundOnSessionEnd,
    #[serde(default)]
    pub breakaway: bool,
}

#[cfg(any(windows, target_os = "linux"))]
const MAX_GROUPS: usize = 64;
#[cfg(any(windows, target_os = "linux"))]
const TTL_MS: i64 = 60 * 60 * 1000;
#[cfg(any(windows, target_os = "linux"))]
const CLOSE_TTL_MS: i64 = 5 * 60 * 1000;

#[cfg(target_os = "linux")]
#[path = "unix_background.rs"]
mod unix;
#[cfg(target_os = "linux")]
pub use unix::reap_background;
#[cfg(target_os = "linux")]
pub(crate) use unix::{group_members, read_stat};

#[cfg(not(any(windows, target_os = "linux")))]
pub fn reap_background(_root: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
impl BackgroundOwner {
    pub fn close(&self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{DaemonStatus, JobObject};
    use harness_types::events::DaemonState;
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Write},
        path::Path,
        time::Duration,
    };

    const JOB_PREFIX: &str = "Local\\Minar.Background.";

    #[derive(Clone, Serialize, Deserialize)]
    struct Record {
        name: String,
        session: String,
        pid: u32,
        created: u64,
        #[serde(default)]
        members: Vec<(u32, u64)>,
        expires: i64,
        daemon: Option<DaemonStatus>,
    }

    impl Record {
        fn open(&self) -> io::Result<Option<JobObject>> {
            // Don't accept arbitrary Job names from a damaged registry.
            if !self
                .name
                .strip_prefix(JOB_PREFIX)
                .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                || self.pid == 0
                || self.created == 0
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid background Job identity"));
            }
            let Some(job) = JobObject::open_retained(&self.name)? else { return Ok(None) };
            if job.active_process_count()? == 0 {
                return Ok(None);
            }
            let mut verified = false;
            for (pid, created) in std::iter::once((self.pid, self.created)).chain(self.members.iter().copied()) {
                match job.matches_member_start(pid, created)? {
                    Some(true) => verified = true,
                    Some(false) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "background Job process start time differs from registration",
                        ))
                    }
                    None => {}
                }
            }
            if !verified {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "background Job has no verifiable registered member",
                ));
            }
            Ok(Some(job))
        }

        fn log_path(&self, dir: &Path) -> PathBuf {
            dir.join(format!("{}.log", self.name.strip_prefix(JOB_PREFIX).unwrap()))
        }
    }

    struct Registry {
        dir: PathBuf,
        // Cross-process lock also serializes a cold/hot restart with keeper registration.
        _lock: File,
        records: Vec<Record>,
    }

    impl Registry {
        fn open(root: &Path) -> io::Result<Self> {
            let dir = root.join("background-jobs");
            fs::create_dir_all(&dir)?;
            let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("lock"))?;
            lock.lock()?;
            let records = crate::process_guard::load_records(&dir.join("jobs.json"))?;
            Ok(Self { dir, _lock: lock, records })
        }

        fn save(&self) -> io::Result<()> {
            let temp = self.dir.join("jobs.tmp");
            let mut file = File::create(&temp)?;
            serde_json::to_writer(&mut file, &self.records)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(temp, self.dir.join("jobs.json"))
        }

        fn prune(&mut self, now: i64, include_dead: bool) -> io::Result<()> {
            let mut first_error = None;
            let mut changed = false;
            self.records.retain(|r| {
                let expired = r.expires <= now;
                if !expired && (!include_dead || r.daemon.is_some()) {
                    return true;
                }
                let result = match r.open() {
                    Ok(None) => Ok(true),
                    Ok(Some(job)) if expired => job.terminate(1).map(|_| true),
                    Ok(Some(_)) => Ok(false),
                    Err(e) => Err(e),
                };
                match result {
                    Ok(true) => {
                        if r.daemon.is_some() {
                            let _ = fs::remove_file(r.log_path(&self.dir));
                        }
                        changed = true;
                        false
                    }
                    Ok(false) => true,
                    Err(e) => {
                        first_error.get_or_insert(e);
                        true
                    }
                }
            });
            if changed {
                self.save()?;
            }
            first_error.map_or(Ok(()), Err)
        }

        /// Make room for a new record. One that cannot be checked waits for the regular sweep;
        /// it says nothing about the group being added.
        fn prune_dead(&mut self) {
            if let Err(error) = self.prune(crate::jobs::now_unix_ms(), true) {
                eprintln!("[background] skipped a group that could not be checked: {error}");
            }
        }

        /// Members come and go. Follow them while a known one can still vouch for the rest, or a
        /// group that outlives everyone present at registration could never be stopped again.
        fn refresh_members(&mut self) -> io::Result<()> {
            let mut changed = false;
            for record in &mut self.records {
                let Ok(Some(job)) = record.open() else {
                    continue;
                };
                let Ok(members) = job.pin_to_members(&record.members) else {
                    continue;
                };
                if members.is_empty() || members == record.members {
                    continue;
                }
                // An exited PID can come back as an unrelated process that nobody may inspect.
                if !members.contains(&(record.pid, record.created)) {
                    (record.pid, record.created) = members[0];
                }
                record.members = members;
                changed = true;
            }
            if changed {
                self.save()?;
            }
            Ok(())
        }
    }

    pub fn reap_background(root: &Path) -> io::Result<()> {
        if !root.join("background-jobs").is_dir() {
            return Ok(());
        }
        let mut registry = Registry::open(root)?;
        let refreshed = registry.refresh_members();
        registry.prune(crate::jobs::now_unix_ms(), false).and(refreshed)
    }

    impl BackgroundOwner {
        pub(crate) fn retain(&self, job: &JobObject, pid: u32, created: u64) -> io::Result<()> {
            if job.active_process_count()? == 0 {
                return Ok(());
            }
            let mut registry = Registry::open(&self.root)?;
            registry.prune_dead();
            self.register(&mut registry, job, pid, created, None)
        }

        /// Called by the process keeper while it still has both original kernel handles.
        pub fn retain_child(&self, job: &JobObject, child: &std::process::Child) -> io::Result<()> {
            use std::os::windows::io::AsRawHandle;
            self.retain(job, child.id(), crate::windows_process::process_creation_time(child.as_raw_handle() as usize)?)
        }

        fn register(
            &self,
            registry: &mut Registry,
            job: &JobObject,
            pid: u32,
            created: u64,
            daemon: Option<DaemonStatus>,
        ) -> io::Result<()> {
            if registry.records.len() >= MAX_GROUPS {
                return Err(io::Error::other("retained background group limit reached (64)"));
            }
            let name = job.retention_name()?.to_owned();
            let result = (|| {
                // A process on its way out still counts as active but takes no new handle.
                let deadline = std::time::Instant::now() + Duration::from_secs(1);
                let members = loop {
                    let members = job.pin_to_members(&[])?;
                    if !members.is_empty() || job.active_process_count()? == 0 {
                        break members;
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::other("no live member could retain the background Job identity"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                };
                if members.is_empty() && daemon.is_none() {
                    return Ok(());
                }
                registry.records.push(Record {
                    name,
                    session: self.session.clone(),
                    pid,
                    created,
                    members,
                    expires: crate::jobs::now_unix_ms().saturating_add(TTL_MS),
                    daemon,
                });
                registry.save()?;
                job.set_kill_on_close(false)
            })();
            // Member handles mean a plain drop is no longer fail-closed.
            if result.is_err() {
                let _ = job.terminate(1);
            }
            result
        }

        pub fn close(&self) -> io::Result<()> {
            if self.policy == BackgroundOnSessionEnd::Keep || !self.root.join("background-jobs").is_dir() {
                return Ok(());
            }
            let mut registry = Registry::open(&self.root)?;
            let now = crate::jobs::now_unix_ms();
            for record in registry.records.iter_mut().filter(|r| r.session == self.session && r.daemon.is_none()) {
                record.expires = record.expires.min(now.saturating_add(match self.policy {
                    BackgroundOnSessionEnd::Stop => 0,
                    BackgroundOnSessionEnd::StopAfterTtl => CLOSE_TTL_MS,
                    BackgroundOnSessionEnd::Keep => unreachable!(),
                }));
            }
            registry.save()?;
            registry.prune(now, false)
        }

        /// Replace a stopped registration only when its owner starts the same daemon id again.
        pub(crate) fn discard_stopped_daemon(&self, id: &str) -> io::Result<bool> {
            if !self.root.join("background-jobs").is_dir() {
                return Ok(true);
            }
            let mut registry = Registry::open(&self.root)?;
            self.discard_stopped(&mut registry, id)
        }

        fn discard_stopped(&self, registry: &mut Registry, id: &str) -> io::Result<bool> {
            let Some(index) = registry.records.iter().position(|r| {
                r.session == self.session && r.daemon.as_ref().is_some_and(|d| d.daemon_id.as_str() == id)
            }) else {
                return Ok(true);
            };
            if registry.records[index].open()?.is_some() {
                return Ok(false);
            }
            let record = registry.records.remove(index);
            registry.save()?;
            let _ = fs::remove_file(record.log_path(&registry.dir));
            Ok(true)
        }

        pub(crate) fn start_daemon(
            &self,
            id: &str,
            cmd: &str,
            opts: &crate::DaemonStartOptions,
            mut command: std::process::Command,
        ) -> Result<DaemonStatus, crate::ToolsError> {
            use std::{os::windows::io::AsRawHandle, process::Stdio};
            let mut registry = Registry::open(&self.root)?;
            registry.prune_dead();
            if !self.discard_stopped(&mut registry, id)? {
                return Err(crate::ToolsError::DaemonAlreadyRunning { id: id.into() });
            }
            if registry.records.len() >= MAX_GROUPS {
                return Err(io::Error::other("retained background group limit reached (64)").into());
            }
            let job = JobObject::retention_candidate()?;
            let log_path =
                registry.dir.join(format!("{}.log", job.retention_name()?.strip_prefix(JOB_PREFIX).unwrap()));
            let log = OpenOptions::new().append(true).create_new(true).open(&log_path)?;
            command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
            let result = (|| {
                let child = crate::windows_process::spawn_in_job_with_breakaway(&mut command, &job, self.breakaway)?;
                let created = crate::windows_process::process_creation_time(child.as_raw_handle() as usize)?;
                let status = DaemonStatus {
                    daemon_id: harness_types::DaemonId::new(id),
                    job_id: None,
                    cmd: cmd.into(),
                    state: DaemonState::Running,
                    pid: Some(child.id()),
                    port: opts.port,
                    exit_code: None,
                    cleanup_incomplete: false,
                    warnings: vec![],
                    started_at_ms: crate::jobs::now_unix_ms(),
                    stopped_at_ms: None,
                };
                self.register(&mut registry, &job, child.id(), created, Some(status.clone()))?;
                Ok(status)
            })();
            drop(job);
            if result.is_err() {
                let _ = fs::remove_file(log_path);
            }
            result
        }

        pub(crate) fn daemon(&self, id: &str, stop: bool) -> io::Result<Option<(DaemonStatus, PathBuf)>> {
            if !self.root.join("background-jobs").is_dir() {
                return Ok(None);
            }
            let mut registry = Registry::open(&self.root)?;
            let Some(record) = registry
                .records
                .iter_mut()
                .find(|r| r.session == self.session && r.daemon.as_ref().is_some_and(|d| d.daemon_id.as_str() == id))
            else {
                return Ok(None);
            };
            let job = record.open()?;
            let Some(mut status) = record.daemon.clone() else {
                return Ok(None);
            };
            if stop || job.is_none() {
                if let Some(job) = job {
                    job.terminate(1)?;
                    if !job.wait_until_empty(Duration::from_secs(2)) {
                        status.cleanup_incomplete = true;
                    }
                }
                status.state = DaemonState::Stopped;
                status.stopped_at_ms.get_or_insert_with(crate::jobs::now_unix_ms);
            }
            let name = record.name.clone();
            if stop {
                record.daemon = Some(status.clone());
                registry.save()?;
            }
            let log = registry.dir.join(format!("{}.log", name.strip_prefix(JOB_PREFIX).unwrap()));
            Ok(Some((status, log)))
        }

        pub(crate) fn list_daemons(&self) -> io::Result<Vec<DaemonStatus>> {
            if !self.root.join("background-jobs").is_dir() {
                return Ok(Vec::new());
            }
            let registry = Registry::open(&self.root)?;
            let mut out = Vec::new();
            for record in registry.records.iter().filter(|r| r.session == self.session) {
                if let Some(mut status) = record.daemon.clone() {
                    if record.open()?.is_none() {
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
        use std::{
            os::windows::io::AsRawHandle,
            process::{Child, Command, Stdio},
        };

        struct TestRoot(tempfile::TempDir);
        impl TestRoot {
            fn new() -> Self {
                Self(tempfile::tempdir().unwrap())
            }
            fn owner(&self, policy: BackgroundOnSessionEnd) -> BackgroundOwner {
                BackgroundOwner {
                    root: self.0.path().to_owned(),
                    session: "test-session".into(),
                    policy,
                    breakaway: false,
                }
            }
        }
        impl Drop for TestRoot {
            fn drop(&mut self) {
                if let Ok(registry) = Registry::open(self.0.path()) {
                    for r in registry.records {
                        if let Ok(Some(job)) = JobObject::open_retained(&r.name) {
                            let _ = job.terminate(1);
                            let _ = job.wait_until_empty(Duration::from_secs(2));
                        }
                    }
                }
            }
        }

        fn ping() -> Command {
            let mut cmd = harness_process::command("ping.exe");
            cmd.args(["-n", "60", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            cmd
        }

        fn group(owner: &BackgroundOwner) -> Child {
            let job = JobObject::retention_candidate().unwrap();
            let child =
                crate::windows_process::spawn_in_job_with_breakaway(&mut ping(), &job, owner.breakaway).unwrap();
            owner.retain_child(&job, &child).unwrap();
            child
        }

        fn assert_exits(child: &mut Child) {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            assert!(crate::windows_process::bounded_wait_child(child, deadline).is_some());
        }

        #[test]
        fn command_returns_with_inherited_pipes_and_a_live_background_group() {
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let mut cmd = harness_process::command("cmd.exe");
            cmd.args(["/d", "/c", "start /b ping.exe -n 60 127.0.0.1 & echo shell-result"]);
            let out = crate::run_command_in_job(
                cmd,
                crate::ProcessTreeRunConfig {
                    background: Some(owner),
                    timeout: Duration::from_secs(4),
                    ..Default::default()
                },
                &crate::CancelToken::new(),
                None,
            )
            .unwrap();
            assert_eq!(out.exit_code, Some(0), "{:?}", out.warnings);
            assert!(out.stdout.text.contains("shell-result"), "{:?}", out.stdout);
            assert!(out.duration_ms < 3000, "{out:?}");
            let registry = Registry::open(data.0.path()).unwrap();
            assert_eq!(registry.records.len(), 1, "{:?}", out.warnings);
            assert!(registry.records[0].open().unwrap().is_some());
        }

        #[test]
        fn session_close_policies_do_not_stop_other_sessions_or_keep_jobs() {
            let data = TestRoot::new();
            let mut owner = data.owner(BackgroundOnSessionEnd::Keep);
            let mut child = group(&owner);
            let other = BackgroundOwner { session: "other".into(), ..owner.clone() };
            let mut untouched = group(&other);
            owner.close().unwrap();
            assert!(child.try_wait().unwrap().is_none());
            owner.policy = BackgroundOnSessionEnd::StopAfterTtl;
            owner.close().unwrap();
            assert!(child.try_wait().unwrap().is_none());
            {
                let now = crate::jobs::now_unix_ms();
                let mut registry = Registry::open(data.0.path()).unwrap();
                assert!(
                    registry.records.iter().find(|r| r.session == owner.session).unwrap().expires <= now + CLOSE_TTL_MS
                );
                registry.prune(now + CLOSE_TTL_MS, false).unwrap();
            }
            assert_exits(&mut child);
            let mut stopped = group(&owner);
            owner.policy = BackgroundOnSessionEnd::Stop;
            owner.close().unwrap();
            assert_exits(&mut stopped);
            assert!(untouched.try_wait().unwrap().is_none());
        }

        #[test]
        fn persistent_daemon_adoption_resumes_log_trimming() {
            let data = TestRoot::new();
            let store = harness_store::Store::open(harness_store::StoreConfig::new(data.0.path())).unwrap();
            let ws = data.0.path().join("workspace");
            fs::create_dir(&ws).unwrap();
            let mut gw = crate::ToolGateway::new(&ws, store.clone(), Default::default());
            let (workspace, session) = gw.bootstrap_session().unwrap();
            gw.daemon_start(
                "tail",
                "ping -n 60 127.0.0.1",
                crate::DaemonStartOptions { shell: crate::BashShell::Cmd, persist: true, ..Default::default() },
            )
            .unwrap();
            let mut owner = data.owner(BackgroundOnSessionEnd::Keep);
            owner.session = session.to_string();
            let (_, path) = owner.daemon("tail", false).unwrap().unwrap();
            drop(gw);
            std::thread::sleep(Duration::from_millis(350));
            OpenOptions::new().write(true).open(&path).unwrap().set_len(9 * 1024 * 1024).unwrap();
            let mut next = crate::ToolGateway::new(&ws, store, Default::default());
            next.attach_session(workspace, session);
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while fs::metadata(&path).unwrap().len() > 8 * 1024 * 1024 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let size = fs::metadata(path).unwrap().len();
            next.daemon_stop("tail").unwrap();
            assert!(size <= 256 * 1024, "adopted log: {size}");
        }

        #[test]
        fn persistent_daemon_survives_drop_and_reopens_in_its_own_session() {
            let data = TestRoot::new();
            let store = harness_store::Store::open(harness_store::StoreConfig::new(data.0.path())).unwrap();
            let ws = data.0.path().join("workspace");
            fs::create_dir(&ws).unwrap();
            let mut gw = crate::ToolGateway::new(&ws, store.clone(), harness_types::HarnessFeatures::default());
            let status = gw
                .daemon_start(
                    "persistent",
                    "echo persisted & ping -n 60 127.0.0.1",
                    crate::DaemonStartOptions { shell: crate::BashShell::Cmd, persist: true, ..Default::default() },
                )
                .unwrap();
            let pid = status.pid.unwrap();
            drop(gw);
            assert!(crate::is_process_alive(pid));
            let mut next = crate::ToolGateway::new(&ws, store, harness_types::HarnessFeatures::default());
            next.attach_session(harness_types::WorkspaceId::new("ws"), harness_types::SessionId::new("unrelated"));
            assert!(matches!(next.daemon_stop("persistent"), Err(crate::ToolsError::DaemonNotFound { .. })));
            // Reopen the same owner after dropping its first gateway.
            let mut next =
                crate::ToolGateway::new(&ws, next.browser_store(), harness_types::HarnessFeatures::default());
            assert_eq!(next.daemon_stop("persistent").unwrap().state, DaemonState::Stopped);
            assert!(!crate::is_process_alive(pid));
        }

        #[test]
        fn startup_reaps_only_registered_expired_jobs_with_matching_identity() {
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let mut expired = group(&owner);
            let mut wrong_start = group(&owner);
            let mut fresh = group(&owner);
            let unrelated_job = JobObject::retention_candidate().unwrap();
            let mut unrelated = crate::spawn_in_job(&mut ping(), &unrelated_job).unwrap();
            {
                let mut registry = Registry::open(data.0.path()).unwrap();
                registry.records[0].expires = 0;
                registry.records[1].expires = 0;
                registry.records[1].created += 1;
                // Even a valid-looking Job name isn't authority without a matching member.
                let mut wrong_name = registry.records[1].clone();
                wrong_name.name = unrelated_job.retention_name().unwrap().to_owned();
                let error = wrong_name.open().err().expect("unrelated Job must be rejected");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                registry.save().unwrap();
            }
            assert_eq!(reap_background(data.0.path()).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_exits(&mut expired);
            assert!(wrong_start.try_wait().unwrap().is_none());
            assert!(fresh.try_wait().unwrap().is_none());
            assert!(unrelated.try_wait().unwrap().is_none());
            let mut registry = Registry::open(data.0.path()).unwrap();
            assert_eq!(registry.records.len(), 2);
            registry.records[0].created =
                crate::windows_process::process_creation_time(wrong_start.as_raw_handle() as usize).unwrap();
            registry.save().unwrap();
            drop(registry);
            reap_background(data.0.path()).unwrap();
            assert_exits(&mut wrong_start);
        }

        /// A process on its way out still counts as active but takes no new handle. An empty DACL
        /// gives the same answer for as long as the test needs.
        fn refuse_new_handles(child: &Child) {
            use windows_sys::Win32::Security::*;
            unsafe {
                let (mut acl, mut sd): (ACL, SECURITY_DESCRIPTOR) = std::mem::zeroed();
                let sd: PSECURITY_DESCRIPTOR = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
                assert_ne!(InitializeAcl(&mut acl, size_of::<ACL>() as u32, ACL_REVISION), 0);
                assert_ne!(InitializeSecurityDescriptor(sd, 1), 0);
                assert_ne!(SetSecurityDescriptorDacl(sd, 1, &acl, 0), 0);
                assert_ne!(SetKernelObjectSecurity(child.as_raw_handle(), DACL_SECURITY_INFORMATION, sd), 0);
            }
        }

        #[test]
        fn a_group_that_is_just_exiting_is_not_a_failed_registration() {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let job = JobObject::retention_candidate().unwrap();
            // Never resumed: no console host joins the group.
            let child = ping().creation_flags(CREATE_SUSPENDED).spawn().unwrap();
            job.assign_process(child.as_raw_handle()).unwrap();
            refuse_new_handles(&child);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(200));
                    job.terminate(1).unwrap();
                });
                owner.retain_child(&job, &child).unwrap();
            });
            let registry = Registry::open(data.0.path()).unwrap();
            assert!(
                registry.records.iter().all(|r| !r.members.is_empty()),
                "registered a group with nothing left in it"
            );
        }

        #[test]
        fn a_record_that_cannot_be_checked_does_not_block_other_registrations() {
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let mut unverifiable = group(&owner);
            {
                let mut registry = Registry::open(data.0.path()).unwrap();
                registry.records[0].created += 1;
                registry.save().unwrap();
            }
            let other = BackgroundOwner { session: "other".into(), ..owner };
            let mut child = group(&other);
            other.start_daemon("service", "ping", &Default::default(), ping()).unwrap();
            assert_eq!(Registry::open(data.0.path()).unwrap().records.len(), 3);
            assert!(unverifiable.try_wait().unwrap().is_none() && child.try_wait().unwrap().is_none());
        }

        #[test]
        fn a_child_started_after_registration_still_ends_with_its_group() {
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let job = JobObject::retention_candidate().unwrap();
            let mut first = crate::spawn_in_job(&mut ping(), &job).unwrap();
            owner.retain_child(&job, &first).unwrap();
            let mut later = crate::spawn_in_job(&mut ping(), &job).unwrap();
            drop(job);
            reap_background(data.0.path()).unwrap();
            first.kill().unwrap();
            first.wait().unwrap();
            // Windows reports the exit a moment before the Job stops listing the process, so the
            // sweep that lets go of it may be a later one.
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut registry = loop {
                reap_background(data.0.path()).unwrap();
                let registry = Registry::open(data.0.path()).unwrap();
                let record = &registry.records[0];
                if record.members.contains(&(record.pid, record.created)) && record.pid != first.id() {
                    break registry;
                }
                assert!(std::time::Instant::now() < deadline, "still relies on the exited member");
                drop(registry);
                std::thread::sleep(Duration::from_millis(5));
            };
            registry.records[0].expires = 0;
            registry.save().unwrap();
            drop(registry);
            reap_background(data.0.path()).unwrap();
            let ended = crate::windows_process::bounded_wait_child(
                &mut later,
                std::time::Instant::now() + Duration::from_secs(3),
            )
            .is_some();
            let _ = later.kill();
            assert!(ended, "the group outlived its registration");
        }

        #[test]
        fn the_registry_refuses_to_release_a_job_at_capacity() {
            let data = TestRoot::new();
            let owner = data.owner(BackgroundOnSessionEnd::Keep);
            let mut registry = Registry::open(data.0.path()).unwrap();
            let job = JobObject::retention_candidate().unwrap();
            let mut child = crate::spawn_in_job(&mut ping(), &job).unwrap();
            registry.records.resize(
                MAX_GROUPS,
                Record {
                    name: String::new(),
                    session: String::new(),
                    pid: 1,
                    created: 1,
                    members: Vec::new(),
                    expires: TTL_MS,
                    daemon: None,
                },
            );
            assert!(owner
                .register(&mut registry, &job, child.id(), 1, None)
                .unwrap_err()
                .to_string()
                .contains("limit"));
            drop(job);
            assert_exits(&mut child);
        }

        #[test]
        #[ignore = "Windows Job child test fixture"]
        fn hot_child_fixture() {
            let Some(root) = std::env::var_os("MINAR_TEST_BACKGROUND_ROOT") else {
                return;
            };
            let owner = BackgroundOwner {
                root: root.into(),
                session: "hot".into(),
                policy: Default::default(),
                breakaway: true,
            };
            drop(group(&owner));
        }

        #[test]
        fn retained_job_outlives_the_managed_brain_and_its_kill_on_close_job() {
            let data = TestRoot::new();
            let root = data.0.path();
            let brain = JobObject::brain_job().unwrap();
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "background::windows::tests::hot_child_fixture", "--ignored"])
                .env("MINAR_TEST_BACKGROUND_ROOT", root);
            let mut process = crate::spawn_in_job(&mut cmd, &brain).unwrap();
            assert!(crate::windows_process::bounded_wait_child(
                &mut process,
                std::time::Instant::now() + Duration::from_secs(5)
            )
            .unwrap()
            .success());
            drop(brain);
            let registry = Registry::open(root).unwrap();
            assert_eq!(registry.records.len(), 1);
            let job = registry.records[0].open().unwrap().expect("surviving retained group");
            assert!(!job.kill_on_close().unwrap(), "the retained Job must clear KILL_ON_JOB_CLOSE");
        }
    }
}

#[cfg(windows)]
pub use windows::reap_background;
