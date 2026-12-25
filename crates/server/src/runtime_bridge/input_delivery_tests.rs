use super::test_support::{command, Fixture};
use super::*;

fn input(sid: &str, command_id: &str, text: &str, delivery: &str) -> Value {
    command(
        command_id,
        json!({"session_id":sid,"content":[{"type":"text","text":text}],"skip_prefetch":true,"delivery":delivery}),
    )
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_the_same_shell_and_does_not_start_the_unopened_call() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}
                }),
            ),
        )
        .await
        .unwrap();
    let (shell, script, unopened) = if cfg!(windows) {
        ("power_shell", "$PID | Out-File -Encoding ascii started.pid; while (!(Test-Path release.go)) { Start-Sleep -Milliseconds 20 }; Write-Output $PID", "Set-Content unopened.txt BAD")
    } else {
        (
            "sh",
            "echo $$ > started.pid; while test ! -f release.go; do sleep 0.02; done; echo $$",
            "echo BAD > unopened.txt",
        )
    };
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("worker"), name:"bash".into(), input:json!({
            "cmd":script,"shell":shell,"foreground_wait_ms":60000,"timeout_ms":900000,"rationale":"Run a barrier-driven worker for the handover test"
        }) }, ModelEvent::ToolCall { call_id: CallId::new("unopened"), name:"bash".into(), input:json!({
            "cmd":unopened,"shell":shell,"rationale":"This unstarted command must never run"
        }) }],
        vec![ModelEvent::TextDelta { text:"replacement finished".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start shell", "queue")).await.unwrap();
    let pid = f
        .until("the process of the job", || {
            std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()
        })
        .await;
    let steer = input(&sid, "interrupt-input", "follow-up", "steer");
    let acceptance = f.service.turn_send(&f.admin, steer.clone()).await.unwrap();
    assert_eq!(f.service.turn_send(&f.admin, steer).await.unwrap(), acceptance);
    f.runs_finish(&sid, 2).await;
    assert!(!root.join("unopened.txt").exists());
    assert_eq!(f.events(&sid, "input.enqueued").len(), 2);
    assert_first_run_was_steered(&f, &sid);
    let job = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT id FROM job WHERE session_id=?1 AND json_extract(spec_json,'$.detach_reason')='user_steer' AND json_extract(spec_json,'$.call_id')='worker'", [&sid], |r| r.get::<_,String>(0))?)
    }).unwrap();
    std::fs::write(root.join("release.go"), "go").unwrap();
    f.until("the notice of the job", || f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap())
        .await;
    let state = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&job], |r| r.get::<_, String>(0))?))
        .unwrap();
    let result: Value = serde_json::from_str(&state).unwrap();
    assert_eq!(result["status"], "succeeded", "{result}");
    let hash = result["output_refs"][0]["blake3"].as_str().unwrap();
    let bytes = f.service.store.get_blob(hash).unwrap().unwrap();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(receipt["output"].as_str().unwrap().trim().parse::<u32>().unwrap(), pid, "{receipt}");
    assert!(!root.join("unopened.txt").exists());
}

/// The usual shape on the scripted tool surface: the shell command runs inside run_code.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_a_script_that_is_waiting_on_its_shell_command() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}
                }),
            ),
        )
        .await
        .unwrap();
    let (shell, script) = if cfg!(windows) {
        ("power_shell", "$PID | Out-File -Encoding ascii started.pid; while (!(Test-Path release.go)) { Start-Sleep -Milliseconds 20 }; Write-Output SCRIPT_DONE")
    } else {
        ("sh", "echo $$ > started.pid; while test ! -f release.go; do sleep 0.02; done; echo SCRIPT_DONE")
    };
    let code = format!(
        "const r = await h.bash({}, {{ shell: '{shell}', timeout_ms: 600000 }}); return r.status;",
        serde_json::to_string(script).unwrap()
    );
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("script"),
            name: "run_code".into(),
            input: json!({
                "code":code,"timeout_ms":900000,"rationale":"Run a barrier-driven script for the handover test"
            }),
        }],
        vec![ModelEvent::TextDelta { text: "replacement finished".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    f.until("the process of the job", || {
        std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()
    })
    .await;
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    f.runs_finish(&sid, 2).await;
    assert_first_run_was_steered(&f, &sid);
    let job = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT id FROM job WHERE session_id=?1 AND json_extract(spec_json,'$.detach_reason')='user_steer' AND json_extract(spec_json,'$.call_id')='script'", [&sid], |r| r.get::<_,String>(0))?)
    }).unwrap();
    std::fs::write(root.join("release.go"), "go").unwrap();
    f.until("the notice of the job", || f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap())
        .await;
    let state = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&job], |r| r.get::<_, String>(0))?))
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&state).unwrap()["status"], "succeeded", "{state}");
}

