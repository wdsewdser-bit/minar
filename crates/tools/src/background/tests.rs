//! The registry and its services on every system. What only one of them can do is in `system`.
use super::*;
use crate::{daemon::DaemonLogsOptions, is_process_alive, BashShell, DaemonManager};
use harness_store::{Store, StoreConfig};
use harness_types::{SessionId, WorkspaceId};
use std::{process::Stdio, time::Instant};

#[cfg(unix)]
#[path = "tests/unix.rs"]
mod system;
#[cfg(windows)]
#[path = "tests/windows.rs"]
mod system;

/// Long enough for a busy machine, and half as long as the programs below run when nothing stops them.
const LIMIT: Duration = Duration::from_secs(30);

fn runs_a_minute() -> Command {
    let (program, args): (_, &[&str]) =
        if cfg!(windows) { ("ping.exe", &["-n", "60", "127.0.0.1"]) } else { ("sleep", &["60"]) };
    let mut command = harness_process::command(program);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + LIMIT;
    while !check() {
        assert!(Instant::now() < end, "still waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The data directory of a test. The groups that are registered in it end with the test.
struct Data(tempfile::TempDir);

impl Data {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn owner(&self, session: &str) -> BackgroundOwner {
        BackgroundOwner {
            root: self.root().into(),
            session: session.into(),
            policy: Default::default(),
            breakaway: false,
        }
    }
    fn records(&self) -> Vec<Record> {
        Registry::open(self.root()).unwrap().records
    }
    fn edit(&self, change: impl FnOnce(&mut Vec<Record>)) {
        let mut registry = Registry::open(self.root()).unwrap();
        change(&mut registry.records);
        registry.save().unwrap();
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        let Ok(Some(registry)) = Registry::existing(self.root()) else { return };
        for record in &registry.records {
            if let Ok(Some(group)) = record.group.live() {
                let _ = group.terminate(1);
                group.wait_until_empty(LIMIT);
            }
        }
    }
}

/// The first process of a group. It ends with the test, whatever has become of its record.
struct Group(Child);

impl Group {
    fn start(job: &JobObject) -> Self {
        Self(crate::spawn_in_job(&mut runs_a_minute(), job).unwrap())
    }
    fn registered(owner: &BackgroundOwner) -> Self {
        let job = JobObject::retention_candidate().unwrap();
        let group = Self::start(&job);
        owner.retain_child(&job, &group.0).unwrap();
        group
    }
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
    fn ends(&mut self) -> bool {
        crate::process_tree::bounded_wait_child(&mut self.0, Instant::now() + LIMIT).is_some()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_finished_shell_returns_while_its_background_program_holds_the_pipes() {
    let data = Data::new();
    let mut owner = data.owner("a");
    let mut shell = harness_process::command(if cfg!(windows) { "cmd.exe" } else { "sh" });
    shell.args(if cfg!(windows) {
        ["/d", "/c", "start /b ping.exe -n 60 127.0.0.1 & echo shell-result"].as_slice()
    } else {
        ["-c", "sleep 60 & echo shell-result"].as_slice()
    });
    let config =
        crate::ProcessTreeRunConfig { background: Some(owner.clone()), timeout: LIMIT * 2, ..Default::default() };
    let out = crate::run_command_in_job(shell, config, &crate::CancelToken::new(), None).unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert!(out.stdout.text.contains("shell-result"), "{out:?}");
    assert!(Duration::from_millis(out.duration_ms) < LIMIT, "{out:?}");
    let records = data.records();
    assert_eq!(records.len(), 1, "{out:?}");
    let group = records[0].group.live().unwrap().expect("the program runs on");
    owner.policy = BackgroundOnSessionEnd::Stop;
    owner.close().unwrap();
    assert!(group.wait_until_empty(LIMIT));
}

#[test]
fn the_end_of_a_session_follows_the_policy_and_spares_other_sessions() {
    let data = Data::new();
    let mut owner = data.owner("ends");
    let begin = now_ms();
    let (mut kept, mut other) = (Group::registered(&owner), Group::registered(&data.owner("goes on")));
    let expires = || data.records().iter().find(|r| r.session == "ends").unwrap().expires;
    owner.close().unwrap();
    assert!(kept.runs() && expires() >= begin + TTL_MS, "keeping is the default");

    owner.policy = BackgroundOnSessionEnd::StopAfterTtl;
    let closed = now_ms();
    owner.close().unwrap();
    assert!(kept.runs() && (closed + CLOSE_TTL_MS..=now_ms() + CLOSE_TTL_MS).contains(&expires()));
    Registry::open(data.root()).unwrap().prune(now_ms() + CLOSE_TTL_MS, false).unwrap();
    assert!(kept.ends());

    let mut stopped = Group::registered(&owner);
    owner.policy = BackgroundOnSessionEnd::Stop;
    owner.close().unwrap();
    assert!(stopped.ends() && other.runs());
    assert_eq!(data.records().len(), 1);
}

#[test]
fn a_sweep_ends_what_has_expired_in_its_own_registry_and_nothing_else() {
    let (data, elsewhere) = (Data::new(), Data::new());
    let mut expired = Group::registered(&data.owner("a"));
    let mut fresh = Group::registered(&data.owner("a"));
    let mut foreign = Group::registered(&elsewhere.owner("a"));
    let job = JobObject::retention_candidate().unwrap();
    let mut unregistered = Group::start(&job);
    for data in [&data, &elsewhere] {
        data.edit(|records| records[0].expires = 0);
    }
    reap_background(data.root()).unwrap();
    assert!(expired.ends());
    assert!(fresh.runs() && foreign.runs() && unregistered.runs());
    assert_eq!(data.records().len(), 1);
}

#[test]
fn a_group_over_the_limit_is_refused_and_ended() {
    let data = Data::new();
    let mut first = Group::registered(&data.owner("a"));
    data.edit(|records| records.resize(MAX_GROUPS, records[0].clone()));
    let job = JobObject::retention_candidate().unwrap();
    let mut refused = Group::start(&job);
    let error = data.owner("b").retain_child(&job, &refused.0).unwrap_err();
    assert!(error.to_string().contains("limit"), "{error}");
    assert!(refused.ends() && first.runs());
    assert_eq!(data.records().len(), MAX_GROUPS);

    first.0.kill().unwrap();
    assert!(first.ends());
    data.owner("b").start_daemon("web", "", &options(true), runs_a_minute()).expect("what has ended takes no room");
    assert_eq!(data.records().len(), 1);
}

#[test]
fn a_record_that_cannot_be_checked_keeps_its_group_and_blocks_no_other() {
    let data = Data::new();
    let mut doubtful = Group::registered(&data.owner("a"));
    data.edit(|records| {
        records[0].group.damage();
        records[0].expires = 0;
    });
    let mut next = Group::registered(&data.owner("b"));
    data.owner("b").start_daemon("service", "", &options(true), runs_a_minute()).unwrap();
    assert_eq!(reap_background(data.root()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(data.records().len(), 3);
    assert!(doubtful.runs() && next.runs());
}

#[test]
fn deleting_a_session_ends_its_services_and_nothing_else() {
    let data = Data::new();
    data.owner("deleted").delete_session_daemons().unwrap();
    assert!(!data.root().join(DIR).exists(), "looking for services creates no registry");
    let service = |session: &str| {
        data.owner(session).start_daemon("web", "", &options(true), runs_a_minute()).unwrap().pid.unwrap()
    };
    let mut shell = Group::registered(&data.owner("deleted"));
    let (deleted, other) = (service("deleted"), service("other"));
    data.owner("deleted").delete_session_daemons().unwrap();
    wait_for("the end of the service", || !is_process_alive(deleted));
    assert!(is_process_alive(other) && shell.runs());
    assert!(data.owner("deleted").list_daemons().unwrap().is_empty());
    assert_eq!(data.owner("other").list_daemons().unwrap().len(), 1);
}

/// During an update a server and a keeper of two versions write one registry.
#[test]
fn records_of_older_versions_are_read_and_written_in_the_same_form() {
    let old: serde_json::Value = serde_json::from_str(system::OLD_RECORDS).unwrap();
    let records: Vec<Record> = serde_json::from_value(old.clone()).unwrap();
    assert!(records[0].daemon.is_none() && records[1].daemon.is_some());
    assert_eq!(serde_json::to_value(&records).unwrap(), old);
}

/// Notes its start, writes to both streams and runs for a minute.
const SERVICE: &str = if cfg!(windows) {
    "echo x>>starts & echo ready & echo message>&2 & ping -n 60 127.0.0.1 >nul"
} else {
    "echo x >>starts; echo ready; echo message >&2; sleep 60"
};

fn options(persist: bool) -> DaemonStartOptions {
    let shell = if cfg!(windows) { BashShell::Cmd } else { BashShell::default() };
    DaemonStartOptions { persist, shell, ..Default::default() }
}

struct Managers {
    store: Store,
    work: tempfile::TempDir,
    // Last, so that the store is closed before its directory goes.
    data: Data,
}

impl Managers {
    fn new() -> Self {
        let data = Data::new();
        let store = Store::open(StoreConfig::new(data.root())).unwrap();
        Self { store, work: tempfile::tempdir().unwrap(), data }
    }
    fn manager(&self, session: Option<&str>) -> DaemonManager {
        let manager = DaemonManager::new(self.work.path(), Some(self.store.clone()));
        if let Some(session) = session {
            manager.attach_session(WorkspaceId::new("ws"), SessionId::new(session), None);
        }
        manager
    }
}

#[test]
fn a_service_outlives_its_manager_belongs_to_its_session_and_starts_once() {
    let all = Managers::new();
    let name = "web";
    let refused = all.manager(None).start(name, "exit 1", options(true));
    assert!(matches!(refused, Err(ToolsError::CapabilityUnsupported(_))), "{refused:?}");
    let first = all.manager(Some("own"));
    let status = first.start(name, SERVICE, options(true)).unwrap();
    let pid = status.pid.unwrap();
    for persist in [true, false] {
        let second = first.start(name, "exit 1", options(persist));
        assert!(matches!(second, Err(ToolsError::DaemonAlreadyRunning { .. })), "{second:?}");
    }
    let handoff = first.detach_for_handoff().unwrap();
    drop(first);
    let owner = BackgroundOwner { policy: BackgroundOnSessionEnd::Stop, ..all.data.owner("own") };
    owner.close().unwrap();
    assert!(is_process_alive(pid));
    // Two servers on one data directory know of each other's services only by the registry.
    let again = owner.start_daemon(name, "exit 1", &options(true), runs_a_minute());
    assert!(matches!(again, Err(ToolsError::DaemonAlreadyRunning { .. })), "{again:?}");

    let stranger = all.manager(Some("other"));
    assert!(stranger.list().is_empty());
    assert!(matches!(stranger.stop(name), Err(ToolsError::DaemonNotFound { .. })));

    let next = all.manager(Some("own"));
    next.attach_after_go(handoff).unwrap();
    assert_eq!(next.list(), vec![status]);
    let log = || next.logs(name, Default::default()).unwrap().text;
    wait_for("the output", || log().contains("ready") && log().contains("message"));
    let path = owner.daemon(name, false).unwrap().unwrap().1;
    let stopped = next.stop(name).unwrap();
    assert!(stopped.state == DaemonState::Stopped && !stopped.cleanup_incomplete, "{stopped:?}");
    assert!(stopped.stopped_at_ms.is_some());
    assert!(!is_process_alive(pid));
    assert_eq!(next.status(name).unwrap(), stopped);
    assert!(log().contains("ready"), "the log stays until the name is used again");
    assert_eq!(fs::read_to_string(all.work.path().join("starts")).unwrap().trim(), "x");

    // A daemon of the session takes the name over, but neither the lifetime nor the log.
    let replacement = next.start(name, SERVICE, options(false)).unwrap();
    assert!(!path.exists());
    assert_eq!(next.list(), vec![replacement.clone()]);
    next.stop(name).unwrap();
    assert!(!is_process_alive(replacement.pid.unwrap()));
}

#[test]
fn of_two_starts_with_one_name_one_wins_whatever_their_kind() {
    let all = Managers::new();
    let manager = all.manager(Some("own"));
    let gate = std::sync::Barrier::new(2);
    let start = |persist| {
        gate.wait();
        manager.start("single", SERVICE, options(persist))
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| start(true));
        let b = start(false);
        (a.join().unwrap(), b)
    });
    let (started, refused) = if a.is_ok() { (a, b) } else { (b, a) };
    assert!(matches!(refused, Err(ToolsError::DaemonAlreadyRunning { .. })), "{refused:?}");
    assert_eq!(manager.stop("single").unwrap().state, DaemonState::Stopped);
    assert!(!is_process_alive(started.unwrap().pid.unwrap()));
    let next = manager.start("single", SERVICE, options(true)).unwrap();
    assert_eq!(manager.list(), vec![next]);
    manager.stop("single").unwrap();
}

#[test]
fn a_manager_that_finds_a_running_service_goes_on_trimming_its_log() {
    let all = Managers::new();
    drop(all.manager(Some("own")).start("tail", SERVICE, options(true)).unwrap());
    let (_, log) = all.data.owner("own").daemon("tail", false).unwrap().unwrap();
    // The first manager must be the one that is gone.
    std::thread::sleep(Duration::from_millis(350));
    OpenOptions::new().write(true).open(&log).unwrap().set_len(9 * 1024 * 1024).unwrap();
    let next = all.manager(Some("own"));
    wait_for("the shorter log", || fs::metadata(&log).unwrap().len() <= 256 * 1024);
    next.stop("tail").unwrap();
}

#[test]
fn the_log_of_a_service_is_shown_as_whole_lines() {
    let all = Managers::new();
    let manager = all.manager(Some("own"));
    manager.start("log", SERVICE, options(true)).unwrap();
    let (_, path) = all.data.owner("own").daemon("log", false).unwrap().unwrap();
    manager.stop("log").unwrap();
    let show = |text: String| {
        fs::write(&path, text).unwrap();
        manager.logs("log", DaemonLogsOptions { lines: Some(1000) }).unwrap()
    };
    let short = show("first\r\nsecond\r\n".into());
    assert_eq!((short.text.as_str(), short.total_lines, short.dropped_lines), ("first\nsecond", 2, 0));
    assert!(!short.truncated);

    let line = |n: usize| format!("{n:03} {}", "é".repeat(500));
    let long = show((0..200).map(|n| line(n) + "\r\n").collect());
    let shown = long.lines.len();
    assert!(shown > 100 && long.truncated, "{shown}");
    assert_eq!((long.total_lines, long.dropped_lines), (shown as u64 + 1, 1));
    assert_eq!(long.text, (200 - shown..200).map(line).collect::<Vec<_>>().join("\n"));

    let one_line = show("x".to_owned() + &"é".repeat(100_000));
    assert!(one_line.lines.iter().all(|line| line.text.chars().all(|c| c == 'é')), "whole characters");
}
