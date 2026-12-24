//! Linux registry for isolated shell sessions. A numeric PGID alone is not an identity.
use super::{BackgroundOnSessionEnd, BackgroundOwner, CLOSE_TTL_MS, MAX_GROUPS, TTL_MS};
use crate::jobs::now_unix_ms;
use crate::windows_process::kill_background_group;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[path = "linux_daemon.rs"]
mod linux_daemon;

use linux_daemon::DaemonReceipt;

const REGISTRY: &str = "jobs-linux.json";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Member {
    pid: u32,
    start: u64,
}

pub(crate) struct ProcStat {
    group: u32,
    session: u32,
    pub(crate) start: u64,
    pub(crate) live: bool,
}

pub(crate) fn read_stat(pid: u32) -> io::Result<ProcStat> {
    let bytes = fs::read(format!("/proc/{pid}/stat"))?;
    parse_stat(&bytes).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid /proc stat"))
}

fn parse_stat(bytes: &[u8]) -> Option<ProcStat> {
    // comm may contain spaces, unbalanced parentheses, and even non-UTF-8 bytes.
    let tail = std::str::from_utf8(&bytes[bytes.iter().rposition(|&b| b == b')')? + 1..]).ok()?;
    let mut fields = tail.split_whitespace();
    let live = !matches!(fields.next()?, "Z" | "X" | "x");
    let group = fields.nth(1)?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let start = fields.nth(15)?.parse().ok()?;
    Some(ProcStat { group, session, start, live })
}

pub(crate) fn group_members(pgid: u32, isolated: bool) -> io::Result<Vec<Member>> {
    let mut members = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue };
        let Ok(stat) = read_stat(pid) else { continue };
        // spawn_in_job uses setsid: the original PID is both the session ID and the PGID.
        if stat.live && stat.group == pgid && (!isolated || stat.session == pgid) {
            members.push(Member { pid, start: stat.start });
        }
    }
    Ok(members)
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned())
}

#[derive(Serialize, Deserialize)]
struct Record {
    group: Member,
    members: Vec<Member>,
    boot_id: String,
    session: String,
    expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon: Option<DaemonReceipt>,
}

impl Record {
    /// Whether the registered group still runs. Only `true` permits a signal.
    ///
    /// The kernel hands out a PID again only when no process uses it any more as its PID, group or session. So a
    /// leader with another start time proves that the registered group has ended: the record is stale, not damaged,
    /// and must not keep its service from being started again.
    fn is_live(&self, boot: &str) -> io::Result<bool> {
        let pgid = self.group.pid;
        if pgid <= 1 || i32::try_from(pgid).is_err() || self.members.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid background group identity"));
        }
        // /proc start times are relative to boot, not wall time.
        if self.boot_id != boot {
            return Ok(false);
        }
        let live = group_members(pgid, true)?;
        if live.is_empty() {
            return Ok(false);
        }
        let mut verified = false;
        for saved in std::iter::once(&self.group).chain(&self.members) {
            if let Some(current) = live.iter().find(|m| m.pid == saved.pid) {
                if current.start != saved.start {
                    // A reused leader is another group. Other members come and go.
                    if saved.pid == pgid {
                        return Ok(false);
                    }
                    continue;
                }
                verified = true;
            }
        }
        // Never signal an unrelated group. A successful scan with no match is stale.
        Ok(verified)
    }
}

struct Registry {
    dir: PathBuf,
    _lock: File,
    boot_id: String,
    records: Vec<Record>,
}

