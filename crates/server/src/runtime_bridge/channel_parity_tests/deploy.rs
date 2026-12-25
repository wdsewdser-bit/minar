//! `deploy_hot` on Claude's command line: the step of the client ends, and the turn goes on with what became of the
//! deployment.

use super::new_window::{said, MODEL};
use super::*;

const DEPLOY: u64 = 43;

fn turns(dir: &Path) -> Vec<Value> {
    let turns = std::fs::read_to_string(dir.join("turns.jsonl")).unwrap();
    turns.lines().map(|turn| serde_json::from_str(turn).unwrap()).collect()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_of_claude_on_its_command_line_that_deploys_goes_on_with_the_verdict() {
    for switched in [true, false] {
        let channels = Channels::new().await;
        let f = &channels.f;
        let dir = f._dir.path().join("deploy");
        channels.use_script(ClaudeInteractive, &dir, MODEL);
        f.arm_on_deploy(DEPLOY);
        let sid = channels.open(ClaudeInteractive, "deploy", false).await;
        let turn =
            json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "Deploy it."}]});
        f.service.turn_send(&f.admin, command("deploy", turn)).await.unwrap();
        let queued = || serde_json::from_slice(&std::fs::read(dir.join("queued.json")).ok()?).ok();
        let queued: Value = f.until("the answer to deploy_hot", queued).await;
        assert_eq!(queued["answer"]["ok"], true, "{queued}");

        if switched {
            let register = |registry: &ProviderRegistry| {
                registry.register(f.service.registry.get_provider("claude").unwrap());
                registry.set_claude_bridge(scripted(ClaudeInteractive, &dir));
            };
            let new = f.hand_over(DEPLOY, register).await;
            assert_eq!(turns(&dir).len(), 1, "nothing is asked before the switch is done");
            new.hot_resume_native(DEPLOY, Some(&sid), Some("THE VERDICT")).await.unwrap();
        } else {
            f.service.hot_abort(DEPLOY, Some(&sid), "THE VERDICT").await.unwrap();
        }
        f.runs_finish(&sid, 1).await;

        let turns = turns(&dir);
        assert_eq!(turns.len(), 2, "switched: {switched}");
        assert_eq!(turns[1]["session_id"], queued["session_id"], "the conversation goes on");
        let prompt = turns[1]["prompt"].as_str().unwrap();
        assert!(prompt.contains("THE VERDICT") && !prompt.contains("Deploy it."), "{prompt}");
        assert_eq!(said(f, &sid), ["Looking.", "Done."]);
        assert_eq!(f.events(&sid, "run.started").len(), 1);
        let finished = f.events(&sid, "run.finished");
        assert_eq!((finished.len(), &finished[0]["status"]), (1, &json!("succeeded")));
        channels.gateway.abort();
    }
}
