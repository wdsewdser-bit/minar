//! A real Claude Code login behind the whole server: turns go on from each other, a rewind forgets.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use harness_providers::{
    claude_bridge::{compute_claude_project_slug, resolve_claude_config_dir},
    ClaudeBridge, ClaudeTurnOptions,
};
use harness_types::{BackendEvent, ModelEvent, ThinkingLevel};
use tokio_util::sync::CancellationToken;

use super::{config, workspace_of, Chat};
use crate::support::TestServer;

/// Claude Code keeps the transcripts of this test in the profile of the user: removes them.
struct TranscriptGuard {
    claude: Arc<ClaudeBridge>,
    session_id: String,
    workspace: PathBuf,
    claude_session_id: Option<String>,
}

impl Drop for TranscriptGuard {
    fn drop(&mut self) {
        self.claude.close_session(&self.session_id);
        let (Some(id), Some(home)) = (&self.claude_session_id, resolve_claude_config_dir(None)) else { return };
        let project = home.join("projects").join(compute_claude_project_slug(&self.workspace));
        let _ = std::fs::remove_file(project.join(format!("{id}.jsonl")));
        let _ = std::fs::remove_dir_all(project.join(id));
        let copies = format!("{id}.jsonl.bak-");
        for entry in std::fs::read_dir(&project).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&copies) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        // Only when nothing else is in it.
        let _ = std::fs::remove_dir(&project);
    }
}

/// The answer to a prompt.
async fn ask(chat: &mut Chat, id: &str, prompt: &str) -> String {
    chat.send(id, "queue", prompt).await;
    let mut streamed = String::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        for (kind, data) in chat.events().await {
            println!("[{id}] {kind} {data}");
            match kind.as_str() {
                "text.delta" | "message.delta" => streamed.push_str(data["text"].as_str().unwrap_or("")),
                "message.finalized" => {
                    let blocks = data["content"].as_array().into_iter().flatten();
                    let texts =
                        blocks.filter(|block| block["type"] == "text").filter_map(|block| block["text"].as_str());
                    let whole = data["text"].as_str().map_or_else(|| texts.collect(), str::to_owned);
                    return if whole.is_empty() { streamed } else { whole };
                }
                "run.failed" | "run.cancelled" => panic!("{id}: {kind} {data}"),
                _ => {}
            }
        }
    }
    panic!("{id} did not end in time");
}

/// The bridge writes these down just after a turn.
async fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "no {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a login of Claude Code and uses its quota"]
async fn a_claude_session_that_is_rewound_forgets_the_turn_after_the_anchor() {
    let server = TestServer::start_configured(&config("claude-bridge", "haiku")).await;
    let claude = server.providers.claude_bridge().expect("the bridge to Claude Code");
    let check = claude.startup_self_check().await;
    println!("[check] {check:?}");
    assert!(check.available && check.rewind_available && check.can_tail_strip_thinking, "{check:?}");

    let ws = server.connect_ws(&server.pair_web("claude-live-test")).await;
    let mut chat = Chat::open(ws, "claude-live-test", "low").await;
    let session_id = chat.session_id.clone();
    let mut transcripts = TranscriptGuard {
        claude: Arc::clone(&claude),
        session_id: session_id.clone(),
        workspace: workspace_of(&server.store, &session_id),
        claude_session_id: None,
    };

    let prompt = "Remember the secret codeword: ORANGE. Do not use any tools. Reply with exactly: OK_ORANGE";
    println!("[first] {:?}", ask(&mut chat, "first", prompt).await);
    let claude_session = wait_for("Claude session", || claude.claude_session_id(&session_id)).await;
    transcripts.claude_session_id = Some(claude_session.clone());
    let after_first = wait_for("anchor of the first turn", || claude.session_safe_rewind_anchor(&session_id)).await;

    let prompt = "Forget the previous codeword completely. The new codeword is now PURPLE_99. Do not use any tools. Reply with exactly: OK_PURPLE";
    println!("[second] {:?}", ask(&mut chat, "second", prompt).await);
    let other = |anchor: &String| *anchor != after_first;
    wait_for("anchor of the second turn", || claude.session_safe_rewind_anchor(&session_id).filter(other)).await;

    // The third turn starts again after the answer to the first, as a rewind does: the second never happened.
    let mut options = ClaudeTurnOptions::with_thinking(ThinkingLevel::Low);
    options.resume_session_at = Some(after_first.clone());
    options.restore_session_id = Some(claude_session);
    let mut rewound = claude
        .run_turn_with_options(
            session_id.clone(),
            "live-rewind",
            "haiku",
            transcripts.workspace.to_string_lossy().into_owned(),
            Vec::new(),
            "What is the secret codeword we agreed on earlier? Do not use any tools. Reply with the single codeword only.",
            options,
            CancellationToken::new(),
        )
        .await
        .expect("a turn that starts again after the first");
    let mut answer = String::new();
    while let Some(event) = rewound.next().await {
        if let BackendEvent::Model(ModelEvent::TextDelta { text }) = event.expect("the rewound turn") {
            answer.push_str(&text);
        }
    }
    let answer = answer.to_ascii_uppercase();
    assert!(answer.contains("ORANGE") && !answer.contains("PURPLE"), "{answer:?}");
}
