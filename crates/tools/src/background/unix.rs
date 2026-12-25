//! Linux and macOS: a group is a process group in a session of its own. The system uses such a number again some day, so
//! the start times of its processes belong to the identity.
use super::*;
use std::{
    ffi::OsStr,
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
};

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod system;

pub(crate) use system::read_stat;
pub(super) use system::REGISTRY;

pub(crate) struct ProcStat {
    group: u32,
    session: u32,
    pub(crate) start: u64,
    pub(crate) live: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pub(crate) pid: u32,
    pub(crate) start: u64,
}

/// The processes of a group that still run. `isolated`: only if they are in the session of the same number, as every
/// group is that `spawn_in_job` starts.
pub(crate) fn group_members(pgid: u32, isolated: bool) -> io::Result<Vec<Member>> {
    let mut members = Vec::new();
    for pid in system::candidates(pgid)? {
        let Ok(stat) = read_stat(pid) else { continue };
        if stat.live && stat.group == pgid && (!isolated || stat.session == pgid) {
            members.push(Member { pid, start: stat.start });
        }
    }
    Ok(members)
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Group {
    #[serde(rename = "group")]
    pub(super) leader: Member,
    pub(super) members: Vec<Member>,
    pub(super) boot_id: String,
}

impl Group {
    pub(super) fn of(job: &JobObject, child: &Child) -> io::Result<Self> {
        let leader = job.leader().filter(|leader| leader.pid == child.id());
        let leader = leader.ok_or_else(|| invalid("missing background group identity"))?;
        Ok(Self { leader, members: group_members(leader.pid, true)?, boot_id: system::boot_id()? })
    }

    /// The group while it runs, `None` once it has ended. An error allows no conclusion and no signal.
    ///
    /// The system hands out a number again only when no process uses it any more as its PID, group or session. So a
    /// leader with another start time proves that the registered group has ended: the record is stale, not damaged, and
    /// must not keep its service from being started again.
    pub(super) fn live(&self) -> io::Result<Option<JobObject>> {
        let pgid = i32::try_from(self.leader.pid).ok().filter(|&pgid| pgid > 1);
        let pgid = pgid.ok_or_else(|| invalid("invalid background group identity"))?;
        if self.boot_id != system::boot_id()? {
            return Ok(None);
        }
        let now = group_members(self.leader.pid, true)?;
        let leader_replaced = now.iter().any(|m| m.pid == self.leader.pid && m.start != self.leader.start);
        let known = |member: &Member| *member == self.leader || self.members.contains(member);
        Ok((!leader_replaced && now.iter().any(known)).then(|| JobObject::existing(pgid)))
    }

    pub(super) fn follow_members(&mut self) -> bool {
        let Ok(Some(_)) = self.live() else { return false };
        let Ok(members) = group_members(self.leader.pid, true) else { return false };
        if members.is_empty() || members == self.members {
            return false;
        }
        self.members = members;
        true
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Service {
    pub(super) status: DaemonStatus,
    log_id: u64,
}

impl Service {
    /// The service and the name of its log.
    pub(super) fn new(_job: &JobObject, status: DaemonStatus) -> io::Result<(Self, String)> {
        let mut bytes = [0u8; 8];
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let log_id = u64::from_le_bytes(bytes);
        Ok((Self { status, log_id }, format!("daemon-{log_id:016x}.log")))
    }

    pub(super) fn log_name(&self, _group: &Group) -> Option<String> {
        Some(format!("daemon-{:016x}.log", self.log_id))
    }
}

/// Leads the group of a service and lives as long as any process of it, so that the group can always be identified, and
/// ends all of it when its time is over, also when no other part of Minar runs.
///
/// Descriptor 9 is a pipe that every process of the service holds open; `cat` waits for its end on descriptor 8. The
/// service is `"$@"`: its text is never put into the script.
const SUPERVISOR: &str = r#"exec 8<&0 9>&1 </dev/null >&2
trap 'kill -s KILL -- "-$$"' ALRM HUP INT TERM
"$@" 8<&- &
cat <&8 >/dev/null 2>&1 9>&- &
exec 8<&- 9>&-
wait"#;

pub(super) fn supervised(shell: &OsStr, service: &Command, seconds: u32) -> io::Result<Command> {
    extern "C" {
        fn alarm(seconds: std::ffi::c_uint) -> std::ffi::c_uint;
    }
    let (end, held) = io::pipe()?;
    let mut command = harness_process::command(shell);
    command.args(["-c", SUPERVISOR, "minar-service"]).arg(service.get_program()).args(service.get_args());
    command.stdin(end).stdout(held);
    if let Some(cwd) = service.get_current_dir() {
        command.current_dir(cwd);
    }
    for (name, value) in service.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    // SAFETY: alarm is async-signal-safe. The timer survives exec and is not inherited by child processes.
    unsafe {
        command.pre_exec(move || {
            alarm(seconds);
            Ok(())
        })
    };
    Ok(command)
}

pub(super) fn spawn_service(
    command: Command,
    job: &JobObject,
    _breakaway: bool,
    log: File,
    life_ms: i64,
) -> io::Result<Child> {
    let seconds = u32::try_from(life_ms / 1000).unwrap_or(u32::MAX).max(1);
    // The command holds both ends of the pipe until it is dropped here.
    crate::spawn_in_job(supervised("/bin/sh".as_ref(), &command, seconds)?.stderr(log), job)
}

/// Somebody has to ask for the exit status, or the process stays as a zombie until this one ends.
pub(super) fn let_go(mut child: Child) {
    let _ = std::thread::Builder::new().name("daemon-wait".into()).spawn(move || child.wait());
}

/// Command lines and logs of services are for the user alone.
pub(super) fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.mode(0o600);
    options
}
