use super::*;
use std::os::unix::fs::PermissionsExt;

pub(super) const OLD_RECORDS: &str = r#"[
    {"group": {"pid": 7, "start": 8}, "members": [{"pid": 7, "start": 8}], "boot_id": "b", "session": "s", "expires": 9},
    {"group": {"pid": 7, "start": 8}, "members": [], "boot_id": "b", "session": "s", "expires": 9, "daemon": {
        "log_id": 18446744073709551615, "status": {
        "daemon_id": "web", "cmd": "npm start", "state": "running", "pid": 7, "port": 3000,
        "cleanup_incomplete": false, "warnings": ["an old one"], "started_at_ms": 1766600000000}}}]"#;

impl platform::Group {
    /// Not the number of a group: nothing can be said about it.
    pub(super) fn damage(&mut self) {
        self.leader.pid = 0;
    }

    /// The record of a group that ended before its number went to the process that has it now.
    fn age(&mut self) {
        let pid = self.leader.pid;
        for member in std::iter::once(&mut self.leader).chain(&mut self.members).filter(|m| m.pid == pid) {
            member.start -= 1;
        }
    }
}

/// A signal needs a moment to end its process.
fn signals_arrive() {
    std::thread::sleep(Duration::from_millis(300));
}

fn send(signal: &str, pid: u32) {
    let script = ["-c", "kill -s \"$0\" \"$1\"", signal, &pid.to_string()];
    assert!(harness_process::command("sh").args(script).status().unwrap().success());
}

#[test]
fn a_group_whose_number_another_process_has_now_is_forgotten_without_a_signal() {
    let data = Data::new();
    let mut stranger = Group::registered(&data.owner("a"));
    let original = Record { expires: 0, ..data.records().remove(0) };
    data.edit(|records| {
        records[0].expires = 0;
        records[0].group.age();
    });
    reap_background(data.root()).unwrap();
    signals_arrive();
    assert!(data.records().is_empty() && stranger.runs());
    data.edit(|records| records.push(original));
    reap_background(data.root()).unwrap();
    assert!(stranger.ends());
}

#[test]
fn a_service_whose_number_another_process_has_now_counts_as_stopped_and_sends_no_signal() {
    let data = Data::new();
    let owner = data.owner("a");
    let start = || owner.start_daemon("web", "", &options(true), runs_a_minute()).unwrap().pid.unwrap();
    let stranger = start();
    data.edit(|records| records[0].group.age());
    // Every call that may send a signal.
    assert_eq!(owner.list_daemons().unwrap()[0].state, DaemonState::Stopped);
    for stop in [false, true] {
        assert_eq!(owner.daemon("web", stop).unwrap().unwrap().0.state, DaemonState::Stopped);
    }
    // The name is free again.
    let own = start();
    assert_ne!(own, stranger);
    assert_eq!(data.records().len(), 1);
    data.edit(|records| records[0].group.age());
    owner.delete_session_daemons().unwrap();
    signals_arrive();
    assert!(data.records().is_empty() && is_process_alive(stranger) && is_process_alive(own));
    for pid in [stranger, own] {
        JobObject::existing(pid as i32).terminate(1).unwrap();
        wait_for("the end of the process", || !is_process_alive(pid));
    }
}

#[test]
fn a_group_stays_known_when_its_first_process_has_ended() {
    let (data, work) = (Data::new(), tempfile::tempdir().unwrap());
    let script =
        "until [ -e more ]; do sleep 0.02; done; sleep 60 & echo $! >later; until [ -e end ]; do sleep 0.02; done";
    let mut shell = harness_process::command("sh");
    shell.args(["-c", script]).current_dir(work.path());
    shell.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let job = JobObject::retention_candidate().unwrap();
    let mut first = Group(crate::spawn_in_job(&mut shell, &job).unwrap());
    data.owner("a").retain_child(&job, &first.0).unwrap();
    fs::write(work.path().join("more"), "").unwrap();
    let later = pid_in(&work.path().join("later"));
    reap_background(data.root()).unwrap();
    fs::write(work.path().join("end"), "").unwrap();
    assert!(first.ends());
    data.edit(|records| records[0].expires = 0);
    reap_background(data.root()).unwrap();
    wait_for("the end of the later process", || !is_process_alive(later));
}

