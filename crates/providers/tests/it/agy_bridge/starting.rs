//! How a turn starts: the arguments, the sign-in, the conversation to go on with.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_providers::agy_bridge::{
    AgyBridge, AgyBridgeConfig, AgyCommandRunner, SpawnedAgyTurn, SystemAgyCommandRunner,
};
use harness_types::{BackendEvent, ProviderError};
use tokio_util::sync::CancellationToken;

use super::scripted_agy::{next_item, ScriptedAgy, ScriptedSpawn};
use crate::support::temp_dir::TempDir;

/// A signed-out AGY opens the browser by itself: the first program of that name in PATH must do nothing during a turn.
/// This only looks it up and never runs it.
#[tokio::test]
async fn a_turn_gives_agy_no_way_to_open_a_browser() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: Some(tmp.join("agents")),
            auto_register_mcp: false,
            ..AgyBridgeConfig::default()
        },
        runner.clone(),
    );
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-browser","status":"SUCCESS","response":"ok"}}"#
                .into(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let mut stream = bridge
        .run_turn(
            "ses-browser",
            "run",
            "gemini-4-hydrogen-low",
            tmp.to_string_lossy().as_ref(),
            vec![],
            "go",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(event) = next_item(&mut stream).await {
        event.unwrap();
    }
    let env = runner.recorded_calls.lock().unwrap()[0].env.clone();
    let path = env
        .into_iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map_or_else(|| std::env::var("PATH").unwrap(), |(_, value)| value);
    let mut find = if cfg!(windows) {
        let mut find = harness_process::command("where");
        find.arg("rundll32");
        find
    } else {
        let mut find = harness_process::command("sh");
        find.args(["-c", if cfg!(target_os = "macos") { "command -v open" } else { "command -v xdg-open" }]);
        find
    };
    let found = String::from_utf8(find.env("PATH", path).output().unwrap().stdout).unwrap();
    let opener = std::fs::read_to_string(found.lines().next().unwrap()).unwrap();
    assert!(matches!(opener.as_str(), "" | "#!/bin/sh\n"), "{found}: {opener}");
}

/// An AGY without a login: it asks for one and waits a minute.
fn signed_out_agy(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    let (agy, script) = (dir.join("agy.cmd"), "@echo off\r\nif \"%~1\"==\"--version\" (echo 1.6.2& exit /b 0)\r\necho Authentication required. Please visit the URL to log in:>&2\r\nping -n 60 127.0.0.1 >nul\r\n");
    #[cfg(unix)]
    let (agy, script) = (dir.join("agy"), "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.6.2 && exit 0\necho 'Authentication required. Please visit the URL to log in:' >&2\nsleep 60\n");
    std::fs::write(&agy, script).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&agy, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    agy
}

/// The process kept between turns says so too, before its start times out.
#[tokio::test]
async fn a_signed_out_agy_does_not_keep_the_next_turn_waiting() {
    let tmp = TempDir::new();
    let agy = signed_out_agy(&tmp);
    let mut resident = SystemAgyCommandRunner.spawn_resident(&agy, &[], &tmp, &[]).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(20), resident.stdout.recv()).await;
    assert_eq!(ended, Ok(None), "still waiting for a sign-in");
}

/// No browser opens any more, so a missing sign-in must be reported at once instead of after the 60 s of AGY.
#[tokio::test]
async fn a_signed_out_agy_fails_the_turn_at_once() {
    let tmp = TempDir::new();
    let agy = signed_out_agy(&tmp);
    let bridge = AgyBridge::new(AgyBridgeConfig {
        agy_bin: Some(agy),
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    });
    let mut stream = bridge
        .run_turn(
            "ses-signed-out",
            "run",
            "gemini-4-hydrogen-low",
            tmp.to_string_lossy().as_ref(),
            vec![],
            "go",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut last = None;
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = next_item(&mut stream).await {
            last = Some(event);
        }
    })
    .await;
    assert!(ended.is_ok(), "still waiting for a sign-in");
    assert!(matches!(last, Some(Err(ProviderError::AuthRequired { .. }))), "{last:?}");
}

#[tokio::test]
async fn restored_conversation_ref_is_used_after_restart() {
    let tmp = TempDir::new();
    let work_dir = tmp.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };

    let runner1 = Arc::new(ScriptedAgy::new());
    runner1.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-restart-1"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-restart-1","status":"SUCCESS","response":"hi","usage":{"input_tokens":10,"output_tokens":2,"thinking_tokens":1}}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge1 = AgyBridge::with_runner(cfg.clone(), runner1);
    let mut s1 = bridge1
        .run_turn(
            "ses-restore",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut captured = Vec::new();
    while let Some(ev) = next_item(&mut s1).await {
        if let Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) = ev {
            captured.push(backend_checkpoint_ref);
        }
    }
    assert_eq!(captured, vec!["conv-restart-1".to_owned()]);
    assert_eq!(bridge1.session_conversation_id("ses-restore").as_deref(), Some("conv-restart-1"));

    // A restarted process: the new bridge knows no session and only has the stored reference.
    let runner2 = Arc::new(ScriptedAgy::new());
    runner2.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-restart-1"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-restart-1","status":"SUCCESS","response":"resumed"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge2 = AgyBridge::with_runner(cfg, runner2.clone());
    assert_eq!(bridge2.session_conversation_id("ses-restore"), None);
    assert!(bridge2.restore_conversation("ses-restore", &captured[0]));
    let mut s2 = bridge2
        .run_turn(
            "ses-restore",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "follow up",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while next_item(&mut s2).await.is_some() {}
    let calls = runner2.recorded_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].args.windows(2).any(|w| w == ["--conversation", "conv-restart-1"]),
        "restored conversation id missing from argv: {:?}",
        calls[0].args
    );
}

#[tokio::test]
async fn initialization_wait_is_bounded_without_blocking_tokio() {
    struct SlowVersion;
    impl AgyCommandRunner for SlowVersion {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            std::thread::sleep(Duration::from_secs(2));
            Ok("slow".into())
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            unreachable!()
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            unreachable!()
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            unreachable!()
        }
    }
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            startup_timeout: Duration::from_millis(20),
            ..Default::default()
        },
        Arc::new(SlowVersion),
    );
    let started = Instant::now();
    let result = bridge
        .run_turn("slow", "r", "gemini-4-hydrogen-medium", ".", vec![], "hello", None, CancellationToken::new())
        .await;
    assert!(result.err().unwrap().to_string().contains("initialization deadline"));
    assert!(started.elapsed() < Duration::from_secs(1));
}
