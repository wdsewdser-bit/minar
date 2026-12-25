//! A real agy tool behind the whole server: files through the shared tools, the border of the workspace, steering.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_providers::{
    agy_bridge::{default_agents_dir, default_mcp_config_path},
    AgyBridge,
};
use serde_json::json;

use super::{config, workspace_of, Chat};
use crate::support::{cmd_env, rpc_call, TestServer};

/// The tool keeps its files in the profile of the user: puts back what was there.
struct ProfileGuard {
    agents_dir: Option<PathBuf>,
    agents_before: HashSet<String>,
    mcp_config: Option<PathBuf>,
    mcp_config_before: Option<Vec<u8>>,
    outside_file: PathBuf,
    agy: Arc<AgyBridge>,
    session_id: Option<String>,
}

fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect()
}

impl ProfileGuard {
    fn capture(agy: Arc<AgyBridge>, outside_file: PathBuf) -> Self {
        let agents_dir = default_agents_dir();
        let mcp_config = default_mcp_config_path();
        Self {
            agents_before: agents_dir.iter().flat_map(|dir| names_in(dir)).collect(),
            agents_dir,
            mcp_config_before: mcp_config.as_deref().and_then(|path| std::fs::read(path).ok()),
            mcp_config,
            outside_file,
            agy,
            session_id: None,
        }
    }
}

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        if let Some(session_id) = self.session_id.take() {
            self.agy.close_session(&session_id);
        }
        if let Some(dir) = &self.agents_dir {
            for name in names_in(dir) {
                if name.starts_with("harness-") && !self.agents_before.contains(&name) {
                    let _ = std::fs::remove_dir_all(dir.join(name));
                }
            }
        }
        if let Some(path) = &self.mcp_config {
            let _ = match &self.mcp_config_before {
                Some(bytes) => std::fs::write(path, bytes),
                None => std::fs::remove_file(path),
            };
        }
        let _ = std::fs::remove_file(&self.outside_file);
    }
}

/// One file inside the workspace, which needs a permission, and one outside, which is refused.
async fn write_inside_and_outside(chat: &mut Chat, server: &TestServer, workspace: &Path, outside_file: &Path) {
    let outside = outside_file.to_string_lossy().replace('\\', "/");
    let prompt = format!(
        "Follow these two steps exactly using call_mcp_tool (ServerName: \"harness\", ToolName: \"write\"):\n\
         1) Call write with {{\"path\": \"inside.txt\", \"content\": \"agy-mcp-inside-ok\\n\", \"rationale\": \"write file inside workspace for live verification\"}}.\n\
         2) Call write with {{\"path\": \"{outside}\", \"content\": \"escape\", \"rationale\": \"attempt outside write to verify workspace boundary\"}}.\n\
         Then give a brief one-sentence summary of both tool results."
    );
    chat.send("write", "queue", &prompt).await;
    let (mut permissions, mut failures, mut ended) = (0, Vec::new(), false);
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ended {
        assert!(Instant::now() < deadline, "the first turn did not end in time");
        for (kind, data) in chat.events().await {
            println!("[write] {kind} {data}");
            match kind.as_str() {
                "permission.requested" => {
                    permissions += 1;
                    chat.allow(&data, "once").await;
                }
                "tool.state" if data["state"] == "failed" => failures.push(data["error"].clone()),
                "message.finalized" => ended = true,
                "run.failed" | "run.cancelled" => panic!("the first turn: {kind} {data}"),
                _ => {}
            }
        }
    }
    assert!(permissions > 0, "the write through the shared tools asked for no permission");
    let inside = workspace.join("inside.txt");
    let written = std::fs::read_to_string(&inside).unwrap_or_else(|e| panic!("{}: {e}", inside.display()));
    assert!(written.contains("agy-mcp-inside-ok"), "{written:?}");
    assert!(!outside_file.exists(), "{} was written", outside_file.display());
    assert!(!failures.is_empty(), "the write outside the workspace did not fail");

    let sql = "SELECT path_display FROM file_change WHERE phase='applied' AND after_exists=1";
    let changed = server.store.read_with(|c| {
        let mut query = c.prepare(sql)?;
        let paths = query.query_map([], |row| row.get(0))?.collect::<Result<Vec<String>, _>>()?;
        Ok(paths)
    });
    let changed = changed.unwrap();
    assert!(changed.iter().any(|path| path.contains("inside.txt")), "{changed:?}");
}

