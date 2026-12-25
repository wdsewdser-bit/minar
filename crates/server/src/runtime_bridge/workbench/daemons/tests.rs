use super::*;
use crate::runtime_bridge::test_support::Fixture;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_is_started_read_restarted_and_stopped() {
    let f = Fixture::new();
    let sid = f.create();
    let control = |action: &str, cmd: Option<&str>| {
        let params = json!({ "session_id": sid, "daemon_id": "web", "action": action, "cmd": cmd });
        f.service.daemon_control(&f.admin, params)
    };
    let serve = if cfg!(windows) { "echo ready && ping -n 60 127.0.0.1 >nul" } else { "echo ready && sleep 60" };
    assert_eq!(control("logs", None).unwrap_err().code, Error::not_found().code);
    let started = control("start", Some(serve)).unwrap();
    assert_eq!((&started["ok"], &started["daemon"]["state"]), (&json!(true), &json!("running")));
    assert_eq!(control("start", Some(serve)).unwrap_err().message, "DAEMON_ALREADY_RUNNING");
    f.until("the first line of the server", || {
        control("logs", None).unwrap()["lines"][0].as_str().is_some_and(|line| line.trim() == "ready")
    })
    .await;

    // Without a command a restart runs the same one again.
    let restarted = control("restart", None).unwrap();
    assert_eq!((&restarted["daemon"]["cmd"], &restarted["daemon"]["state"]), (&json!(serve), &json!("running")));
    assert_ne!(restarted["daemon"]["pid"], started["daemon"]["pid"]);
    assert_eq!(control("stop", None).unwrap()["daemon"]["state"], "stopped");
    let listed = f.service.daemon_list(json!({ "session_id": sid })).unwrap();
    assert_eq!(listed["daemons"][0]["state"], "stopped");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn looking_for_a_server_while_a_tool_is_busy_holds_up_no_other_session() {
    let f = Fixture::new();
    let sid = f.create();
    let gateway = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.gateway.clone();
    let (busy, is_busy) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let tool = std::thread::spawn({
        let gateway = gateway.clone();
        move || {
            let _call = gateway.lock().unwrap();
            busy.send(()).unwrap();
            let _ = released.recv();
        }
    });
    is_busy.await.unwrap();

    let handles = Arc::strong_count(&gateway);
    let (service, admin) = (f.service.clone(), f.admin.clone());
    let search =
        std::thread::spawn(move || service.daemon_control(&admin, json!({ "daemon_id": "web", "action": "stop" })));
    f.until("the search to reach the busy session", || Arc::strong_count(&gateway) > handles).await;
    f.until("the map of the sessions", || f.service.sessions.try_lock().is_ok()).await;

    drop(release);
    tool.join().unwrap();
    assert_eq!(search.join().unwrap().unwrap_err().code, Error::not_found().code);
}
