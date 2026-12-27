//! `store` and `load`: what a program leaves for the later ones of its session.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_loads_what_an_earlier_one_of_its_session_has_stored() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    // Each has a Node process of its own, as after a restart.
    let runner = |session: &str| {
        SessionToolRunner::new(
            session.into(),
            "isolated".into(),
            root.clone(),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::default())),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        )
    };
    let run = async |runner: &SessionToolRunner, call: &str, code: &str| {
        let arguments = json!({"code": code, "timeout_ms": 60000});
        runner.execute(CallId::new(call), "run_code".into(), arguments, CancellationToken::new()).await.output
    };
    let session = f.create();
    let other = f.service.session_create(&f.admin, command("other", json!({"workspace_id": "isolated"}))).unwrap();
    let other = other["session_id"].as_str().unwrap();
    assert_ne!(session, other);
    let first = runner(&session);
    run(&first, "1", "store('add', (a, b) => a + b); store('list', [1, 2]); store('gone', 1);").await;
    let same = run(&first, "2", "store('gone', undefined); return load('add')(...load('list'));").await;
    assert!(same.contains(r#""value":3"#), "{same}");
    let code = "return [load('add')(2, 2), load('list'), typeof load('gone')];";
    let restarted = run(&runner(&session), "3", code).await;
    assert!(restarted.contains(r#""value":[4,[1,2],"undefined"]"#), "{restarted}");
    let of_other = run(&runner(other), "4", "return typeof load('add');").await;
    assert!(of_other.contains(r#""value":"undefined""#), "{of_other}");
}
