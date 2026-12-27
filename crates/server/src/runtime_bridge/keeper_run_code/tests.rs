//! Exercise the real fence, rollback and adoption with controlled split Node frames.
//! The tests `hot_deploy` of harness-cli cover real clocks, Node and process trees.
use super::*;
use crate::runtime_bridge::test_support::Fixture;
use harness_process::keeper::{OutputChunk, OutputStream, ProcessStatus, SpawnProcess};
use harness_tools::{exec::keeper::Silence, JobState};
use harness_types::JobId;
use std::io;

#[derive(Default)]
struct Wire {
    streams: Mutex<HashMap<String, Vec<u8>>>,
    verify_done: AtomicBool,
    port: u16,
    replies: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
    /// Reads that fail in transit before one is answered.
    unanswered: std::sync::atomic::AtomicUsize,
}

impl KeeperProcesses for Wire {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus> {
        let mut streams = self.streams.lock().unwrap();
        assert!(!streams.contains_key(&spec.id), "a guest was launched twice");
        let output = if spec.id.ends_with(":node") {
            b"{\"type\":\"ready\"}\n".to_vec()
        } else if spec.id.contains(":verify:") {
            b"test_ok.py::test_ok PASSED [100%]\n===== 1 passed in 0.01s =====\n".to_vec()
        } else {
            vec![]
        };
        streams.insert(spec.id.clone(), output);
        self.status(&spec.id)
    }

    fn status(&self, id: &str) -> io::Result<ProcessStatus> {
        let done = self.stopped.lock().unwrap().iter().any(|s| s == id)
            || (id.contains(":verify:") && self.verify_done.load(Ordering::Acquire));
        Ok(ProcessStatus { pid: 42, running: !done, exit_code: done.then_some(0), timed_out: false, endpoint: None })
    }

    fn read(&self, id: &str, pipe: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        let lost = |n: usize| n.checked_sub(1);
        if self.unanswered.fetch_update(Ordering::AcqRel, Ordering::Acquire, lost).is_ok() {
            return Err(io::Error::from_raw_os_error(231)); // all pipe instances are busy
        }
        let streams = self.streams.lock().unwrap();
        let stream: &[u8] = if matches!(pipe, OutputStream::Stdout) { &streams[id] } else { &[] };
        Ok(OutputChunk {
            start: offset,
            end: stream.len() as u64,
            data: stream[offset as usize..].to_vec(),
            eof: !self.status(id)?.running,
        })
    }

    fn write(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        let packet: Value = serde_json::from_slice(bytes)?;
        let call = &packet["call_id"];
        let mut streams = self.streams.lock().unwrap();
        let stream = streams.get_mut(id).unwrap();
        match packet["type"].as_str().unwrap() {
            "exec" if call == "approval" => {
                let request = json!({"type":"rpc_call", "req_id":"1", "call_id":call,
                    "tool":"h.write", "args":{"path":"approved-once.txt","content":"original"}});
                stream.extend(format!("{request}\n").as_bytes());
            }
            "exec" if call == "partial" => stream
                .extend(br#"{"type":"exec_result","call_id":"partial","ok":true,"duration_ms":300,"value":"before-"#),
            "exec" if call == "daemon" || call == "verify" => {
                let (tool, args) = if call == "verify" {
                    ("h.verify_targets", json!({"targets":["test_ok.py"], "timeout_ms":30000}))
                } else {
                    (
                        "h.daemon_start",
                        json!({"id":"web", "cmd":"echo fixture", "port":self.port, "ready_timeout_ms":30000}),
                    )
                };
                let request = json!({"type":"rpc_call", "req_id":"1", "call_id":call, "tool":tool, "args":args});
                stream.extend(format!("{request}\n").as_bytes());
            }
            "exec" if call == "store" => {
                assert_eq!(packet["stored"], json!({"before":"1", "gone":"2"}), "{packet}");
                for frame in [
                    json!({"type":"store", "call_id":call, "key":"after", "text":"3"}),
                    json!({"type":"store", "call_id":call, "key":"gone", "text":null}),
                    json!({"type":"exec_result", "call_id":call, "ok":true, "value":"complete"}),
                ] {
                    stream.extend(format!("{frame}\n").as_bytes());
                }
            }
            "exec" => (),
            "rpc_result" => {
                assert_eq!(packet["ok"], true, "{packet}");
                if call == "daemon" {
                    assert_eq!(packet["value"]["ready"], true, "{packet}");
                }
                if call == "verify" {
                    assert_eq!(packet["value"]["status"], "passed", "{packet}");
                }
                self.replies.lock().unwrap().push(call.as_str().unwrap().to_owned());
                let result = json!({"type":"exec_result", "call_id":call, "ok":true, "value":"complete"});
                stream.extend(format!("{result}\n").as_bytes());
            }
            _ => panic!("unexpected {packet}"),
        }
        Ok(())
    }

    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        self.stopped.lock().unwrap().push(id.to_owned());
        self.status(id)
    }
    fn forget(&self, _: &str) -> io::Result<()> {
        Ok(())
    }
}

