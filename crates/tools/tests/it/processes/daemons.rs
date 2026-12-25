//! Daemons on every system.

use std::net::TcpListener;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use harness_tools::{is_process_alive, CancelToken, DaemonStartOptions, JobKind, JobState, ToolGateway, ToolsError};
use harness_types::events::DaemonState;
use harness_types::SessionId;
use serde_json::{json, Value};

use super::support::{ends, wait_for, Commands};

/// The states that the page was told of a daemon.
fn states(commands: &Commands, session: &SessionId, daemon: &str) -> Vec<String> {
    let events = commands.store.list_events(session.as_str(), 0, 500).unwrap().into_iter();
    let of_daemon = events.filter(|e| e.event_type == "daemon.changed" && e.payload_json["daemon_id"] == daemon);
    of_daemon.map(|e| e.payload_json["state"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_daemon_runs_until_it_is_stopped_with_everything_it_has_started() {
    let mut commands = Commands::new();
    let (_, session) = commands.gateway.bootstrap_session().unwrap();
    for (tool, args) in
        [("h.daemon_start", json!({"id": "", "cmd": "echo"})), ("h.daemon_start", json!({"id": "web", "cmd": " "}))]
    {
        let refused = commands.gateway.call_tool(tool, args);
        assert!(matches!(refused, Err(ToolsError::InvalidArgument(_))), "{refused:?}");
    }
    for tool in ["h.daemon_logs", "h.daemon_stop"] {
        let refused = commands.gateway.call_tool(tool, json!({"id": "web"}));
        assert!(matches!(refused, Err(ToolsError::DaemonNotFound { .. })), "{refused:?}");
    }
    let start = json!({"id": "web", "cmd": "node tree.cjs"});
    let started = commands.gateway.call_tool("h.daemon_start", start.clone()).unwrap();
    assert_eq!(started["state"], "running");
    let pid = started["pid"].as_u64().unwrap() as u32;
    let second = commands.second();
    let again = commands.gateway.call_tool("h.daemon_start", start);
    assert!(matches!(again, Err(ToolsError::DaemonAlreadyRunning { .. })), "{again:?}");
    let mut logs = Value::Null;
    wait_for("the output", || {
        logs = commands.gateway.call_tool("h.daemon_logs", json!({"id": "web"})).unwrap();
        logs["text"] == "up"
    });
    assert!(is_process_alive(pid) && is_process_alive(second));

    let stopped = commands.gateway.call_tool("h.daemon_stop", json!({"id": "web"})).unwrap();
    assert_eq!((&stopped["state"], stopped.get("pid")), (&json!("stopped"), None));
    let status = commands.gateway.daemons().status("web").unwrap();
    assert!(!status.cleanup_incomplete && status.warnings.is_empty(), "{status:?}");
    ends(pid);
    ends(second);
    assert_eq!(states(&commands, &session, "web"), ["running", "stopped"]);
    let next = commands.gateway.call_tool("h.daemon_start", json!({"id": "web", "cmd": "echo next"})).unwrap();
    assert_eq!(next["cmd"], "echo next", "the name is free again");
}

/// The name is taken before there is a process.
#[test]
fn of_several_starts_at_once_with_one_name_only_one_is_carried_out() {
    let commands = Commands::new();
    let (daemons, together) = (commands.gateway.daemons(), Barrier::new(4));
    let start = || {
        together.wait();
        daemons.start("web", "node tree.cjs", DaemonStartOptions::default())
    };
    let results = thread::scope(|scope| [(); 4].map(|()| scope.spawn(start)).map(|start| start.join().unwrap()));
    let refused = |result: &&Result<_, _>| matches!(result, Err(ToolsError::DaemonAlreadyRunning { .. }));
    assert_eq!(results.iter().filter(refused).count(), 3, "{results:?}");
    assert!(results.iter().any(Result::is_ok), "{results:?}");
}

#[test]
fn daemons_end_with_their_gateway() {
    let mut commands = Commands::new();
    let started = commands.gateway.daemon_start("web", "node tree.cjs", DaemonStartOptions::default()).unwrap();
    let second = commands.second();
    let elsewhere = tempfile::tempdir().unwrap();
    let other = ToolGateway::new(elsewhere.path(), commands.store.clone(), Default::default());
    drop(std::mem::replace(&mut commands.gateway, other));
    ends(started.pid.unwrap());
    ends(second);
}

#[test]
fn a_daemon_that_ends_by_itself_is_reported_after_its_start_and_leaves_nothing_behind() {
    let mut commands = Commands::new();
    let (_, session) = commands.gateway.bootstrap_session().unwrap();
    // One that ends at once is over before its start has been reported.
    let mut cases = vec![
        ("web", "node tree.cjs 7", "failed", 7),
        ("fast 1", "exit 1", "failed", 1),
        ("fast 2", "exit 1", "failed", 1),
        ("fast 3", "exit 0", "stopped", 0),
    ];
    if cfg!(unix) {
        cases.push(("by a signal", "kill -9 $$", "failed", 137));
    }
    for (id, command, state, code) in cases {
        commands.gateway.daemon_start(id, command, DaemonStartOptions::default()).unwrap();
        // Nobody asks for its status: the report has to come by itself.
        wait_for("the report of the end", || states(&commands, &session, id).len() >= 2);
        assert_eq!(states(&commands, &session, id), ["running", state], "{id}");
        let status = commands.gateway.daemons().status(id).unwrap();
        assert_eq!((status.exit_code, status.pid, status.stopped_at_ms.is_some()), (Some(code), None, true), "{id}");
    }
    ends(commands.second());
}

#[test]
fn a_start_can_wait_until_a_port_answers() {
    let mut commands = Commands::new();
    let without_port = json!({"id": "web", "cmd": "echo", "ready_timeout_ms": 1000});
    let refused = commands.gateway.call_tool("h.daemon_start", without_port);
    assert!(matches!(refused, Err(ToolsError::InvalidArgument(_))), "{refused:?}");

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let open = server.local_addr().unwrap().port();
    let runs = "node -e \"setTimeout(Date, 60000)\"";
    let begin = Instant::now();
    // Nobody answers on port 1.
    for (id, cmd, port, limit, ready, state) in [
        ("ready", runs, open, 60_000, true, DaemonState::Running),
        ("silent", runs, 1, 100, false, DaemonState::Running),
        ("broken", "exit 1", 1, 60_000, false, DaemonState::Failed),
    ] {
        let args = json!({"id": id, "cmd": cmd, "port": port, "ready_timeout_ms": limit});
        let started = commands.gateway.call_tool("h.daemon_start", args).unwrap();
        assert_eq!((&started["ready"], started.get("wait_hint")), (&json!(ready), None), "{started}");
        assert_eq!(commands.gateway.daemons().status(id).unwrap().state, state, "{id}");
    }
    assert!(begin.elapsed() < Duration::from_secs(50), "the wait goes on after the end of the daemon");
}

/// The session was made by another gateway.
#[test]
fn the_end_of_a_program_in_the_background_wakes_the_session_and_says_what_has_ended() {
    let mut commands = Commands::new();
    let (workspace, session) = commands.gateway.bootstrap_session().unwrap();
    let mut gateway = ToolGateway::new(&commands.workspace, commands.store.clone(), Default::default());
    gateway.attach_session(workspace, session.clone());
    let wake = Arc::new(tokio::sync::Notify::new());
    gateway.set_job_wake_notify(Arc::clone(&wake));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let limit = Duration::from_secs(30);
    let woken = || runtime.block_on(async { tokio::time::timeout(limit, wake.notified()).await.is_ok() });

    let started = gateway.daemon_start("web", "exit 1", DaemonStartOptions::default()).unwrap().started_at_ms;
    assert!(woken(), "by a daemon");
    let waited_for = gateway.jobs().register_foreground_job(JobKind::Exec, "make", CancelToken::new());
    gateway.jobs().finish_job(&waited_for, JobState::Failed, Some(1), vec![], None);
    let job = gateway.jobs().register_job(JobKind::Exec, "make", CancelToken::new());
    let created = gateway.jobs().get(&job).unwrap().created_at_ms;
    gateway.jobs().finish_job(&job, JobState::Failed, Some(1), vec![], Some(json!("no target")));
    assert!(woken(), "by a job");

    let notices = commands.store.list_undelivered_job_notifications(Some(session.as_str())).unwrap();
    let notices: Vec<Value> = notices.iter().map(|notice| serde_json::from_str(&notice.payload).unwrap()).collect();
    assert_eq!(
        notices,
        [
            json!({
                "version": 1, "job_id": "web", "job_kind": "daemon", "daemon_id": "web", "status": "failed", "exit_code": 1,
                "command": "exit 1", "summary": "Background process web ended, status: failed, exit code 1.",
                "error": "daemon 'web' exited with code 1", "origin_started_at_ms": started,
            }),
            json!({
                "version": 1, "job_id": job, "job_kind": "exec", "status": "failed", "exit_code": 1, "command": "make",
                "summary": format!("Background job {} (exec) ended, status: failed, exit code 1.", job.as_str()),
                "error": "no target", "origin_started_at_ms": created,
            }),
        ],
        "nobody has to be told of the job that was waited for"
    );
}

/// A stop can take seconds, and in this time the page and the model ask about the other daemons.
#[test]
fn a_slow_stop_does_not_hold_up_other_questions() {
    let commands = Commands::new();
    let daemons = commands.gateway.daemons();
    // The stop waits for the output, which a process that it does not find keeps open. In a job object it would be found.
    #[cfg(windows)]
    let hooks = super::windows::without_a_job();
    #[cfg(not(windows))]
    let hooks = harness_tools::ProcessControlHooks::default();
    let cleanup_timeout = Some(Duration::from_secs(4));
    let slow = DaemonStartOptions { cleanup_timeout, hooks, ..DaemonStartOptions::default() };
    daemons.start("slow", "node tree.cjs detach", slow).unwrap();
    daemons.start("other", "echo other", DaemonStartOptions::default()).unwrap();
    commands.second();
    thread::scope(|scope| {
        let stop = scope.spawn(|| {
            let begin = Instant::now();
            daemons.stop("slow").unwrap();
            begin.elapsed()
        });
        let mut longest = Duration::ZERO;
        while !stop.is_finished() {
            let begin = Instant::now();
            assert_eq!(daemons.list().len(), 2);
            daemons.logs("other", Default::default()).unwrap();
            longest = longest.max(begin.elapsed());
            thread::sleep(Duration::from_millis(5));
        }
        let stopped_after = stop.join().unwrap();
        assert!(stopped_after >= Duration::from_secs(3), "the stop was not slow: {stopped_after:?}");
        assert!(longest < Duration::from_millis(1500), "a question took {longest:?}");
    });
}
