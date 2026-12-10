use super::w11_review_tests::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_finished_keeps_the_shell_group_until_session_close() {
    let f = Fixture::new();
    f.service.registry.set_background_on_session_end(harness_tools::BackgroundOnSessionEnd::Stop);
    let sid = f.service.session_create(&f.admin, command("background-session", json!({
        "workspace_id": "isolated",
        "policy_id": "auto_approve",
        "features_override": {"enable_rationale": false, "soft_gate": false}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    #[cfg(windows)]
    let code = {
        let shell = "$p = Start-Process ping.exe -ArgumentList '-n 60 127.0.0.1' -NoNewWindow -PassThru; [IO.File]::WriteAllText((Join-Path (Get-Location) 'background.pid'), [string]$p.Id)";
        format!("return await h.bash({}, {{shell: 'power_shell'}});", json!(shell))
    };
    #[cfg(target_os = "linux")]
    let code = format!("return await h.bash({});", json!("sleep 30 </dev/null >/dev/null 2>&1 & echo $! > background.pid"));
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall { call_id: CallId::new("background"), name: "run_code".into(), input: json!({"code": code}) }],
        vec![ModelEvent::TextDelta { text: "background started".into() }],
    ]);
    f.service.turn_send(&f.admin, command("background-turn", json!({
        "session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "start a background command"}]
    }))).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "background started");
    tokio::time::timeout(Duration::from_secs(3), async {
        while f.events(&sid, "run.finished").is_empty() { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.expect("run.finished");
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let pid: u32 = std::fs::read_to_string(root.join("background.pid")).unwrap().trim().parse().unwrap();
    assert!(harness_tools::is_process_alive(pid));

    f.service.session_delete(&f.admin, command("delete-background-session", json!({"session_id": sid}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while harness_tools::is_process_alive(pid) { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.expect("close must stop the recorded process group");
}
