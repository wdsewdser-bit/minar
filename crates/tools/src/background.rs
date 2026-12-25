//! Process groups that outlive the call that started them: shell jobs left in the background and services started with
//! `persist`. One registry in the data directory names them, so that a later server, keeper or session can stop them.
use crate::jobs::now_unix_ms;
use crate::{DaemonStartOptions, DaemonStatus, JobObject, ToolsError};
use harness_types::events::DaemonState;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Duration,
};

#[cfg(windows)]
#[path = "background/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "background/unix.rs"]
mod platform;
#[cfg(test)]
mod tests;

#[cfg(unix)]
pub(crate) use platform::{group_members, read_stat, Member};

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

const DIR: &str = "background-jobs";
const MAX_GROUPS: usize = 64;
const TTL_MS: i64 = 60 * 60 * 1000;
const CLOSE_TTL_MS: i64 = 5 * 60 * 1000;
/// How long the processes of a stopped service may take to disappear.
const STOP_LIMIT: Duration = Duration::from_secs(2);
const STILL_RUNNING: &str = "processes of this service were still running 2 s after the stop; stop it again";

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// The form on disk is shared with other versions: during an update a server and a keeper of two versions write one file.
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    group: platform::Group,
    session: String,
    expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon: Option<platform::Service>,
}

impl Record {
    fn log(&self, dir: &Path) -> Option<PathBuf> {
        Some(dir.join(self.daemon.as_ref()?.log_name(&self.group)?))
    }
}

struct Registry {
    dir: PathBuf,
    // Held across processes: a restart and the keeper register at the same time.
    _lock: File,
    records: Vec<Record>,
}

