//! Windows: a group is a named Job Object. The random name alone is no proof, a registered member has to vouch for it.
use super::*;
use crate::windows_process::{process_creation_time, spawn_in_job_with_breakaway};
use std::{os::windows::io::AsRawHandle, process::Stdio, time::Instant};

pub(super) const REGISTRY: &str = "jobs.json";
const JOB_PREFIX: &str = "Local\\Minar.Background.";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Group {
    pub(super) name: String,
    pub(super) pid: u32,
    pub(super) created: u64,
    #[serde(default)]
    pub(super) members: Vec<(u32, u64)>,
}

/// `None`: not a name that this program gives, for example from a damaged registry.
fn log_name(job_name: &str) -> Option<String> {
    let id = job_name.strip_prefix(JOB_PREFIX)?;
    (id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("{id}.log"))
}

impl Group {
    pub(super) fn of(job: &JobObject, child: &Child) -> io::Result<Self> {
        let created = process_creation_time(child.as_raw_handle() as usize)?;
        // A process on its way out still counts as active but takes no new handle.
        let deadline = Instant::now() + Duration::from_secs(1);
        let members = loop {
            let members = job.pin_to_members(&[])?;
            if !members.is_empty() || job.active_process_count()? == 0 {
                break members;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("no live member could retain the background Job identity"));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        Ok(Self { name: job.retention_name()?.to_owned(), pid: child.id(), created, members })
    }

    /// The group while it runs, `None` once it has ended. An error allows no conclusion and no signal.
    pub(super) fn live(&self) -> io::Result<Option<JobObject>> {
        if log_name(&self.name).is_none() || self.pid == 0 || self.created == 0 {
            return Err(invalid("invalid background Job identity"));
        }
        let Some(job) = JobObject::open_retained(&self.name)? else { return Ok(None) };
        if job.active_process_count()? == 0 {
            return Ok(None);
        }
        // A number that a later process of the group has now says nothing: the others can still vouch.
        let vouches = |(pid, created)| matches!(job.matches_member_start(pid, created), Ok(Some(true)));
        if vouches((self.pid, self.created)) || self.members.iter().copied().any(vouches) {
            return Ok(Some(job));
        }
        Err(invalid("background Job has no verifiable registered member"))
    }

    pub(super) fn follow_members(&mut self) -> bool {
        let Ok(Some(job)) = self.live() else { return false };
        let Ok(members) = job.pin_to_members(&self.members) else { return false };
        if members.is_empty() || members == self.members {
            return false;
        }
        // An exited PID can come back as an unrelated process that nobody may inspect.
        if !members.contains(&(self.pid, self.created)) {
            (self.pid, self.created) = members[0];
        }
        self.members = members;
        true
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Service {
    #[serde(flatten)]
    pub(super) status: DaemonStatus,
}

impl Service {
    /// The service and the name of its log.
    pub(super) fn new(job: &JobObject, status: DaemonStatus) -> io::Result<(Self, String)> {
        let log = log_name(job.retention_name()?).ok_or_else(|| invalid("invalid background Job identity"))?;
        Ok((Self { status }, log))
    }

    pub(super) fn log_name(&self, group: &Group) -> Option<String> {
        log_name(&group.name)
    }
}

/// The registry ends the service when its time is over; no process of its own watches the clock.
pub(super) fn spawn_service(
    mut command: Command,
    job: &JobObject,
    breakaway: bool,
    log: File,
    _life_ms: i64,
) -> io::Result<Child> {
    command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    spawn_in_job_with_breakaway(&mut command, job, breakaway)
}

pub(super) fn let_go(child: Child) {
    drop(child);
}

/// The data directory belongs to the user, and files in it inherit that.
pub(super) fn private_file() -> OpenOptions {
    OpenOptions::new()
}