/// The steer ended the first run. If the tool came back instead, the failure shows what it told the model.
#[track_caller]
fn assert_first_run_was_steered(f: &Fixture, sid: &str) {
    let requests = f.model.requests.lock().unwrap();
    let blocks = requests.iter().flat_map(|request| &request.messages).flat_map(|message| &message.blocks);
    let results: Vec<_> = blocks.filter(|block| matches!(block, Block::ToolResult { .. })).collect();
    assert_eq!(f.events(sid, "run.finished")[0]["reason"], "user_steered", "the model was told: {results:?}");
}

fn barrier_script() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("power_shell", "$PID | Out-File -Encoding ascii started.pid; while (!(Test-Path release.go)) { Start-Sleep -Milliseconds 20 }; Write-Output SCRIPT_DONE")
    } else {
        ("sh", "echo $$ > started.pid; while test ! -f release.go; do sleep 0.02; done; echo SCRIPT_DONE")
    }
}

fn steered_jobs(f: &Fixture, sid: &str) -> Vec<String> {
    f.service
        .store
        .read_with(|c| {
            let mut q = c.prepare(
                "SELECT id FROM job WHERE session_id=?1 AND json_extract(spec_json,'$.detach_reason')='user_steer'",
            )?;
            let rows = q.query_map([sid], |r| r.get::<_, String>(0))?;
            Ok(rows.map(|r| r.unwrap()).collect())
        })
        .unwrap()
}

async fn approve(f: &Fixture, sid: &str, nth: usize) {
    let id = f
        .until("the question", || {
            f.events(sid, "permission.requested").get(nth).and_then(|e| e["permission_id"].as_str().map(str::to_owned))
        })
        .await;
    f.service.permissions.reply(&f.admin, &id, PermissionDecisionKind::Once).unwrap();
}

/// Writing a file first does not pin a script to the foreground: it is handed off while it
/// waits on its command, and what it wrote before and after the steer stays revertible.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_a_script_that_already_wrote_a_file() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}
                }),
            ),
        )
        .await
        .unwrap();
    let (shell, script) = barrier_script();
    let code = format!("await h.write('pre.txt', 'pre'); const r = await h.bash({}, {{ shell: '{shell}', timeout_ms: 600000 }}); await h.write('post.txt', 'post'); return r.status;", serde_json::to_string(script).unwrap());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("script"), name:"run_code".into(), input:json!({
            "code":code,"timeout_ms":900000,"rationale":"Write, wait on a barrier, then write again for the handover test"
        }) }],
        vec![ModelEvent::TextDelta { text:"replacement finished".into() }],
        vec![ModelEvent::TextDelta { text:"job result noted".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    f.until("the process of the job", || {
        std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()
    })
    .await;
    assert_eq!(std::fs::read_to_string(root.join("pre.txt")).unwrap(), "pre");
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    f.runs_finish(&sid, 2).await;
    assert_first_run_was_steered(&f, &sid);
    assert!(!root.join("post.txt").exists(), "the script is still waiting on its command");
    let jobs = steered_jobs(&f, &sid);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let job = jobs[0].clone();
    // The hand-off names the tool call, so the UI can show it as running in the background.
    let call = f
        .events(&sid, "tool.state")
        .iter()
        .find(|e| e["name"] == "run_code")
        .and_then(|e| e["call_id"].as_str().map(str::to_owned))
        .unwrap();
    assert!(
        f.events(&sid, "job.changed")
            .iter()
            .any(|e| e["background"] == true && e["job_id"] == job.as_str() && e["call_id"] == call.as_str()),
        "{:?}",
        f.events(&sid, "job.changed")
    );
    // The steer's own turn is sealed; the script has not reported back yet.
    f.until("the checkpoint of the turn", || f.events(&sid, "checkpoint.sealed").len() == 2).await;
    let checkpoint =
        f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].as_str().unwrap().to_owned();
    std::fs::write(root.join("release.go"), "go").unwrap();
    f.until("the notice of the job", || f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap())
        .await;
    f.runs_finish(&sid, 3).await;
    let state = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&job], |r| r.get::<_, String>(0))?))
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&state).unwrap()["status"], "succeeded", "{state}");
    assert_eq!(std::fs::read_to_string(root.join("post.txt")).unwrap(), "post");
    let journalled: Vec<String> = f.service.store.read_with(|c| {
        let mut q = c.prepare("SELECT path_display FROM file_change WHERE json_extract(metadata_json,'$.bridge_job_id')=?1 AND phase='applied' ORDER BY prepared_gseq")?;
        let rows = q.query_map([&job], |r| r.get::<_,String>(0))?;
        Ok(rows.map(|r| r.unwrap()).collect())
    }).unwrap();
    assert_eq!(journalled, ["pre.txt", "post.txt"]);
    f.at_rest(&sid).await;
    assert_eq!(f.events(&sid, "checkpoint.sealed").len(), 3);
    let undo = json!({
        "session_id":sid, "target_checkpoint_id":checkpoint, "expected_seq":f.seq(&sid), "mode":"files_only"
    });
    let undo = command("undo-script", undo);
    f.service.session_context_mutate(&f.admin, "session.revert", undo).await.unwrap();
    assert!(!root.join("pre.txt").exists(), "the write made before the steer is reverted with the job");
    assert!(!root.join("post.txt").exists(), "the write made after the steer is reverted with the job");
}

