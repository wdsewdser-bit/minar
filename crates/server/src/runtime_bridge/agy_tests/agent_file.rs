//! The agent file is the start of every request on AGY, so a running conversation keeps its text.

use super::windows::{answers, Session};
use super::*;
use harness_store::meta;

/// The start of the description of the tool `subagent`.
const DESCRIPTION: &str = "Dispatch isolated or parallel work";

/// A session whose bridge writes its agent files.
async fn session() -> Session {
    let s = Session::new().await;
    let registry = &s.f.service.registry;
    let agents_dir = Some(s.f._dir.path().join("agents"));
    let config = AgyBridgeConfig { agents_dir, ..registry.agy_bridge().unwrap().config().clone() };
    registry.set_agy_bridge(Arc::new(AgyBridge::with_runner(config, s.mock.clone())));
    s
}

impl Session {
    /// Runs one more turn, and returns the agent file that it left.
    async fn agent_file_after_turn(&self, turn: usize) -> String {
        self.send(&format!("turn-{turn}"), "Go on", vec![answers("first", "Done.")]).await;
        self.f.runs_finish(&self.sid, turn).await;
        let file = self.f._dir.path().join(format!("agents/harness-{}/agent.md", self.sid));
        std::fs::read_to_string(file).unwrap()
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_conversation_keeps_its_agent_file_and_the_next_window_describes_the_tools() {
    let s = session().await;
    let described = s.agent_file_after_turn(1).await;
    assert!(described.contains(DESCRIPTION) && described.contains("\n    - `resume`: "), "{described}");
    assert_eq!(s.agent_file_after_turn(2).await, described);

    // An older version wrote only the signatures, and did not note it.
    let key = format!("stable_tools:{}", s.sid);
    let made_older = s.f.service.store.write_with(move |tx, _| {
        let mut record: Value = meta::get(tx, &key)?.expect("the window is on record");
        assert_eq!(record.as_object_mut().unwrap().remove("described"), Some(json!(true)));
        record["process"] = json!("an older process");
        meta::set(tx, &key, &record)
    });
    made_older.unwrap();
    let signatures = s.agent_file_after_turn(3).await;
    assert!(signatures.contains("  - `subagent(") && !signatures.contains(DESCRIPTION), "{signatures}");
    assert_eq!(s.agent_file_after_turn(4).await, signatures);
    assert!(s.mock.last_argv().contains("--conversation first"), "{}", s.mock.last_argv());

    let window = json!({"session_id": s.sid, "expected_seq": s.f.seq(&s.sid), "mode": "skeletal_handoff"});
    s.f.service.session_context_mutate(&s.f.admin, "session.compact", command("window", window)).await.unwrap();
    assert!(s.agent_file_after_turn(5).await.contains(DESCRIPTION));
    assert!(!s.mock.last_argv().contains("--conversation"), "{}", s.mock.last_argv());
}