fn pid_in(file: &Path) -> u32 {
    let mut pid = None;
    wait_for("the number of the process", || {
        pid = fs::read_to_string(file).ok().and_then(|text| text.trim().parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

#[test]
fn the_registry_and_the_logs_are_for_the_user_alone() {
    let data = Data::new();
    let owner = data.owner("a");
    owner.start_daemon("web", "", &options(true), runs_a_minute()).unwrap();
    let log = owner.daemon("web", false).unwrap().unwrap().1;
    for file in [log, data.root().join(DIR).join(platform::REGISTRY)] {
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0, "{file:?}");
    }
}

#[test]
fn the_supervisor_lives_as_long_as_its_service_in_every_shell() {
    let mut tested = 0;
    for shell in ["/bin/dash", "/bin/bash", "/bin/busybox"].into_iter().filter(|shell| Path::new(shell).exists()) {
        tested += 1;
        // Such a shell behaves as `sh` when it is called so.
        let work = tempfile::tempdir().unwrap();
        let sh = work.path().join("sh");
        std::os::unix::fs::symlink(shell, &sh).unwrap();
        let start = |program: &str, args: &[&str]| {
            let mut service = harness_process::command(program);
            service.args(args).current_dir(work.path());
            let log = File::create(work.path().join("log")).unwrap();
            let job = JobObject::retention_candidate().unwrap();
            let mut command = platform::supervised(sh.as_os_str(), &service, 60).unwrap();
            let child = crate::spawn_in_job(command.stderr(log), &job).unwrap();
            (Group(child), job)
        };
        // It passes the program and its arguments on as they are, and ends with it.
        let text = "it's $HOME; \"a\" `b` \\ *";
        let (mut supervisor, _job) = start("printf", &["%s", text]);
        assert!(supervisor.ends(), "{shell}");
        assert_eq!(fs::read_to_string(work.path().join("log")).unwrap(), text, "{shell}");
        // A program that leaves its work to another process, as `npm start &` does, has not ended.
        for signal in ["TERM", "ALRM"] {
            let (mut supervisor, _job) = start("sh", &["-c", "sleep 60 & echo $! >pid"]);
            let service = pid_in(&work.path().join("pid"));
            signals_arrive();
            assert!(supervisor.runs() && is_process_alive(service), "{shell}");
            // A signal to the supervisor alone, whose PID the user sees, ends all of the group.
            send(signal, supervisor.0.id());
            assert!(supervisor.ends(), "{shell} {signal}");
            wait_for("the end of the service", || !is_process_alive(service));
            fs::remove_file(work.path().join("pid")).unwrap();
        }
    }
    assert!(tested > 0);
}

#[test]
fn a_service_ends_at_its_time_although_no_other_part_of_minar_runs() {
    const LIFE_MS: i64 = 5_000;
    const ROOT: &str = "MINAR_TEST_SERVICE_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        // This is the process that starts the service and ends.
        let root = PathBuf::from(root);
        let owner =
            BackgroundOwner { root: root.clone(), session: "a".into(), policy: Default::default(), breakaway: false };
        let mut service = harness_process::command("sh");
        service.args(["-c", "echo $$ >pid; exec sleep 60"]).current_dir(&root);
        owner.start_for("web", "", &options(true), service, LIFE_MS).unwrap();
        return;
    }
    let data = Data::new();
    let test = format!(
        "{}::a_service_ends_at_its_time_although_no_other_part_of_minar_runs",
        module_path!().split_once("::").unwrap().1
    );
    let mut launcher = Command::new(std::env::current_exe().unwrap());
    let launched = launcher.args(["--exact", &test, "--test-threads=1"]).env(ROOT, data.root()).status().unwrap();
    assert!(launched.success());
    let service = pid_in(&data.root().join("pid"));
    let record = data.records().remove(0);
    let log = record.log(&data.root().join(DIR)).unwrap();
    let supervisor = record.group.leader.pid;
    assert_ne!(service, supervisor);
    wait_for("the deadline", || !is_process_alive(service) && !is_process_alive(supervisor));
    assert!(now_unix_ms() - record.daemon.unwrap().status.started_at_ms >= LIFE_MS, "it ended early");
    assert!(group_members(supervisor, true).unwrap().is_empty() && log.exists());
    reap_background(data.root()).unwrap();
    assert!(!log.exists() && data.records().is_empty());
}