/// Not only a shell command takes long. Here the call waits for a port that opens when the test says so.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_a_script_in_the_middle_of_another_long_call() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let allow = json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}});
    f.service.session_update(&f.admin, command("allow-exec", allow)).await.unwrap();
    // Bound, so that nobody else gets it, and not listening yet.
    let port = tokio::net::TcpSocket::new_v4().unwrap();
    port.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (shell, service) = barrier_script();
    let options = json!({"shell":shell,"port":port.local_addr().unwrap().port(),"ready_timeout_ms":120000});
    let code = format!(
        "const service = await h.daemon_start('service', {}, {options}); await h.daemon_stop('service'); return service.ready;",
        json!(service)
    );
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("script"),
            name: "run_code".into(),
            input: json!({"code":code,"timeout_ms":300000,"rationale":"Wait for a service for the handover test"}),
        }],
        vec![ModelEvent::TextDelta { text: "replacement finished".into() }],
        vec![ModelEvent::TextDelta { text: "job result noted".into() }],
        vec![ModelEvent::TextDelta { text: "end of the service noted".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    f.until("the process of the service", || root.join("started.pid").exists().then_some(())).await;
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    f.runs_finish(&sid, 2).await;
    assert_first_run_was_steered(&f, &sid);
    let jobs = steered_jobs(&f, &sid);
    assert_eq!(jobs.len(), 1, "{jobs:?}");

    let _listening = port.listen(1).unwrap();
    f.until("the notice of the job", || {
        f.service.store.get_job_notification(&format!("notif-job-{}", jobs[0])).unwrap()
    })
    .await;
    let state = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&jobs[0]], |r| r.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&state).unwrap()["status"], "succeeded", "{state}");
}