impl Registry {
    fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join(DIR);
        fs::create_dir_all(&dir)?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("lock"))?;
        lock.lock()?;
        let records = crate::process_guard::load_records(&dir.join(platform::REGISTRY))?;
        Ok(Self { dir, _lock: lock, records })
    }

    /// `None` while there is no registry: asking what runs must not create one.
    fn existing(root: &Path) -> io::Result<Option<Self>> {
        if !root.join(DIR).join(platform::REGISTRY).try_exists()? {
            return Ok(None);
        }
        Self::open(root).map(Some)
    }

    fn save(&self) -> io::Result<()> {
        let path = self.dir.join(platform::REGISTRY);
        let temp = self.dir.join(format!("{}.tmp", platform::REGISTRY));
        let mut file = platform::private_file().write(true).create(true).truncate(true).open(&temp)?;
        serde_json::to_writer(&mut file, &self.records)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        harness_process::retry_while_held(|| fs::rename(&temp, &path))
    }

    /// End the groups whose time is over and, with `include_dead`, forget those that ended by themselves.
    fn prune(&mut self, now: i64, include_dead: bool) -> io::Result<()> {
        let mut first_error = None;
        let mut logs = Vec::new();
        let (before, dir) = (self.records.len(), &self.dir);
        self.records.retain(|record| {
            let expired = record.expires <= now;
            // A stopped service still has a status and a log to show, until it expires or its name is used again.
            if !expired && (!include_dead || record.daemon.is_some()) {
                return true;
            }
            let gone = record.group.live().and_then(|live| match live {
                None => Ok(true),
                Some(group) if expired => group.terminate(1).map(|()| true),
                Some(_) => Ok(false),
            });
            match gone {
                Ok(true) => logs.extend(record.log(dir)),
                Ok(false) => return true,
                Err(error) => {
                    first_error.get_or_insert(error);
                    return true;
                }
            }
            false
        });
        if self.records.len() != before {
            self.save()?;
            for log in logs {
                let _ = fs::remove_file(log);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Make room for a new record. One that cannot be checked waits for the regular sweep;
    /// it says nothing about the group being added.
    fn prune_dead(&mut self) {
        if let Err(error) = self.prune(now_unix_ms(), true) {
            eprintln!("[background] skipped a group that could not be checked: {error}");
        }
    }

    /// Members come and go. Follow them while a known one can still vouch for the rest, or a
    /// group that outlives everyone present at registration could never be stopped again.
    fn follow_members(&mut self) -> io::Result<()> {
        let mut changed = false;
        for record in &mut self.records {
            changed |= record.group.follow_members();
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    fn check_room(&self) -> io::Result<()> {
        if self.records.len() >= MAX_GROUPS {
            return Err(io::Error::other(format!("retained background group limit reached ({MAX_GROUPS})")));
        }
        Ok(())
    }

    /// From here on the registry owns the group: dropping `job` no longer ends it.
    fn add(&mut self, job: &JobObject, record: Record) -> io::Result<()> {
        self.records.push(record);
        self.save()?;
        job.leave_running()
    }

    fn service(&self, owner: &BackgroundOwner, id: &str) -> Option<usize> {
        self.records.iter().position(|r| {
            r.session == owner.session && r.daemon.as_ref().is_some_and(|d| d.status.daemon_id.as_str() == id)
        })
    }

    /// Whether the name is free. A stopped service gives it up together with its log.
    fn discard_stopped(&mut self, owner: &BackgroundOwner, id: &str) -> io::Result<bool> {
        let Some(index) = self.service(owner, id) else { return Ok(true) };
        if self.records[index].group.live()?.is_some() {
            return Ok(false);
        }
        let log = self.records.remove(index).log(&self.dir);
        self.save()?;
        if let Some(log) = log {
            let _ = fs::remove_file(log);
        }
        Ok(true)
    }
}

/// Stop what has outlived its time. The server does this at its start and regularly after it.
pub fn reap_background(root: &Path) -> io::Result<()> {
    let Some(mut registry) = Registry::existing(root)? else { return Ok(()) };
    let followed = registry.follow_members();
    registry.prune(now_unix_ms(), false).and(followed)
}

impl BackgroundOwner {
    fn record(&self, group: platform::Group, expires: i64, daemon: Option<platform::Service>) -> Record {
        Record { group, session: self.session.clone(), expires, daemon }
    }

    /// Hand a running group over to the registry, while the caller still holds the original handles. A group that cannot
    /// be registered is ended: nobody could find it again.
    pub fn retain_child(&self, job: &JobObject, child: &Child) -> io::Result<()> {
        let result = platform::Group::of(job, child).and_then(|group| {
            if group.members.is_empty() {
                return Ok(());
            }
            let mut registry = Registry::open(&self.root)?;
            registry.prune_dead();
            registry.check_room()?;
            registry.add(job, self.record(group, now_unix_ms().saturating_add(TTL_MS), None))
        });
        if result.is_err() {
            let _ = job.terminate(1);
        }
        result
    }

    /// The session has ended: its background groups follow the policy, its services stay.
    pub fn close(&self) -> io::Result<()> {
        match self.policy {
            BackgroundOnSessionEnd::Keep => Ok(()),
            BackgroundOnSessionEnd::Stop => self.end_within(0, |record| record.daemon.is_none()),
            BackgroundOnSessionEnd::StopAfterTtl => self.end_within(CLOSE_TTL_MS, |record| record.daemon.is_none()),
        }
    }

    /// Nobody can stop the services of a deleted session by name any more.
    pub fn delete_session_daemons(&self) -> io::Result<()> {
        self.end_within(0, |record| record.daemon.is_some())
    }

    fn end_within(&self, life_ms: i64, which: impl Fn(&Record) -> bool) -> io::Result<()> {
        let Some(mut registry) = Registry::existing(&self.root)? else { return Ok(()) };
        let now = now_unix_ms();
        let mut found = false;
        for record in registry.records.iter_mut().filter(|r| r.session == self.session && which(r)) {
            record.expires = record.expires.min(now.saturating_add(life_ms));
            found = true;
        }
        if found {
            registry.save()?;
        }
        registry.prune(now, false)
    }

    /// Whether the name is free for a service that belongs to the session.
    pub(crate) fn discard_stopped_daemon(&self, id: &str) -> io::Result<bool> {
        Registry::existing(&self.root)?.map_or(Ok(true), |mut registry| registry.discard_stopped(self, id))
    }

    pub(crate) fn start_daemon(
        &self,
        id: &str,
        cmd: &str,
        opts: &DaemonStartOptions,
        command: Command,
    ) -> Result<DaemonStatus, ToolsError> {
        self.start_for(id, cmd, opts, command, TTL_MS)
    }

    fn start_for(
        &self,
        id: &str,
        cmd: &str,
        opts: &DaemonStartOptions,
        command: Command,
        life_ms: i64,
    ) -> Result<DaemonStatus, ToolsError> {
        let mut registry = Registry::open(&self.root)?;
        registry.prune_dead();
        if !registry.discard_stopped(self, id)? {
            return Err(ToolsError::DaemonAlreadyRunning { id: id.into() });
        }
        registry.check_room()?;
        let job = JobObject::retention_candidate()?;
        let started = now_unix_ms();
        let (mut service, log_name) = platform::Service::new(
            &job,
            DaemonStatus {
                daemon_id: harness_types::DaemonId::new(id),
                job_id: None,
                cmd: cmd.into(),
                state: DaemonState::Running,
                pid: None,
                port: opts.port,
                exit_code: None,
                cleanup_incomplete: false,
                warnings: vec![],
                started_at_ms: started,
                stopped_at_ms: None,
            },
        )?;
        let log_path = registry.dir.join(log_name);
        let log = platform::private_file().append(true).create_new(true).open(&log_path)?;
        let result = (|| {
            let child = platform::spawn_service(command, &job, self.breakaway, log, life_ms)?;
            service.status.pid = Some(child.id());
            let status = service.status.clone();
            let registered = platform::Group::of(&job, &child).and_then(|group| {
                registry.add(&job, self.record(group, started.saturating_add(life_ms), Some(service)))
            });
            if registered.is_err() {
                let _ = job.terminate(1);
            }
            platform::let_go(child);
            registered.map(|()| status)
        })();
        if result.is_err() {
            let _ = fs::remove_file(log_path);
        }
        Ok(result?)
    }

    /// Status and log file of a service of this session; with `stop` it is ended first.
    pub(crate) fn daemon(&self, id: &str, stop: bool) -> io::Result<Option<(DaemonStatus, PathBuf)>> {
        let Some(mut registry) = Registry::existing(&self.root)? else { return Ok(None) };
        let Some(index) = registry.service(self, id) else { return Ok(None) };
        let live = registry.records[index].group.live()?;
        let log = registry.records[index].log(&registry.dir);
        let (Some(log), Some(service)) = (log, registry.records[index].daemon.as_mut()) else { return Ok(None) };
        let mut status = service.status.clone();
        if live.is_some() && !stop {
            return Ok(Some((status, log)));
        }
        status.state = DaemonState::Stopped;
        if stop {
            status.cleanup_incomplete = match live {
                Some(group) => {
                    group.terminate(1)?;
                    !group.wait_until_empty(STOP_LIMIT)
                }
                None => false,
            };
            status.warnings = Vec::from_iter(status.cleanup_incomplete.then(|| STILL_RUNNING.into()));
            status.stopped_at_ms.get_or_insert_with(now_unix_ms);
            service.status = status.clone();
            registry.save()?;
        }
        Ok(Some((status, log)))
    }

    pub(crate) fn list_daemons(&self) -> io::Result<Vec<DaemonStatus>> {
        let Some(registry) = Registry::existing(&self.root)? else { return Ok(Vec::new()) };
        let mut statuses = Vec::new();
        for record in registry.records.iter().filter(|r| r.session == self.session) {
            let Some(service) = &record.daemon else { continue };
            let mut status = service.status.clone();
            match record.group.live() {
                Ok(Some(_)) => {}
                Ok(None) => status.state = DaemonState::Stopped,
                // One damaged record must not hide the others.
                Err(error) => {
                    eprintln!("[background] service {} could not be checked: {error}", status.daemon_id.as_str());
                    continue;
                }
            }
            statuses.push(status);
        }
        Ok(statuses)
    }
}