const READY: &[u8] = b"{\"type\":\"ready\"}\n";

/// A guest that has already printed `output`.
fn guest(wire: &Wire, output: &[u8]) -> Guest {
    wire.streams.lock().unwrap().insert("guest".into(), output.to_vec());
    Guest {
        id: "guest".into(),
        pid: 42,
        started_ms: 0,
        deadline_ms: i64::MAX,
        offset: 0,
        pending: vec![],
        silence: Silence::default(),
        idle: Pause::default(),
    }
}

#[test]
fn an_unanswered_poll_does_not_end_the_script() {
    let wire = Wire { unanswered: 2.into(), ..Default::default() };
    let mut guest = guest(&wire, READY);
    let frame = (0..8).find_map(|_| guest.next(&wire).unwrap());
    assert_eq!(frame.unwrap()["type"], "ready");
}

#[test]
fn a_frame_written_in_time_counts_after_the_deadline() {
    let wire = Wire { unanswered: 2.into(), ..Default::default() };
    let mut guest = Guest { started_ms: -5000, deadline_ms: 0, ..guest(&wire, READY) };
    guest.wait_ready(&wire, &CancellationToken::new(), Duration::from_secs(60)).unwrap();
    let error = guest.look(&wire).unwrap_err().to_string();
    assert_eq!(error, "TIMEOUT: run_code exceeded timeout of 5000ms");
}

#[test]
fn a_frame_that_cannot_be_read_ends_the_script_and_stray_output_does_not() {
    let wire = Wire::default();
    let mut guest = guest(&wire, b"stray output\n{\"type\":\"exec_result\n");
    let looks: Vec<_> = (0..3).map(|_| guest.next(&wire)).collect();
    assert!(matches!(looks[..2], [Ok(None), Ok(None)]));
    let error = looks[2].as_ref().unwrap_err().to_string();
    assert!(error.starts_with("RUNNER_PROTOCOL_ERROR") && error.contains("writes it already made remain"), "{error}");
}

#[test]
fn a_runner_that_is_not_ready_in_time_ran_nothing_of_the_program() {
    let wire = Wire::default();
    let mut guest = Guest { deadline_ms: 0, ..guest(&wire, b"") };
    let error = guest.wait_ready(&wire, &CancellationToken::new(), Duration::from_secs(60)).unwrap_err().to_string();
    assert!(error.starts_with("RUNNER_NOT_STARTED") && error.contains("nothing of this program ran"), "{error}");
}