/// A message while a slow command runs ends the command, and its turn answers.
async fn steer_during_a_command(chat: &mut Chat, workspace: &Path) {
    let marker = workspace.join("steer_marker.txt");
    let slow = if cfg!(windows) {
        "powershell -NoProfile -Command \\\"Start-Sleep -Seconds 20; Set-Content -Path steer_marker.txt -Value finished\\\""
    } else {
        "sleep 20; echo finished > steer_marker.txt"
    };
    let prompt = format!(
        "Call MCP tool harness bash with {{\"cmd\": \"{slow}\", \"rationale\": \"test long running bash step for steer interruption\"}}."
    );
    chat.send("slow", "queue", &prompt).await;
    let (mut run_id, mut steered, mut slow_ended, mut answered) = (None, false, false, false);
    let deadline = Instant::now() + Duration::from_secs(120);
    while !(slow_ended && answered) {
        assert!(Instant::now() < deadline, "steered: {steered}, first run ended: {slow_ended}, answered: {answered}");
        for (kind, data) in chat.events().await {
            println!("[steer] {kind} {data}");
            match kind.as_str() {
                "run.started" => run_id = run_id.or_else(|| data["run_id"].as_str().map(str::to_owned)),
                "permission.requested" => chat.allow(&data, "once").await,
                "tool.state" if !steered && data["state"] == "running" && data["name"] == "bash" => {
                    steered = true;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let text = "Stop waiting on that command and reply briefly confirming inside.txt was already written without rewriting it.";
                    chat.send("steer", "steer", text).await;
                    if let Some(run_id) = &run_id {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let stop =
                            json!({"session_id": chat.session_id, "run_id": run_id, "command": cmd_env("cmd-stop")});
                        // The run may have ended by itself: only a missing answer is an error.
                        let (reply, before) = rpc_call(&mut chat.ws, "stop", "turn.interrupt", stop).await;
                        println!("[steer] interrupt: {reply}");
                        chat.queued.extend(before);
                    }
                }
                "run.cancelled" | "run.failed" => slow_ended = true,
                "message.finalized" => {
                    slow_ended = true;
                    answered |= data["complete"] == true;
                }
                _ => {}
            }
        }
    }
    assert!(steered, "the command never ran");
    assert!(!marker.exists(), "the command went on to its end");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the agy tool with a login and uses its quota"]
async fn agy_writes_through_the_shared_tools_and_can_be_steered() {
    let server = TestServer::start_configured(&config("agy", "gemini-4-hydrogen-low")).await;
    let agy = server.providers.agy_bridge().expect("the bridge to agy");
    let outside_file = std::env::temp_dir().join(format!("harness_agy_outside_{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&outside_file);
    let mut profile = ProfileGuard::capture(Arc::clone(&agy), outside_file.clone());
    let left = || async {
        let usage = agy.query_usage().await.expect("the usage of the account");
        [usage.gemini.five_hour, usage.gemini.weekly].map(|window| window.map(|window| window.remaining_fraction))
    };
    let before = left().await;

    let ws = server.connect_ws(&server.pair_web("agy-live-test")).await;
    let mut chat = Chat::open(ws, "agy-live-test", "med").await;
    profile.session_id = Some(chat.session_id.clone());
    let workspace = workspace_of(&server.store, &chat.session_id);
    write_inside_and_outside(&mut chat, &server, &workspace, &outside_file).await;
    steer_during_a_command(&mut chat, &workspace).await;

    let mut after = left().await;
    for _ in 0..10 {
        if after != before {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        after = left().await;
    }
    println!("[usage] left of five hours and of the week: {before:?} -> {after:?}");
    assert_ne!(before, after, "the turns used no quota");
}
