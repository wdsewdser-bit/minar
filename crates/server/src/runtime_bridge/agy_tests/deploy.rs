//! `deploy_hot` on the command line of AGY: its step ends, and the turn goes on with what became of the deployment.

use super::windows::{answers, waits, Session};
use super::*;

const DEPLOY: u64 = 43;

/// A session whose model has asked for a deployment and has the answer. `next` is what it says after that.
async fn deploying(next: &str) -> Session {
    let s = Session::new().await;
    s.f.service.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    s.f.arm_on_deploy(DEPLOY);
    s.send("go", "Deploy it", vec![waits("first", "I deploy it.", 90), answers("first", next)]).await;
    s.asked(1).await;
    let queued = s.call("deploy_hot", json!({"release_dir": s.f._dir.path()})).await;
    assert_eq!(queued["ok"], true, "{queued}");
    s
}

/// The turn goes on in its conversation, and only the verdict is new to it.
async fn goes_on(s: &Session, next: &str) {
    s.f.runs_finish(&s.sid, 1).await;
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (2, 1));
    assert!(s.mock.last_argv().contains("--conversation first"), "{}", s.mock.last_argv());
    let prompt = s.mock.stdin.lock().unwrap()[1].clone();
    assert!(prompt.contains("THE VERDICT") && !prompt.contains("Deploy it"), "{prompt}");
    assert_eq!(s.said(), ["I deploy it.", next]);
    assert_eq!(s.f.events(&s.sid, "run.started").len(), 1);
    let finished = s.f.events(&s.sid, "run.finished");
    assert_eq!((finished.len(), &finished[0]["status"]), (1, &json!("succeeded")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_deploys_goes_on_in_the_new_process() {
    let s = deploying("It runs.").await;
    let new = s.f.hand_over(DEPLOY, |registry| drop(install_agy(registry, s.mock.clone()))).await;
    assert_eq!((s.mock.call_count(), s.mock.killed_count()), (1, 1), "nothing is asked before the switch is done");
    new.hot_resume_native(DEPLOY, Some(&s.sid), Some("THE VERDICT")).await.unwrap();
    goes_on(&s, "It runs.").await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_whose_deployment_is_off_hears_it() {
    let s = deploying("I look why.").await;
    s.f.service.hot_abort(DEPLOY, Some(&s.sid), "THE VERDICT").await.unwrap();
    goes_on(&s, "I look why.").await;
}