#[test]
fn the_waits_for_a_script_grow_while_it_is_silent_and_start_short_again_after_its_answer() {
    let mut pause = Pause::default();
    assert_eq!([0; 6].map(|_| pause.next(15).as_millis()), [1, 2, 4, 8, 15, 15]);
    let mut pause = Pause::default();
    assert_eq!([0; 8].map(|_| pause.next(50).as_millis()), [1, 2, 4, 8, 16, 32, 50, 50]);

    let wire = Wire::default();
    let mut guest = guest(&wire, b"");
    for _ in 0..4 {
        assert!(guest.next(&wire).unwrap().is_none());
    }
    assert_eq!(guest.idle.next(15).as_millis(), 15);
    wire.streams.lock().unwrap().insert("guest".into(), READY.to_vec());
    assert!(guest.next(&wire).unwrap().is_none() && guest.next(&wire).unwrap().is_some());
    assert_eq!(guest.idle.next(15).as_millis(), 1);
}

// Release blocked workers as well if an assertion fails before detach.
struct ResumeOnDrop(Arc<SessionToolRunner>);
impl Drop for ResumeOnDrop {
    fn drop(&mut self) {
        if !self.0.keeper_programs(true).is_empty() {
            self.0.release_keeper_programs(false);
        }
    }
}

fn setup(f: &Fixture, wire: &Arc<Wire>) -> (String, Arc<SessionToolRunner>) {
    let old = &f.service;
    old.registry.set_keeper_processes(wire.clone()).unwrap();
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let sid = f.create();
    old.ensure_session(&sid).unwrap();
    let runner = old.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let run = "original-run";
    for (event, data) in [("run.started", json!({"tier":"med"})), ("run.finished", json!({"status":"succeeded"}))] {
        commit_event(&old.dispatcher, &sid, event, Some(run), data, None, now_ms()).unwrap();
    }
    (sid, runner)
}