impl Registry {
    fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join("background-jobs");
        fs::create_dir_all(&dir)?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("lock"))?;
        lock.lock()?;
        let records = crate::process_guard::load_records(&dir.join(REGISTRY))?;
        Ok(Self { dir, _lock: lock, boot_id: boot_id()?, records })
    }

    fn save(&self) -> io::Result<()> {
        let temp = self.dir.join("jobs-linux.tmp");
        let mut file = OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&temp)?;
        // A stale pre-upgrade temporary file might have been created with a broader umask.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut file, &self.records)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(temp, self.dir.join(REGISTRY))
    }

    fn prune(&mut self, now: i64, include_dead: bool) -> io::Result<()> {
        let mut first_error = None;
        let before = self.records.len();
        let mut remove_logs = Vec::new();
        self.records.retain(|record| {
            let expired = record.expires <= now;
            // Stopped daemons still provide logs and status until expiry or same-id replacement.
            if !expired && (!include_dead || record.daemon.is_some()) {
                return true;
            }
            let result = match record.is_live(&self.boot_id) {
                Ok(false) => Ok(false),
                Ok(true) if expired => kill_background_group(record.group.pid).map(|()| false),
                other => other,
            };
            if let (Ok(false), Some(receipt)) = (&result, &record.daemon) {
                remove_logs.push(receipt.log_path(&self.dir));
            }
            result.unwrap_or_else(|error| {
                first_error.get_or_insert(error);
                true
            })
        });
        if self.records.len() != before {
            self.save()?;
            for path in remove_logs {
                let _ = fs::remove_file(path);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Make room for a new record. One that cannot be checked waits for the regular sweep;
    /// it says nothing about the group being added.
    fn prune_dead(&mut self, now: i64) {
        if let Err(error) = self.prune(now, true) {
            eprintln!("[background] skipped a group that could not be checked: {error}");
        }
    }
}

pub fn reap_background(root: &Path) -> io::Result<()> {
    if !root.join("background-jobs").join(REGISTRY).is_file() {
        return Ok(());
    }
    Registry::open(root)?.prune(now_unix_ms(), false)
}

impl BackgroundOwner {
    /// Transfer the process group owned by the keeper, even after its leader has exited.
    pub fn retain_child(&self, job: &crate::JobObject, child: &std::process::Child) -> io::Result<()> {
        job.retain_background(self, child.id())
    }

    pub(crate) fn retain_group(&self, pgid: u32, start: u64) -> io::Result<()> {
        let members = group_members(pgid, true)?;
        if members.is_empty() {
            return Ok(());
        }
        let mut registry = Registry::open(&self.root)?;
        let now = now_unix_ms();
        registry.prune_dead(now);
        if registry.records.len() >= MAX_GROUPS {
            return Err(io::Error::other("retained background group limit reached (64)"));
        }
        let record = Record {
            group: Member { pid: pgid, start },
            members,
            boot_id: registry.boot_id.clone(),
            session: self.session.clone(),
            expires: now.saturating_add(TTL_MS),
            daemon: None,
        };
        if record.is_live(&registry.boot_id)? {
            registry.records.push(record);
            registry.save()?;
        }
        Ok(())
    }

    pub fn close(&self) -> io::Result<()> {
        if self.policy == BackgroundOnSessionEnd::Keep || !self.root.join("background-jobs").join(REGISTRY).is_file() {
            return Ok(());
        }
        let mut registry = Registry::open(&self.root)?;
        let now = now_unix_ms();
        let expires = now.saturating_add(match self.policy {
            BackgroundOnSessionEnd::Stop => 0,
            BackgroundOnSessionEnd::StopAfterTtl => CLOSE_TTL_MS,
            BackgroundOnSessionEnd::Keep => unreachable!(),
        });
        for record in registry.records.iter_mut().filter(|r| r.session == self.session && r.daemon.is_none()) {
            record.expires = record.expires.min(expires);
        }
        registry.save()?;
        registry.prune(now, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{is_process_alive, spawn_in_job, JobObject};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    struct Group(JobObject, Child);

    impl Group {
        fn new() -> Self {
            let job = JobObject::retention_candidate().unwrap();
            let child = spawn_in_job(
                Command::new("sleep").arg("30").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()),
                &job,
            )
            .unwrap();
            Self(job, child)
        }

        fn retain(&self, owner: &BackgroundOwner) {
            owner.retain_child(&self.0, &self.1).unwrap();
        }

        fn live(&self) -> bool {
            is_process_alive(self.1.id())
        }
        fn stopped(&self) -> bool {
            self.stopped_within(Duration::from_secs(30))
        }
        fn stopped_within(&self, limit: Duration) -> bool {
            self.0.wait_until_empty(limit)
        }
    }

    impl Record {
        /// The record of a group that ended before its PID went to the process that has it now.
        pub(super) fn as_if_pid_was_reused(&mut self) {
            let pid = self.group.pid;
            for member in std::iter::once(&mut self.group).chain(&mut self.members).filter(|m| m.pid == pid) {
                member.start -= 1;
            }
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            let _ = self.0.terminate(1);
            let _ = self.1.wait();
        }
    }

    fn owner(root: &Path, session: &str, policy: BackgroundOnSessionEnd) -> BackgroundOwner {
        BackgroundOwner { root: root.to_owned(), session: session.to_owned(), policy, breakaway: false }
    }

    #[test]
    fn background_proc_stat_parses_start_time_after_arbitrary_comm() {
        let stat = parse_stat(b"42 (space ) ( \xff) S 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 9876 0").unwrap();
        assert_eq!((stat.group, stat.session, stat.start, stat.live), (42, 42, 9876, true));
    }

    #[test]
    fn background_close_keeps_by_default_and_scopes_stop_and_ttl_to_session() {
        let root = tempfile::tempdir().unwrap();
        let keep = owner(root.path(), "first", BackgroundOnSessionEnd::default());
        let stop = owner(root.path(), "second", BackgroundOnSessionEnd::Stop);
        let a = Group::new();
        let b = Group::new();
        let before = now_unix_ms();
        a.retain(&keep);
        b.retain(&stop);
        keep.close().unwrap();
        stop.close().unwrap();
        assert!(b.stopped() && a.live());
        {
            let registry = Registry::open(root.path()).unwrap();
            assert_eq!(registry.records.len(), 1);
            assert!(registry.records[0].expires >= before + TTL_MS);
        }
        let ttl = BackgroundOwner { policy: BackgroundOnSessionEnd::StopAfterTtl, ..keep };
        let before_close = now_unix_ms();
        ttl.close().unwrap();
        assert!(a.live());
        {
            let mut registry = Registry::open(root.path()).unwrap();
            let expires = &mut registry.records[0].expires;
            assert!((before_close + CLOSE_TTL_MS..=now_unix_ms() + CLOSE_TTL_MS).contains(expires));
            *expires = before_close - 1;
            registry.save().unwrap();
        }
        reap_background(root.path()).unwrap();
        assert!(a.stopped());
    }

    #[test]
    fn background_reaper_only_kills_expired_groups_in_its_own_registry_with_matching_start_time() {
        let root = tempfile::tempdir().unwrap();
        let other_root = tempfile::tempdir().unwrap();
        let a = Group::new();
        let b = Group::new();
        let unregistered = Group::new();
        a.retain(&owner(root.path(), "session", Default::default()));
        b.retain(&owner(other_root.path(), "session", Default::default()));
        let original = {
            let mut registry = Registry::open(root.path()).unwrap();
            registry.records[0].expires = 0;
            let original = serde_json::to_vec(&registry.records[0]).unwrap();
            registry.records[0].as_if_pid_was_reused();
            registry.save().unwrap();
            original
        };
        // The PID belongs to somebody else now: the record goes, the process stays.
        reap_background(root.path()).unwrap();
        assert!(!a.stopped_within(Duration::from_millis(300)) && a.live());
        {
            let mut registry = Registry::open(root.path()).unwrap();
            assert!(registry.records.is_empty());
            registry.records.push(serde_json::from_slice(&original).unwrap());
            registry.save().unwrap();
        }
        {
            let mut registry = Registry::open(other_root.path()).unwrap();
            registry.records[0].expires = 0;
            registry.save().unwrap();
        }
        reap_background(root.path()).unwrap();
        assert!(a.stopped() && b.live() && unregistered.live());
    }

    #[test]
    fn background_record_that_cannot_be_checked_does_not_block_other_registrations() {
        let root = tempfile::tempdir().unwrap();
        let a = Group::new();
        let b = Group::new();
        a.retain(&owner(root.path(), "first", Default::default()));
        {
            let mut registry = Registry::open(root.path()).unwrap();
            registry.records[0].members.clear();
            registry.save().unwrap();
        }
        b.retain(&owner(root.path(), "second", Default::default()));
        assert_eq!(Registry::open(root.path()).unwrap().records.len(), 2);
        assert!(a.live() && b.live());
    }

    #[test]
    fn background_registry_limits_retained_groups_per_data_root() {
        let root = tempfile::tempdir().unwrap();
        let owner = owner(root.path(), "session", Default::default());
        let a = Group::new();
        let b = Group::new();
        a.retain(&owner);
        {
            let mut registry = Registry::open(root.path()).unwrap();
            // Exercise the limit without spawning 64 helpers.
            let existing = serde_json::to_vec(&registry.records[0]).unwrap();
            registry.records.resize_with(MAX_GROUPS, || serde_json::from_slice(&existing).unwrap());
            registry.save().unwrap();
        }
        assert!(owner.retain_child(&b.0, &b.1).unwrap_err().to_string().contains("limit"));
        assert_eq!(Registry::open(root.path()).unwrap().records.len(), MAX_GROUPS);
    }
}
