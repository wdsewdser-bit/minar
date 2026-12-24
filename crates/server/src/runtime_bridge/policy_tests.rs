use super::w11_review_tests::{command, Fixture};
use super::*;
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_modes_persist_and_apply_to_the_next_tool_call() {
    let f = Fixture::new();
    let sid = f.create();
    for (id, policy) in [("edits", "auto_edits"), ("all", "auto_approve"), ("ask", "default")] {
        f.service
            .session_update(
                &f.admin,
                command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"policy_id":policy}})),
            )
            .await
            .unwrap();
        assert_eq!(f.service.session_get(json!({"session_id":sid})).unwrap()["summary"]["policy_id"], policy);
        let runner = f.service.sessions.lock().unwrap()[&sid].tool_runner.clone();
        let sid2 = sid.clone();
        let (name, args) = if policy == "auto_edits" {
            (
                "write",
                json!({"path":"policy.txt","content":"ok","rationale":"Create the explicitly requested local test file."}),
            )
        } else {
            (
                "bash",
                json!({"cmd":"echo POLICY_OK","rationale":"Run the explicitly requested harmless local echo test."}),
            )
        };
        let count = f.events(&sid, "permission.requested").len();
        let task = tokio::spawn(async move {
            runner.execute(CallId::new(format!("{sid2}-{id}")), name.into(), args, CancellationToken::new()).await
        });
        if policy == "default" {
            tokio::time::timeout(Duration::from_secs(30), async {
                while f.events(&sid, "permission.requested").len() == count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let pid = f.events(&sid, "permission.requested").last().unwrap()["permission_id"].clone();
            f.service
                .permission_reply(&f.admin, command("allow-ask", json!({"permission_id":pid,"decision":"once"})))
                .unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(f.events(&sid, "permission.requested").len(), count + usize::from(policy == "default"));
    }
    assert_eq!(f.restart().session_get(json!({"session_id":sid})).unwrap()["summary"]["policy_id"], "default");
}