/// A steer that lands while the script waits for an approval cannot hand it off at that
/// moment. It is tried again, so the script moves to the background once its command runs.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_refused_during_an_approval_hands_off_once_the_command_runs() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let (shell, script) = barrier_script();
    let code = format!(
        "const r = await h.bash({}, {{ shell: '{shell}', timeout_ms: 600000 }}); return r.status;",
        serde_json::to_string(script).unwrap()
    );
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("script"), name:"run_code".into(), input:json!({
            "code":code,"timeout_ms":900000,"rationale":"Wait for an approval, then on a barrier, for the handover test"
        }) }],
        vec![ModelEvent::TextDelta { text:"replacement finished".into() }],
        vec![ModelEvent::TextDelta { text:"job result noted".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    f.until("the question", || !f.events(&sid, "permission.requested").is_empty()).await;
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(f.events(&sid, "run.finished").is_empty(), "an approval in progress is not handed off");
    assert!(steered_jobs(&f, &sid).is_empty());
    approve(&f, &sid, 0).await;
    f.until("the process of the job", || {
        std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()
    })
    .await;
    f.runs_finish(&sid, 2).await;
    assert_first_run_was_steered(&f, &sid);
    let jobs = steered_jobs(&f, &sid);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    std::fs::write(root.join("release.go"), "go").unwrap();
    f.until("the notice of the job", || {
        f.service.store.get_job_notification(&format!("notif-job-{}", jobs[0])).unwrap()
    })
    .await;
}

/// A detached script cannot ask for approval. Unless everything is approved automatically, a
/// script that has written a file therefore stays in the foreground and finishes its work.
/// `approvals` is how many requests the script raises before and after its command.
async fn script_that_wrote_keeps_the_foreground(policy: Option<&str>, before: usize, after: usize) {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    if let Some(policy) = policy {
        f.service
            .session_update(
                &f.admin,
                command(
                    "set-policy",
                    json!({
                        "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":policy}
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let (shell, script) = barrier_script();
    let code = format!("await h.write('pre.txt', 'pre'); const r = await h.bash({}, {{ shell: '{shell}', timeout_ms: 600000 }}); await h.write('post.txt', 'post'); return r.status;", serde_json::to_string(script).unwrap());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("script"),
            name: "run_code".into(),
            input: json!({
                "code":code,"timeout_ms":900000,"rationale":"Write with approval around a barrier for the handover test"
            }),
        }],
        vec![ModelEvent::TextDelta { text: "replacement finished".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    for nth in 0..before {
        approve(&f, &sid, nth).await;
    }
    f.until("the process of the job", || {
        std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()
    })
    .await;
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(f.events(&sid, "run.finished").is_empty(), "the script keeps the foreground");
    std::fs::write(root.join("release.go"), "go").unwrap();
    for nth in before..before + after {
        approve(&f, &sid, nth).await;
    }
    f.runs_finish(&sid, 2).await;
    assert_eq!(std::fs::read_to_string(root.join("post.txt")).unwrap(), "post");
    assert!(steered_jobs(&f, &sid).is_empty());
    assert_eq!(f.events(&sid, "permission.requested").len(), before + after);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_whose_writes_need_approval_is_not_handed_off() {
    // Both writes and the command ask.
    script_that_wrote_keeps_the_foreground(None, 2, 1).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_under_auto_edits_is_not_handed_off_after_a_write() {
    // Writes pass on their own, the command asks; detached, a later command could not.
    script_that_wrote_keeps_the_foreground(Some("auto_edits"), 1, 0).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_claim_failure_falls_back_but_post_dispatch_failure_is_uncertain() {
    use tokio::sync::Notify;
    for reject in ["input.dispatching", "input.delivered"] {
        let f = Fixture::new();
        let sid = f.create();
        let gate = Arc::new(Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![
                ModelEvent::ToolCall {
                    call_id: CallId::new("read-a"),
                    name: "read".into(),
                    input: json!({"path":"missing-a"}),
                },
                ModelEvent::ToolCall {
                    call_id: CallId::new("read-b"),
                    name: "read".into(),
                    input: json!({"path":"missing-b"}),
                },
            ],
            vec![ModelEvent::TextDelta { text: "after batch".into() }],
        ]);
        let first = f.service.turn_send(&f.admin, input(&sid, "first", "first", "queue")).await.unwrap();
        f.until("the next request to the model", || !f.model.started_requests.lock().unwrap().is_empty()).await;
        let next = f.service.turn_send(&f.admin, input(&sid, "second", "second", "queue")).await.unwrap();
        let handle = f.service.ensure_session(&sid).unwrap();
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1);
        assert_ne!(first["input_id"], next["input_id"]);
        f.service.store.write_with(move |tx,_| {
            tx.execute_batch(&format!("CREATE TEMP TRIGGER reject_step BEFORE INSERT ON event WHEN new.type='{reject}' BEGIN SELECT RAISE(ABORT,'input failpoint'); END;"))?;
            Ok(())
        }).unwrap();
        gate.notify_one();
        gate.notify_one();
        // Release the model's remaining events using a separate self-closing gate signal per yield.
        let drive = async {
            loop {
                gate.notify_waiters();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let verify = async {
            let (runs, uncertain) = if reject == "input.dispatching" { (2, 0) } else { (1, 1) };
            f.runs_finish(&sid, runs).await;
            assert_eq!(f.events(&sid, "input.delivered").len(), 0);
            assert_eq!(f.events(&sid, "input.uncertain").len(), uncertain);
            let committed = f.events(&sid, "run.started");
            assert_eq!(committed.len(), runs);
            if runs == 2 {
                assert_eq!(committed[1]["input_ids"], json!([next["input_id"]]));
            }
        };
        tokio::select! { _ = drive => unreachable!(), _ = verify => {} }
    }
}
