use super::w11_review_tests::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_finished_keeps_the_shell_group_until_session_close() {
    let f = Fixture::new();
    f.service.registry.set_background_on_session_end(harness_tools::BackgroundOnSessionEnd::Stop);
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "background-session",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "soft_gate": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    #[cfg(windows)]
    let code = {
        let shell = "$p = Start-Process ping.exe -ArgumentList '-n 60 127.0.0.1' -NoNewWindow -PassThru; [IO.File]::WriteAllText((Join-Path (Get-Location) 'background.pid'), [string]$p.Id)";
        format!("return await h.bash({}, {{shell: 'power_shell'}});", json!(shell))
    };
    #[cfg(target_os = "linux")]
    let code =
        format!("return await h.bash({});", json!("sleep 30 </dev/null >/dev/null 2>&1 & echo $! > background.pid"));
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("background"),
            name: "run_code".into(),
            input: json!({"code": code}),
        }],
        vec![ModelEvent::TextDelta { text: "background started".into() }],
    ]);
    f.service.turn_send(&f.admin, command("background-turn", json!({
        "session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "start a background command"}]
    }))).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "background started");
    tokio::time::timeout(Duration::from_secs(15), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("run.finished");
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let pid: u32 = std::fs::read_to_string(root.join("background.pid")).unwrap().trim().parse().unwrap();
    assert!(harness_tools::is_process_alive(pid));

    f.service.session_delete(&f.admin, command("delete-background-session", json!({"session_id": sid}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while harness_tools::is_process_alive(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("close must stop the recorded process group");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_daemon_persist_reaches_daemon_manager() {
    let f = Fixture::new();
    f.service.registry.set_background_on_session_end(harness_tools::BackgroundOnSessionEnd::Stop);
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "persist-daemon-session",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "soft_gate": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    #[cfg(windows)]
    let code = r#"return await h.daemon_start('persist-test', 'ping -n 60 127.0.0.1', {shell: 'cmd', persist: true});"#;
    #[cfg(target_os = "linux")]
    let code = r#"return await h.daemon_start('persist-test', 'sleep 30', {persist: true});"#;
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("start-persistent"),
            name: "run_code".into(),
            input: json!({"code": code}),
        }],
        vec![ModelEvent::TextDelta { text: "launch finished".into() }],
    ]);
    f.service.turn_send(&f.admin, command("persist-daemon-turn", json!({
        "session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "start a persistent daemon"}]
    }))).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "launch finished");
    tokio::time::timeout(Duration::from_secs(15), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("run.finished");
    let state = f
        .events(&sid, "tool.state")
        .into_iter()
        .find(|e| e["name"] == "run_code" && matches!(e["state"].as_str(), Some("completed" | "failed")))
        .expect("terminal run_code state");

    #[cfg(target_os = "linux")]
    let delete_pid;
    {
        assert_eq!(state["state"], "completed", "{state}");
        let output: Value = serde_json::from_str(state["output"].as_str().unwrap()).unwrap();
        let pid = output["value"]["pid"].as_u64().unwrap() as u32;
        let alive = harness_tools::is_process_alive(pid);
        // Only a persistent daemon is discoverable through a new gateway for the same session.
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::default());
        gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
        let stopped = gateway.daemon_stop("persist-test").expect("stop registered daemon by id");
        assert_eq!(stopped.pid, Some(pid));
        assert!(alive, "daemon must still be alive after run.finished");
        assert!(!harness_tools::is_process_alive(pid), "explicit stop must terminate the daemon");
        #[cfg(target_os = "linux")]
        {
            delete_pid = gateway
                .daemon_start(
                    "delete-test",
                    "sleep 30",
                    harness_tools::DaemonStartOptions { persist: true, ..Default::default() },
                )
                .unwrap()
                .pid
                .unwrap();
            assert!(harness_tools::is_process_alive(delete_pid));
        }
    }

    f.service
        .session_delete(&f.admin, command("delete-persist-daemon-session", json!({"session_id": sid})))
        .await
        .unwrap();
    #[cfg(target_os = "linux")]
    tokio::time::timeout(Duration::from_secs(3), async {
        while harness_tools::is_process_alive(delete_pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deletion must not strand a persistent service");
}
