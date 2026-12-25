use super::*;
use harness_process::keeper::{OutputChunk, ProcessStatus, SpawnProcess};
use harness_store::StoreConfig;
use harness_types::EventId;
use serde_json::Value;
use std::io;

/// A keeper with one process, whose answers the test decides.
struct Keeper(Mutex<Process>);

struct Process {
    /// What comes instead of an answer.
    error: Option<fn() -> io::Error>,
    exit: Option<i32>,
    eof: bool,
    /// Nothing ends what the daemon has started.
    resists: bool,
    forgotten: usize,
}

const OUTPUT: &[u8] = b"ready\nhalf a line";

impl Keeper {
    fn set(&self, change: impl FnOnce(&mut Process)) {
        change(&mut self.0.lock().unwrap());
    }

    fn answer<T>(&self, answer: impl FnOnce(&mut Process) -> T) -> io::Result<T> {
        let mut process = self.0.lock().unwrap();
        match process.error {
            Some(error) => Err(error()),
            None => Ok(answer(&mut process)),
        }
    }
}

impl KeeperProcesses for Keeper {
    fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
        self.set(|process| process.exit = None);
        self.status("")
    }
    fn status(&self, _: &str) -> io::Result<ProcessStatus> {
        self.answer(|process| ProcessStatus {
            pid: 42,
            running: process.exit.is_none(),
            exit_code: process.exit,
            timed_out: false,
            endpoint: None,
        })
    }
    fn read(&self, _: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        let output = if matches!(stream, OutputStream::Stdout) { OUTPUT } else { b"" };
        self.answer(|process| OutputChunk {
            start: offset,
            end: output.len() as u64,
            data: output[offset as usize..].into(),
            eof: process.eof,
        })
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        if self.0.lock().unwrap().resists {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.answer(|process| process.exit = process.exit.or(Some(1)))?;
        self.status(id)
    }
    fn forget(&self, _: &str) -> io::Result<()> {
        self.answer(|process| process.forgotten += 1)
    }
}

/// A notice belongs to a session the store knows.
fn add_session(store: &Store, id: &str) {
    let workspace = "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','/ws','/ws',1)";
    store.write_with(move |tx, _| Ok(tx.execute(workspace, [])?)).unwrap();
    let request = harness_store::CreateSessionRequest {
        session_id: SessionId::new(id),
        workspace_id: WorkspaceId::new("ws"),
        title: "daemons".into(),
        baseline_tier: harness_types::Tier::Low,
        backend_id: "mock".into(),
        model_id: "m".into(),
        features_json: json!({}),
        policy_json: json!({}),
        settings_json: json!({}),
        created_at_ms: 1,
        event_id: EventId::new("ev-session"),
        command: None,
    };
    store.create_session(request).unwrap();
}

/// A session with the running daemon "web".
struct Case {
    keeper: Arc<Keeper>,
    jobs: KeeperDaemonJobs,
    job: String,
    manager: DaemonManager,
    store: Store,
    dir: tempfile::TempDir,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        add_session(&store, "own");
        let manager = DaemonManager::new(dir.path(), Some(store.clone()));
        manager.attach_session(WorkspaceId::new("ws"), SessionId::new("own"), None);
        let process = Process { error: None, exit: None, eof: false, resists: false, forgotten: 0 };
        let keeper = Arc::new(Keeper(Mutex::new(process)));
        let jobs = manager.set_keeper(keeper.clone());
        let job = manager.start("web", "echo", Default::default()).unwrap().job_id.unwrap();
        let case = Self { keeper, jobs, job, manager, store, dir };
        assert_eq!(case.log(), (DaemonState::Running, "ready".to_owned()));
        case
    }

    fn log(&self) -> (DaemonState, String) {
        let logs = self.manager.logs("web", Default::default()).unwrap();
        (logs.state, logs.text)
    }

    fn end(&self) -> DaemonStatus {
        let status = self.jobs.subscribe(&self.job).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while status.borrow().state == DaemonState::Running {
            assert!(Instant::now() < deadline, "the daemon goes on: {:?}", *status.borrow());
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = status.borrow().clone();
        status
    }

    fn notice(&self) -> Option<Value> {
        let row = self.store.get_job_notification(&self.job).unwrap()?;
        Some(serde_json::from_str(&row.payload).unwrap())
    }
}

