use super::*;
use super::w11_review_tests::{Fixture, command};

async fn until<T>(mut predicate: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(value) = predicate() { return value; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("test barrier was not reached")
}

fn input(sid: &str, command_id: &str, text: &str, delivery: &str) -> Value {
    command(command_id, json!({"session_id":sid,"content":[{"type":"text","text":text}],"skip_prefetch":true,"delivery":delivery}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_the_same_shell_and_does_not_start_the_unopened_call() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service.session_update(&f.admin, command("allow-exec", json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}
    }))).await.unwrap();
    let (shell, script, unopened) = if cfg!(windows) {
        ("power_shell", "$PID | Out-File -Encoding ascii started.pid; while (!(Test-Path release.go)) { Start-Sleep -Milliseconds 20 }; Write-Output $PID", "Set-Content unopened.txt BAD")
    } else {
        ("sh", "echo $$ > started.pid; while test ! -f release.go; do sleep 0.02; done; echo $$", "echo BAD > unopened.txt")
    };
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("worker"), name:"bash".into(), input:json!({
            "cmd":script,"shell":shell,"foreground_wait_ms":60000,"timeout_ms":90000,"rationale":"Run a barrier-driven worker for the handover test"
        }) }, ModelEvent::ToolCall { call_id: CallId::new("unopened"), name:"bash".into(), input:json!({
            "cmd":unopened,"shell":shell,"rationale":"This unstarted command must never run"
        }) }],
        vec![ModelEvent::TextDelta { text:"replacement finished".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start shell", "queue")).await.unwrap();
    let pid = until(|| std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()).await;
    let steer = input(&sid, "interrupt-input", "follow-up", "steer");
    let acceptance = f.service.turn_send(&f.admin, steer.clone()).await.unwrap();
    assert_eq!(f.service.turn_send(&f.admin, steer).await.unwrap(), acceptance);
    until(|| (f.events(&sid,"run.finished").len() == 2).then_some(())).await;
    assert!(!root.join("unopened.txt").exists());
    assert_eq!(f.events(&sid,"input.enqueued").len(), 2);
    assert_eq!(f.events(&sid,"run.finished")[0]["reason"], "user_steered");
    let job = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT id FROM job WHERE session_id=?1 AND json_extract(spec_json,'$.detach_reason')='user_steer' AND json_extract(spec_json,'$.call_id')='worker'", [&sid], |r| r.get::<_,String>(0))?)
    }).unwrap();
    std::fs::write(root.join("release.go"), "go").unwrap();
    until(|| f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap()).await;
    let state = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&job], |r| r.get::<_,String>(0))?)
    }).unwrap();
    let result: Value = serde_json::from_str(&state).unwrap();
    assert_eq!(result["status"], "succeeded", "{result}");
    let hash = result["output_refs"][0]["blake3"].as_str().unwrap();
    let bytes = f.service.store.get_blob(hash).unwrap().unwrap();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(receipt["output"].as_str().unwrap().trim().parse::<u32>().unwrap(), pid, "{receipt}");
    assert!(!root.join("unopened.txt").exists());
}

/// The usual shape on the scripted tool surface: the shell command runs inside run_code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_hands_off_a_script_that_is_waiting_on_its_shell_command() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service.session_update(&f.admin, command("allow-exec", json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":"auto_approve"}
    }))).await.unwrap();
    let (shell, script) = if cfg!(windows) {
        ("power_shell", "$PID | Out-File -Encoding ascii started.pid; while (!(Test-Path release.go)) { Start-Sleep -Milliseconds 20 }; Write-Output SCRIPT_DONE")
    } else {
        ("sh", "echo $$ > started.pid; while test ! -f release.go; do sleep 0.02; done; echo SCRIPT_DONE")
    };
    let code = format!("const r = await h.bash({}, {{ shell: '{shell}', timeout_ms: 60000 }}); return r.status;", serde_json::to_string(script).unwrap());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("script"), name:"run_code".into(), input:json!({
            "code":code,"timeout_ms":90000,"rationale":"Run a barrier-driven script for the handover test"
        }) }],
        vec![ModelEvent::TextDelta { text:"replacement finished".into() }],
    ]);
    f.service.turn_send(&f.admin, input(&sid, "initial", "start script", "queue")).await.unwrap();
    until(|| std::fs::read_to_string(root.join("started.pid")).ok()?.trim().parse::<u32>().ok()).await;
    f.service.turn_send(&f.admin, input(&sid, "interrupt-input", "follow-up", "steer")).await.unwrap();
    until(|| (f.events(&sid,"run.finished").len() == 2).then_some(())).await;
    assert_eq!(f.events(&sid,"run.finished")[0]["reason"], "user_steered");
    let job = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT id FROM job WHERE session_id=?1 AND json_extract(spec_json,'$.detach_reason')='user_steer' AND json_extract(spec_json,'$.call_id')='script'", [&sid], |r| r.get::<_,String>(0))?)
    }).unwrap();
    std::fs::write(root.join("release.go"), "go").unwrap();
    until(|| f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap()).await;
    let state = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [&job], |r| r.get::<_,String>(0))?)
    }).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&state).unwrap()["status"], "succeeded", "{state}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_claim_failure_falls_back_but_post_dispatch_failure_is_uncertain() {
    use tokio::sync::Notify;
    for reject in ["input.dispatching", "input.delivered"] {
        let f = Fixture::new();
        let sid = f.create();
        let gate = Arc::new(Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall { call_id: CallId::new("read-a"), name:"read".into(), input:json!({"path":"missing-a"}) },
                 ModelEvent::ToolCall { call_id: CallId::new("read-b"), name:"read".into(), input:json!({"path":"missing-b"}) }],
            vec![ModelEvent::TextDelta { text:"after batch".into() }],
        ]);
        let first = f.service.turn_send(&f.admin, input(&sid, "first", "first", "queue")).await.unwrap();
        until(|| (!f.model.started_requests.lock().unwrap().is_empty()).then_some(())).await;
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
        let drive = async { loop { gate.notify_waiters(); tokio::time::sleep(Duration::from_millis(5)).await; } };
        let verify = async {
            let (runs, uncertain) = if reject == "input.dispatching" { (2, 0) } else { (1, 1) };
            until(|| (f.events(&sid,"run.finished").len() == runs).then_some(())).await;
            assert_eq!(f.events(&sid,"input.delivered").len(), 0);
            assert_eq!(f.events(&sid,"input.uncertain").len(), uncertain);
            let committed = f.events(&sid,"run.started");
            assert_eq!(committed.len(), runs);
            if runs == 2 { assert_eq!(committed[1]["input_ids"], json!([next["input_id"]])); }
        };
        tokio::select! { _ = drive => unreachable!(), _ = verify => {} }
    }
}