fn successor(f: &Fixture, wire: &Arc<Wire>) -> RuntimeService {
    let old = &f.service;
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(ProviderEntry {
        id: "test".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["one".into(), "two".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    registry.set_keeper_processes(wire.clone()).unwrap();
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let next = RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    );
    next
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_keeper_run_code_unparked_abort_survives_restore_error() {
    let f = Fixture::new();
    let old = &f.service;
    let wire = Arc::new(Wire::default());
    let (sid, runner) = setup(&f, &wire);
    let _guard = ResumeOnDrop(runner.clone());
    *runner.policy_id.lock().unwrap() = "default".into();
    let result = runner
        .execute_in_turn(
            &RunId::new("original-run"),
            CallId::new("approval"),
            "run_code".into(),
            json!({"code":"return 1", "rationale":"background approval", "background":true}),
            CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.output);
    let receipt: Value = serde_json::from_str(&result.output).unwrap();
    let job = JobId::new(receipt["job_id"].as_str().unwrap());
    f.until("the question", || !f.events(&sid, "permission.requested").is_empty()).await;
    let permission = f.events(&sid, "permission.requested")[0]["permission_id"].as_str().unwrap().to_owned();

    // A live SDK turn acknowledges arm but never emits hot_parked. Only a
    // matching release lets it send its next model message and finish.
    let script = f._dir.path().join("unparked.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
const event = (event, data) => emit({type:'event',event,data});
let armed;
readline.createInterface({input:process.stdin}).on('line', line => {
  const {op,id,params} = JSON.parse(line);
  if (op === 'hot_arm') armed = params.deploy_id;
  const result = op === 'initialize' ? {state:'Idle',selfcheck:{sdk:{available:true},preferred_transport:'sdk',warnings:[]}}
    : {accepted:true, armed:!!armed};
  emit({type:'response',id,ok:true,result});
  if (op !== 'hot_release' || params.deploy_id !== armed) return;
  event('stream_message',{type:'assistant',session_id:'sdk',message:{id:'after',content:[{type:'text',text:'continued'}]}});
  event('stream_message',{type:'result',session_id:'sdk',subtype:'success',is_error:false});
  event('state_changed',{to:'Idle'});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    old.registry.set_claude_bridge(bridge.clone());
    let mut stream = bridge
        .run_turn(
            &sid,
            "sdk-run",
            "claude-fixture",
            f._dir.path().to_string_lossy(),
            vec![],
            "fixture",
            None,
            ThinkingLevel::Off,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let _cancelling = bridge
        .run_turn(
            "cancelling",
            "other-run",
            "claude-fixture",
            f._dir.path().to_string_lossy(),
            vec![],
            "fixture",
            None,
            ThinkingLevel::Off,
            cancel.clone(),
        )
        .await
        .unwrap();
    f.until("both turns of the bridge", || bridge.hot_active_turns().len() == 2).await;
    let gate = crate::HotWriteGate::default();
    let reason = old.hot_fence_with_deadline(82, &gate, Duration::from_millis(500)).await.unwrap_err();
    assert!(reason.contains("batch rendezvous deadline") && reason.contains("park session_id="), "{reason}");
    // Cancellation cannot make the second transport ineligible for release.
    cancel.cancel();
    f.until("the cancelled turn", || bridge.is_turn_cancelling("cancelling")).await;
    assert_eq!(runner.keeper_programs(true), std::slice::from_ref(&job));
    // Inject a second failure in the first abort step, before bridge release.
    *old.hot_detached_tools.lock().unwrap() = old.detach_keeper_tools().unwrap();
    let keeper = old.registry.keeper_tools.lock().unwrap().take();
    let error = old.hot_abort(82, None, &reason).await.unwrap_err();
    *old.registry.keeper_tools.lock().unwrap() = keeper;
    gate.reopen();
    assert_eq!(error, "restore keeper tools: keeper tools were not configured");
    f.until("the end of the cancelled turn", || !bridge.has_active_turn("cancelling")).await;
    assert!(!old.hot_drain.load(Ordering::Acquire));
    assert!(runner.keeper_programs(true).is_empty());
    old.permissions.reply(&f.admin, &permission, PermissionDecisionKind::Once).unwrap();
    f.until("the end of the jobs", || runner.jobs.is_settled(&job)).await;
    assert_eq!(runner.jobs.get(&job).unwrap().state, JobState::Succeeded);
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = stream.next().await {
            if matches!(event.unwrap(), BackendEvent::Model(ModelEvent::TextDelta { text }) if text == "continued") {
                return;
            }
        }
        panic!("bridge ended without continuing");
    })
    .await
    .unwrap();
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_keeper_run_code_concurrent_cancel_approval_and_deadline() {
    let f = Fixture::new();
    let old = &f.service;
    let wire = Arc::new(Wire::default());
    let (sid, runner) = setup(&f, &wire);
    let _guard = ResumeOnDrop(runner.clone());
    *runner.policy_id.lock().unwrap() = "default".into();
    let run = "original-run";
    let mut ids = HashMap::new();
    for call in ["approval", "partial", "cancel", "timeout"] {
        let mut args = json!({
            "code":"return await new Promise(resolve => setTimeout(resolve, 10000));",
            "rationale":"Transfer independent keeper programs in a single session",
            "timeout_ms":if matches!(call, "timeout" | "partial") { 3500 } else { 30000 },
        });
        if call == "partial" {
            args["foreground_wait_ms"] = json!(100);
        } else {
            args["background"] = json!(true);
        }
        let result = runner
            .execute_in_turn(&RunId::new(run), CallId::new(call), "run_code".into(), args, CancellationToken::new())
            .await;
        assert!(!result.is_error, "{}", result.output);
        let receipt: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(receipt["promoted"], call == "partial");
        ids.insert(call, JobId::new(receipt["job_id"].as_str().unwrap()));
    }
    f.until("the question", || {
        !f.events(&sid, "permission.requested").is_empty() && runner.keeper_programs(false).len() == 4
    })
    .await;
    let permission = f.events(&sid, "permission.requested")[0]["permission_id"].as_str().unwrap().to_owned();
    let gate = crate::HotWriteGate::default();
    old.hot_fence_manifest(80, &gate).await.unwrap();
    old.hot_abort(80, None, "standby refused").await.unwrap();
    gate.reopen();
    assert!(runner.keeper_programs(true).is_empty());

    // Hold an already admitted mutation across the pause. The cancellation must
    // reach the new writer, even though the collector cannot poll its token now.
    let permit = gate.enter().await.unwrap();
    let (manifest, ()) = tokio::join!(old.hot_fence_manifest(81, &gate), async {
        f.until("the closed gate", || gate.closed.load(Ordering::Acquire)).await;
        assert_eq!(runner.keeper_programs(true).len(), 4);
        assert!(runner.jobs.cancel(&ids["cancel"]));
        drop(permit);
    });
    let manifest = manifest.unwrap();
    let programs = runner.paused_keeper_programs();
    let saved = |name: &str| programs.iter().find(|p| p.cfg.job.record.job_id == ids[name]).unwrap();
    assert!(!saved("partial").guest.pending.is_empty());
    assert!(saved("cancel").cfg.job.cancelled);
    old.hot_commit_detach(81, &manifest).await.unwrap();
    let next = successor(&f, &wire);
    next.hot_bind_manifest(&manifest).await.unwrap();
    // A frame can finish and a deadline can pass while no brain owns the pipe.
    wire.streams.lock().unwrap().get_mut(&saved("partial").guest.id).unwrap().extend(b"after\"}\n");
    f.until("the spent time of both scripts", || {
        saved("timeout").guest.remaining().is_zero() && saved("partial").guest.remaining().is_zero()
    })
    .await;
    assert!(wire.stopped.lock().unwrap().is_empty());
    next.hot_attach_after_go(&manifest).await.unwrap();
    next.permissions.reply(&f.admin, &permission, PermissionDecisionKind::Once).unwrap();
    let jobs = next.sessions.lock().unwrap()[&sid].session_tool_runner.jobs.clone();
    f.until("the end of the jobs", || ids.values().all(|id| jobs.is_settled(id))).await;
    for (name, state) in [
        ("cancel", JobState::Cancelled),
        ("timeout", JobState::TimedOut),
        ("partial", JobState::Succeeded),
        ("approval", JobState::Succeeded),
    ] {
        let id = &ids[name];
        let (record, result) = jobs.result(id).unwrap();
        assert_eq!(record.state, state, "{name}: {result:?}");
        assert!(next.store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());
        if name == "partial" {
            assert!(result.unwrap().contains("before-after"));
        }
    }
    assert_eq!(wire.replies.lock().unwrap().as_slice(), ["approval"]);
    assert_eq!(wire.stopped.lock().unwrap().len(), 4);
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);
    assert_eq!(std::fs::read_to_string(runner.workspace_root.join("approved-once.txt")).unwrap(), "original");
    next.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_keeper_run_code_retains_verification_lease_and_daemon_readiness() {
    let f = Fixture::new();
    let old = &f.service;
    let endpoint = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap();
    let wire = Arc::new(Wire { port: endpoint.port(), ..Wire::default() });
    let (sid, runner) = setup(&f, &wire);
    let _guard = ResumeOnDrop(runner.clone());
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    runner.features.lock().unwrap().targeted_verify = true;
    let mut ids = Vec::new();
    for call in ["daemon", "verify"] {
        let result = runner
            .execute_in_turn(
                &RunId::new("original-run"),
                CallId::new(call),
                "run_code".into(),
                json!({
                    "code":"return 1;", "background":true, "timeout_ms":30000,
                    "rationale":"Transfer an already started long-running host operation",
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(!result.is_error, "{}", result.output);
        let receipt: Value = serde_json::from_str(&result.output).unwrap();
        ids.push(JobId::new(receipt["job_id"].as_str().unwrap()));
    }
    f.until("the four streams", || wire.streams.lock().unwrap().len() == 4).await;
    let manifest = old.hot_fence_manifest(90, &crate::HotWriteGate::default()).await.unwrap();
    assert_eq!(runner.paused_keeper_programs().iter().filter(|p| p.holds_write_lease()).count(), 1);
    old.hot_commit_detach(90, &manifest).await.unwrap();
    let next = successor(&f, &wire);
    next.hot_bind_manifest(&manifest).await.unwrap();
    next.hot_attach_after_go(&manifest).await.unwrap();
    let adopted = next.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let lease = adopted.gateway.lock().unwrap().write_lock();
    assert!(lease.try_lock().is_err(), "GO admitted a write during verification");
    let _listening = std::net::TcpListener::bind(endpoint).unwrap();
    wire.verify_done.store(true, Ordering::Release);
    f.until("the end of the jobs", || ids.iter().all(|id| adopted.jobs.is_settled(id))).await;
    assert!(lease.try_lock().is_ok());
    for id in ids {
        assert_eq!(adopted.jobs.get(&id).unwrap().state, JobState::Succeeded);
    }
    assert_eq!(wire.streams.lock().unwrap().len(), 4, "must not relaunch either command");
    assert_eq!(wire.replies.lock().unwrap().len(), 2);
    next.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_of_the_keeper_gets_what_is_stored_and_adds_to_it() {
    use harness_store::stored_values;
    let f = Fixture::new();
    let wire = Arc::new(Wire::default());
    let (sid, runner) = setup(&f, &wire);
    let session = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            stored_values::set(tx, &session, "before", Some("1"))?;
            stored_values::set(tx, &session, "gone", Some("2"))
        })
        .unwrap();
    let arguments = json!({"code":"return 1", "rationale":"Store a value"});
    let run = RunId::new("original-run");
    let result = runner
        .execute_in_turn(&run, CallId::new("store"), "run_code".into(), arguments, CancellationToken::new())
        .await;
    assert!(!result.is_error && result.output.contains("complete"), "{}", result.output);
    let stored = f.service.store.read_with(|db| stored_values::get(db, &sid)).unwrap();
    assert_eq!(json!(stored), json!({"before":"1", "after":"3"}));
}

// A foreground keeper run_code is moved to the background when a hot drain begins, so the pre-drain
// can pause and hand it off. The program keeps running and is not cancelled.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_drain_moves_foreground_keeper_run_code_to_background() {
    let f = Fixture::new();
    let wire = Arc::new(Wire::default());
    let (_sid, runner) = setup(&f, &wire);
    let _guard = ResumeOnDrop(runner.clone());
    *runner.policy_id.lock().unwrap() = "default".into();
    let call = {
        let runner = runner.clone();
        tokio::spawn(async move {
            runner
                .execute_in_turn(
                    &RunId::new("original-run"),
                    CallId::new("fg-approval"),
                    "run_code".into(),
                    json!({"code":"return 1", "rationale":"foreground approval"}),
                    CancellationToken::new(),
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!call.is_finished(), "foreground call blocks on approval before the drain");
    f.service.hot_drain.store(true, Ordering::Release);
    f.service.hot_drain_started.notify_waiters();
    let result =
        tokio::time::timeout(Duration::from_secs(30), call).await.expect("foreground call yields on drain").unwrap();
    assert!(!result.is_error, "{}", result.output);
    let receipt: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(receipt["detach_reason"], "hot_update", "{receipt}");
    assert_eq!(receipt["background"], true);
    assert!(receipt["reason"].as_str().unwrap().contains("keeps running"));
    let job = JobId::new(receipt["job_id"].as_str().unwrap());
    assert!(runner.jobs.is_bridge_background(&job));
    assert!(!runner.jobs.is_settled(&job), "the job is not cancelled");
    // A foreground call that starts during the drain is moved to the background too.
    let late = runner
        .execute_in_turn(
            &RunId::new("original-run"),
            CallId::new("fg-late"),
            "run_code".into(),
            json!({"code":"return 2", "rationale":"late foreground"}),
            CancellationToken::new(),
        )
        .await;
    let late: Value = serde_json::from_str(&late.output).unwrap();
    assert_eq!(late["detach_reason"], "hot_update", "{late}");
    f.service.hot_drain.store(false, Ordering::Release);
    f.service.hot_drain_notify.notify_waiters();
    // Only the test ends the job; the drain never did.
    assert!(!runner.jobs.is_settled(&job));
    runner.jobs.cancel(&job);
}
