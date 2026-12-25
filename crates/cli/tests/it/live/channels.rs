//! A real backend behind the real server, with a desktop and a phone in the local network. One of them loses its
//! connection in the middle of a turn, and both see the same events.
//! HARNESS_LIVE_API_URL, HARNESS_LIVE_API_KEY and HARNESS_LIVE_API_MODEL name a server with the Responses interface.

use std::net::{SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use harness_providers::agy_bridge::{default_agents_dir, remove_session_agent};
use harness_server::auth::now_ms;
use harness_types::tiers::ThinkingLevel;
use serde_json::json;

use super::config;
use crate::sessions::devices::lose_the_connection;
use crate::support::{
    command, connect_token, connect_ws, free_port, hello, local, pair_web, rpc_result, Chat, ChildGuard,
};

/// The agent of this session, which a killed server leaves in the profile of the user.
struct AgentGuard(Option<String>);

impl Drop for AgentGuard {
    fn drop(&mut self) {
        if let (Some(session_id), Some(dir)) = (&self.0, default_agents_dir()) {
            let _ = remove_session_agent(&dir, session_id);
        }
    }
}

/// An agent that another server may be using. agy knows only one place for them.
fn foreign_agent(dir: &Path) -> Option<PathBuf> {
    if !dir.exists() {
        return None;
    }
    let entries = std::fs::read_dir(dir).expect("the agents of agy").map(|entry| entry.expect("an agent"));
    let ours = |entry: &std::fs::DirEntry| {
        entry.path().is_dir() && entry.file_name().to_string_lossy().starts_with("harness-")
    };
    entries.filter(ours).map(|entry| entry.path()).next()
}

#[test]
fn an_agent_of_another_server_is_seen_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(foreign_agent(&dir.path().join("missing")), None);
    assert_eq!(foreign_agent(dir.path()), None);
    let agent = dir.path().join("harness-user-session");
    std::fs::create_dir(&agent).unwrap();
    std::fs::write(agent.join("agent.md"), "user agent").unwrap();
    assert_eq!(foreign_agent(dir.path()), Some(agent.clone()));
    assert_eq!(std::fs::read_to_string(agent.join("agent.md")).unwrap(), "user agent");
}

/// The desktop is on this computer and has the key of the server, the phone is paired in the local network.
async fn a_lost_connection(kind: &str, model: &str, desktop_sends: bool) {
    let mut config = config(kind, model);
    if let Some(dir) = default_agents_dir() {
        assert_eq!(foreign_agent(&dir), None, "another server uses agy: close its sessions first");
    }
    if kind == "responses" {
        config.providers[0].base_url = std::env::var("HARNESS_LIVE_API_URL").expect("HARNESS_LIVE_API_URL");
        config.providers[0].api_key_env = "HARNESS_LIVE_API_KEY".to_owned();
    }
    let tiers = &mut config.tiers;
    for tier in [&mut tiers.low, &mut tiers.med, &mut tiers.high, &mut tiers.xhigh] {
        tier.primary.default_thinking = ThinkingLevel::Off;
        tier.fallback = None;
    }
    let dir = tempfile::tempdir().unwrap();
    let (config_path, auth_dir) = (dir.path().join("config.json"), dir.path().join("auth"));
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let port = free_port();
    let address = harness_server::lan::primary_lan_address().expect("an address in the local network");
    let lan = SocketAddrV4::new(address, port);
    // Before the server, so that it goes after the server.
    let mut agent = AgentGuard(None);
    let mut serve = ChildGuard(
        harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(["serve", "--no-open", "--port", &port.to_string(), "--lan-address", &address.to_string()])
            .arg("--config")
            .arg(&config_path)
            .arg("--auth-dir")
            .arg(&auth_dir)
            .arg("--data-dir")
            .arg(dir.path().join("data"))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the server"),
    );
    let started = Instant::now();
    while TcpStream::connect(lan).is_err() {
        assert!(serve.0.try_wait().unwrap().is_none(), "the server ended");
        assert!(started.elapsed() < Duration::from_secs(60), "the server does not listen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let key = std::fs::read_to_string(auth_dir.join("auth.key")).unwrap();
    let desktop_connection = || async {
        let mut ws = connect_token(local(port), key.trim()).await;
        hello(&mut ws, "desktop").await;
        ws
    };
    let mut ws = desktop_connection().await;
    let features = json!({"scope": "machine", "preset": "vanilla_classic", "command": command()});
    rpc_result(&mut ws, "preset", "features.set", features).await;
    let scopes = ["read", "send", "approve"];
    let code = json!({"scopes": scopes, "ttl_seconds": 120, "label": "phone", "command": command()});
    let code = rpc_result(&mut ws, "pair", "device.pair.create", code).await;
    let cookie = pair_web(lan, code["code"].as_str().unwrap(), "phone");
    let phone_connection = || async {
        let mut ws = connect_ws(lan, &cookie).await;
        hello(&mut ws, "phone").await;
        ws
    };

    let mut desktop = Chat::create(ws, "desktop", "med").await;
    if kind == "agy" {
        agent.0 = Some(desktop.session_id.clone());
    }
    let marker = format!("marker-{}-{}", std::process::id(), now_ms());
    std::fs::write(dir.path().join("data/workspaces/desktop/marker.txt"), &marker).unwrap();
    let mut phone = Chat::follow(phone_connection().await, &desktop.session_id, None).await;
    let events = if desktop_sends {
        lose_the_connection(desktop, &mut phone, desktop_connection()).await
    } else {
        lose_the_connection(phone, &mut desktop, phone_connection()).await
    };

    let tools = events.iter().filter(|event| event["type"].as_str().unwrap().starts_with("tool."));
    let tools: Vec<_> = tools.map(|event| &event["data"]).collect();
    println!("[{kind} {model}] {} events, tools: {tools:?}", events.len());
    assert_eq!(tools.iter().filter(|tool| tool["state"] == "completed").count(), 1, "exactly one tool ran");
    assert!(tools.iter().all(|tool| tool["error"].is_null()), "{tools:?}");
    let answer =
        |event: &&serde_json::Value| event["type"] == "message.finalized" && event["data"]["role"] == "assistant";
    let answer = &events.iter().rfind(answer).expect("an answer")["data"]["text"];
    assert_eq!(answer.as_str().unwrap().trim(), marker, "the model did not read the file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a server with the Responses interface and uses its quota"]
async fn the_responses_interface_and_a_desktop_that_loses_its_connection() {
    let model = std::env::var("HARNESS_LIVE_API_MODEL").unwrap_or_else(|_| "gpt-5.6-luna".to_owned());
    a_lost_connection("responses", &model, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a login of Claude Code and uses its quota"]
async fn claude_code_and_a_phone_that_loses_its_connection() {
    a_lost_connection("claude-bridge", "haiku", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the agy tool with a login and uses its quota"]
async fn agy_and_a_phone_that_loses_its_connection() {
    // Never the model Argon: its quota is small.
    a_lost_connection("agy", "gemini-4-hydrogen-high", false).await;
}