#[test]
fn a_daemon_its_keeper_does_not_know_any_more_ends_and_frees_its_name() {
    let case = Case::new();
    case.keeper.set(|process| process.error = Some(|| io::Error::other("unknown keeper process")));
    let status = case.end();
    assert_eq!((status.state, status.pid, status.exit_code), (DaemonState::Failed, None, None));
    assert_eq!(status.warnings, ["the daemon is lost, its keeper says: unknown keeper process"]);
    assert_eq!(case.notice().unwrap()["error"], status.warnings[0]);
    assert_eq!(case.log(), (DaemonState::Failed, "ready\nhalf a line".to_owned()));
    assert_eq!(case.manager.stop("web").unwrap(), status);
    case.keeper.set(|process| process.error = None);
    assert_eq!(case.manager.start("web", "echo", Default::default()).unwrap().state, DaemonState::Running);
}

#[test]
fn a_daemon_goes_on_while_its_keeper_does_not_answer() {
    let case = Case::new();
    case.keeper.set(|process| process.error = Some(|| io::ErrorKind::TimedOut.into()));
    assert_eq!(case.manager.status("web").unwrap().state, DaemonState::Running);
    assert_eq!(case.log(), (DaemonState::Running, "ready".to_owned()));
    assert!(case.manager.stop("web").is_err(), "nobody knows whether it was stopped");
    case.keeper.set(|process| (process.error, process.exit, process.eof) = (None, Some(3), true));
    let status = case.end();
    assert_eq!((status.state, status.exit_code), (DaemonState::Failed, Some(3)));
    assert!(status.warnings.is_empty() && !status.cleanup_incomplete, "{status:?}");
    assert_eq!(case.notice().unwrap()["error"], "daemon 'web' exited with code 3");
}

#[test]
fn a_daemon_whose_output_stays_open_ends_all_the_same() {
    let ends = |stopped: bool, resists: bool| {
        let case = Case::new();
        let status = if stopped {
            case.manager.stop("web").unwrap()
        } else {
            case.keeper.set(|process| (process.exit, process.resists) = (Some(0), resists));
            case.end()
        };
        assert_eq!((status.state, status.pid), (DaemonState::Stopped, None));
        assert_eq!(status.exit_code, (!stopped).then_some(0));
        assert!(status.cleanup_incomplete && status.warnings[0].contains("may be missing"), "{status:?}");
        assert_eq!(case.log(), (DaemonState::Stopped, "ready\nhalf a line".to_owned()));
        assert_eq!(case.keeper.0.lock().unwrap().forgotten, 1);
        assert_eq!(case.notice().is_some(), !stopped, "only an end nobody asked for is announced");
    };
    std::thread::scope(|scope| {
        scope.spawn(|| ends(true, false));
        scope.spawn(|| ends(false, true));
        ends(false, false);
    });
}

/// After a hot switch the next server has the daemons.
#[test]
fn a_server_that_ends_stops_its_daemons_unless_it_has_handed_them_over() {
    for handed_over in [false, true] {
        let case = Case::new();
        case.keeper.set(|process| process.eof = true);
        if handed_over {
            case.manager.detach_for_handoff().unwrap();
        }
        drop(case.manager);
        assert_eq!(case.keeper.0.lock().unwrap().exit.is_some(), !handed_over);
    }
}

#[test]
fn a_start_in_the_keeper_says_how_to_wait_for_the_end() {
    let case = Case::new();
    case.keeper.set(|process| process.eof = true);
    let mut gateway = crate::ToolGateway::new(case.dir.path(), case.store.clone(), Default::default());
    gateway.daemons().set_keeper(case.keeper.clone());
    let started = gateway.call_tool("h.daemon_start", json!({"id": "api", "cmd": "echo"})).unwrap();
    assert!(started["job_id"].is_string(), "{started}");
    assert!(started["wait_hint"].as_str().unwrap().contains("action=wait with this job_id"), "{started}");
}
