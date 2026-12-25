//! The tools behind a bridge end with the server, also when nobody tells them to.
//! LIVE_PROVIDER=claude-bridge takes Claude Code instead of agy.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, TcpStream};
use std::process::Stdio;
use std::time::{Duration, Instant};

use harness_types::tiers::ThinkingLevel;
use serde_json::json;

use super::config;
use crate::support::{connect_ws, free_port, local, pair_web, Chat, ChildGuard};

/// Parent and command line of every process.
fn processes() -> BTreeMap<u32, (u32, String)> {
    let script = r#"Get-CimInstance Win32_Process | ForEach-Object { "$($_.ProcessId)|$($_.ParentProcessId)|$($_.CommandLine)" }"#;
    let list = harness_process::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .expect("powershell");
    let entry = |line: &str| {
        let mut parts = line.trim().splitn(3, '|');
        let (pid, parent) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        Some((pid, (parent, parts.next().unwrap_or("").chars().take(200).collect())))
    };
    String::from_utf8_lossy(&list.stdout).lines().filter_map(entry).collect()
}

fn descendants(root: u32) -> Vec<(u32, String)> {
    let processes = processes();
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for (pid, (of, command)) in &processes {
            if *of == parent && *pid != root {
                found.push((*pid, command.clone()));
                parents.push(*pid);
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs agy or Claude Code with a login and uses quota"]
async fn no_process_of_a_bridge_survives_a_killed_server() {
    let provider = std::env::var("LIVE_PROVIDER").unwrap_or_else(|_| "agy".to_owned());
    let model = if provider == "agy" { "gemini-4-hydrogen-low" } else { "haiku" };
    let mut config = config(&provider, model);
    let tiers = &mut config.tiers;
    for tier in [&mut tiers.low, &mut tiers.med, &mut tiers.high, &mut tiers.xhigh] {
        tier.primary.default_thinking = ThinkingLevel::Low;
    }
    let dir = tempfile::tempdir().unwrap();
    let (auth_dir, config_path, log_path) =
        (dir.path().join("auth"), dir.path().join("config.json"), dir.path().join("serve.log"));
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let port = free_port();
    let log = std::fs::File::create(&log_path).unwrap();
    let mut serve = ChildGuard(
        harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(["serve", "--no-open", "--port", &port.to_string(), "--auth-dir"])
            .arg(&auth_dir)
            .arg("--data-dir")
            .arg(dir.path().join("data"))
            .arg("--config")
            .arg(&config_path)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .stdin(Stdio::null())
            .spawn()
            .expect("the server"),
    );
    let server_pid = serve.0.id();
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
        assert!(Instant::now() < deadline, "the server did not start:\n{}", log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let key = harness_server::auth::load_or_create_key(&auth_dir).unwrap();
    let ws = connect_ws(local(port), &pair_web(local(port), &key, "shutdown-live-test")).await;
    let mut chat = Chat::open(ws, "shutdown-live-test", "med").await;
    let prompt = "Use call_mcp_tool with ServerName \"harness\" and ToolName \"bash\" exactly once: Arguments {\"cmd\": \"ping -n 90 127.0.0.1\", \"rationale\": \"long running command to verify shutdown process cleanup\"}. Then reply done.";
    chat.send_with(prompt, json!({"skip_prefetch": true})).await;

    // The tool itself and the node process that gives it the shared tools.
    let deadline = Instant::now() + Duration::from_secs(120);
    while descendants(server_pid).len() < 2 {
        assert!(Instant::now() < deadline, "the bridge started no process:\n{}", log());
        while let Ok((kind, data)) = tokio::time::timeout(Duration::from_millis(200), chat.event()).await {
            if kind == "permission.requested" {
                chat.decide(&data, "always").await;
            }
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let tracked = descendants(server_pid);
    println!("[processes] {tracked:?}");

    // Only the server is killed, not its tree: the job object has to end the rest.
    serve.0.kill().unwrap();
    serve.0.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let alive: Vec<_> = tracked.iter().filter(|(pid, _)| harness_tools::is_process_alive(*pid)).collect();
        if alive.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "these survived the server: {alive:?}\n{}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
