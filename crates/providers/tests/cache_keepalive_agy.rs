use harness_providers::*;
use harness_types::*;
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
struct Runner {
    cache_read: Mutex<Option<u64>>,
    calls: Mutex<Vec<(Vec<String>, String, Vec<(String, String)>)>>,
}
impl AgyCommandRunner for Runner {
    fn version(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("1.5.10".into())
    }
    fn usage(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("{}".into())
    }
    fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    fn spawn_turn(
        &self,
        _: &Path,
        args: &[String],
        _: &Path,
        input: &str,
        env: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        self.calls
            .lock()
            .unwrap()
            .push((args.to_vec(), input.into(), env.to_vec()));
        let id = args
            .windows(2)
            .find(|a| a[0] == "--conversation")
            .map(|a| a[1].clone())
            .unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(json!({"event":"init","conversation_id":id}).to_string())
            .unwrap();
        let mut result = json!({"event":"result","result":{"status":"SUCCESS","conversation_id":id,"usage":{"input_tokens":4,"output_tokens":1}}});
        if let Some(n) = *self.cache_read.lock().unwrap() {
            result["result"]["usage"]["cache_read_tokens"] = json!(n);
        }
        tx.send(result.to_string()).unwrap();
        drop(tx);
        Ok(SpawnedAgyTurn {
            pid: 1,
            stdout_lines: rx,
            stderr_handle: std::thread::spawn(String::new),
            wait_handle: std::thread::spawn(|| Some(0)),
            kill_fn: Box::new(|_| {}),
        })
    }
}
#[tokio::test]
async fn fork_replays_same_agent_settings_env_and_removes_copy() {
    let id = "11111111-1111-4111-8111-111111111111";
    let root = std::env::temp_dir().join(format!(
        "harness-agy-keeper-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let conv = root.join("conversations");
    let agents = root.join("agents");
    std::fs::create_dir_all(&conv).unwrap();
    std::fs::create_dir_all(&agents).unwrap();
    let src = conv.join(format!("{id}.db"));
    let db = rusqlite::Connection::open(&src).unwrap();
    db.execute_batch("CREATE TABLE trajectory_meta(trajectory_id TEXT,cascade_id TEXT);CREATE TABLE steps(idx INTEGER PRIMARY KEY,data BLOB)").unwrap();
    db.execute(
        "INSERT INTO trajectory_meta VALUES (?1,?2)",
        ["22222222-2222-4222-8222-222222222222", id],
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&src).unwrap();
    let runner = Arc::new(Runner {
        cache_read: Mutex::new(Some(8000)),
        calls: Mutex::new(vec![]),
    });
    let b = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: Some(agents.clone()),
            brain_dir: Some(root.join("brain")),
            auto_register_mcp: false,
            mcp_config_path: None,
            ..Default::default()
        },
        runner.clone(),
    );
    let sid = "keeper-test";
    b.restore_conversation(sid, id);
    let mut stream = b
        .run_turn(
            sid,
            "r",
            "gemini-4-hydrogen-low",
            root.to_string_lossy().into_owned(),
            vec!["same system".into()],
            "real",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(e) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        e.unwrap();
    }
    let agent_files = std::fs::read_dir(&agents)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    let p = b
        .cache_keepalive(
            sid.into(),
            "gemini-4-hydrogen-low".into(),
            root.to_string_lossy().into_owned(),
            vec!["same system".into()],
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(p.1, Some(true));
    for (reported, expected) in [(Some(0), Some(false)), (None, None)] {
        *runner.cache_read.lock().unwrap() = reported;
        let probe = b
            .cache_keepalive(
                sid.into(),
                "gemini-4-hydrogen-low".into(),
                root.to_string_lossy().into_owned(),
                vec!["same system".into()],
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(probe.1, expected);
    }
    assert_eq!(std::fs::read(&src).unwrap(), before);
    assert_eq!(std::fs::read_dir(&conv).unwrap().count(), 1);
    assert_eq!(
        std::fs::read_dir(&agents).unwrap().count(),
        agent_files.len()
    );
    let calls = runner.calls.lock().unwrap();
    let mut a = calls[0].0.clone();
    let mut bargs = calls[1].0.clone();
    for args in [&mut a, &mut bargs] {
        let i = args.iter().position(|v| v == "--conversation").unwrap();
        args[i + 1] = "<id>".into();
    }
    assert_eq!(a, bargs);
    assert_eq!(calls[0].2, calls[1].2);
    assert!(calls[1].1.contains("[缓存保活]"));
    drop(calls);
    b.close_session(sid);
    std::fs::remove_dir_all(root).unwrap();
}
