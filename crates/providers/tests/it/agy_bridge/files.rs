//! What the bridge writes for `agy`: agents, the MCP registration, the capacity table.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use harness_providers::agy_bridge::{ensure_harness_mcp_registered_with, AgyBridge, AgyBridgeConfig, AgyMcpSessionEnv};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::scripted_agy::{next_item, ScriptedAgy, ScriptedSpawn};
use crate::support::temp_dir::TempDir;

#[test]
fn model_capacity_table_overrides_and_unknown_fallback() {
    use harness_providers::agy_bridge::{conversation_data_bytes, model_context_window};
    for model in ["gemini-4-carbon-high", "gemini-4-neon-high", "gemini-4-hydrogen-high"] {
        assert_eq!(model_context_window(model), 512_000);
    }
    for model in ["gemini-4-hydrogen-medium", "gemini-4-argon-medium", "unknown", "gemini-4-hydrogen-high-unknown"] {
        assert_eq!(model_context_window(model), 256_000);
    }
    let mut cfg = AgyBridgeConfig::default();
    cfg.context_windows.insert("custom".into(), 384_000);
    cfg.context_windows.insert("zero".into(), 0);
    let bridge = AgyBridge::new(cfg);
    assert_eq!(bridge.context_window("custom"), 384_000);
    assert_eq!(bridge.context_window("zero"), 256_000);
    let dir = TempDir::new();
    std::fs::create_dir(dir.join("nested")).unwrap();
    std::fs::write(dir.join("nested/data"), b"hello").unwrap();
    assert_eq!(conversation_data_bytes(&dir), 5);
    assert_eq!(conversation_data_bytes(&dir.join("missing")), 0);
    let brain = dir.join("brain");
    std::fs::create_dir_all(brain.join("conv")).unwrap();
    std::fs::create_dir_all(dir.join("conversations")).unwrap();
    std::fs::write(brain.join("conv/log"), b"12345").unwrap();
    std::fs::write(dir.join("conversations/conv.db"), b"1234567890").unwrap();
    let local = AgyBridge::new(AgyBridgeConfig { brain_dir: Some(brain), ..Default::default() });
    assert!(local.restore_conversation("test", "conv"));
    assert_eq!(local.session_data_bytes("test"), 15);
    assert_eq!(local.session_data_bytes("missing"), 0);
    assert!(local.restore_conversation("unsafe", "../elsewhere"));
    assert_eq!(local.session_data_bytes("unsafe"), 0);
}

#[test]
fn the_startup_cleanup_only_removes_agents_of_gone_sessions_of_this_database() {
    use harness_providers::agy_bridge::{cleanup_owned_harness_agents, write_owned_session_agent};
    let dir = TempDir::new();
    let owner = TempDir::new();
    let foreign = TempDir::new();
    for (sid, root) in [("live", &*owner), ("orphan", &*owner), ("foreign", &*foreign)] {
        write_owned_session_agent(&dir, sid, "keep bytes", Some(root)).unwrap();
    }
    write_owned_session_agent(&dir, "legacy", "legacy bytes", None).unwrap();
    write_owned_session_agent(&dir, "malformed", "malformed bytes", None).unwrap();
    std::fs::write(dir.join("harness-malformed/harness-owner.json"), "{").unwrap();
    write_owned_session_agent(&dir, "wrong-name", "mismatch bytes", Some(&owner)).unwrap();
    std::fs::rename(dir.join("harness-wrong-name"), dir.join("harness-renamed")).unwrap();
    // A folder without agent file or marker, and folders of other programs.
    std::fs::create_dir_all(dir.join("harness-empty")).unwrap();
    std::fs::create_dir_all(dir.join("cc-delegate-work")).unwrap();
    std::fs::write(dir.join("cc-delegate-work/agent.md"), "keep me").unwrap();
    std::fs::create_dir_all(dir.join("other-agent")).unwrap();
    let sessions = std::collections::BTreeSet::from(["live".to_owned()]);
    assert_eq!(cleanup_owned_harness_agents(&dir, &owner, &sessions).unwrap(), 1);
    assert!(!dir.join("harness-orphan").exists());
    for sid in ["live", "foreign", "legacy", "malformed", "renamed"] {
        assert!(dir.join(format!("harness-{sid}/agent.md")).is_file());
    }
    assert!(dir.join("harness-empty").is_dir() && dir.join("other-agent").is_dir());
    assert!(dir.join("cc-delegate-work/agent.md").is_file());
    // Different services cannot cross-delete; restarts preserve existing sessions.
    assert_eq!(cleanup_owned_harness_agents(&dir, &owner, &sessions).unwrap(), 0);
    assert_eq!(
        cleanup_owned_harness_agents(&dir, &foreign, &std::collections::BTreeSet::from(["foreign".into()])).unwrap(),
        0
    );
}

#[test]
fn mcp_registration_checks_existing_and_preserves_other_servers() {
    let tmp = TempDir::new();
    let cfg_path = tmp.join("mcp_config.json");
    let script_path = tmp.join("harness-tools.mjs");
    std::fs::write(&script_path, "// mock").unwrap();
    let abs = std::fs::canonicalize(&script_path).unwrap();
    let abs_norm = abs.to_string_lossy().replace('\\', "/");
    let abs_norm = abs_norm.strip_prefix("//?/").unwrap_or(&abs_norm).to_owned();

    // Missing config -> registers once
    let mut calls = 0usize;
    let added = ensure_harness_mcp_registered_with(&cfg_path, &script_path, |p| {
        calls += 1;
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "ptc": { "command": "node", "args": ["C:/ptc/server.mjs"], "disabled": false },
                    "harness": { "command": "node", "args": [p], "disabled": false }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert!(added);
    assert_eq!(calls, 1);

    // Already matching -> skips
    let added2 = ensure_harness_mcp_registered_with(&cfg_path, &script_path, |_| {
        calls += 1;
        Ok(())
    })
    .unwrap();
    assert!(!added2);
    assert_eq!(calls, 1);

    let cfg: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(cfg["mcpServers"]["ptc"]["args"][0], "C:/ptc/server.mjs");
    assert_eq!(
        cfg["mcpServers"]["harness"]["args"][0].as_str().unwrap().replace('\\', "/").to_ascii_lowercase(),
        abs_norm.to_ascii_lowercase()
    );
}

#[tokio::test]
async fn agy_launch_refreshes_catalog_and_per_tool_permissions() {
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
    let tool = "mcp__fake__echo";
    for (run, id) in [("first", Some("catalog-v1")), ("disabled", None), ("readonly", Some("readonly-v1"))] {
        let definitions = if run == "readonly" {
            harness_types::features::bridge_tool_definitions(true, true, false, true)
                .iter()
                .map(|t| json!({"name": t["name"], "description": t["description"], "inputSchema": t["parameters"]}))
                .collect()
        } else if id.is_some() {
            vec![json!({"name": tool})]
        } else {
            Vec::new()
        };
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![
                r#"{"event":"result","result":{"conversation_id":"conv-catalog","status":"SUCCESS","response":"ok"}}"#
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
                "ses-catalog",
                run,
                "gemini-4-hydrogen-low",
                tmp.to_string_lossy().as_ref(),
                vec![],
                "go",
                Some(AgyMcpSessionEnv {
                    catalog_id: id.map(str::to_owned),
                    tool_definitions: definitions.into(),
                    ..Default::default()
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        while let Some(event) = next_item(&mut stream).await {
            event.unwrap();
        }
        let calls = runner.recorded_calls.lock().unwrap();
        let launch = calls.last().unwrap();
        assert_eq!(launch.env.iter().find(|(k, _)| k == "HARNESS_MCP_CATALOG").map(|(_, v)| v.as_str()), id);
        let settings: serde_json::Value = serde_json::from_str(launch.args.last().unwrap()).unwrap();
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        assert_eq!(allow.contains(&json!(format!("mcp(harness/{tool})"))), run == "first");
        if run == "readonly" {
            assert_eq!(
                allow,
                &[
                    "read",
                    "grep",
                    "glob",
                    "report_blocker",
                    "report_safety_block",
                    "ask_parent",
                    "session_logs",
                    "run_code"
                ]
                .iter()
                .map(|name| json!(format!("mcp(harness/{name})")))
                .collect::<Vec<_>>()
            );
            let md = std::fs::read_to_string(tmp.join("agents/harness-ses-catalog/agent.md")).unwrap();
            assert!(
                md.contains("  - `run_code(")
                    && md.lines().any(|line| line.starts_with("  - `run_code(")
                        && line.contains("code: string")
                        && line.contains("rationale?: string"))
            );
            assert!(md.contains("h.session_logs") && !md.contains("h.write"));
            assert!(!md.contains("  - `bash(") && !md.contains("  - `browser("));
        }
        assert!(!launch.args.iter().any(|a| a == "--dangerously-skip-permissions"));
    }
}

#[tokio::test]
async fn a_session_has_its_agent_file_until_it_is_closed_and_the_version_is_asked_once() {
    let tmp = TempDir::new();
    let bin = tmp.join("agy.exe");
    std::fs::write(&bin, "one").unwrap();
    let agent = tmp.join("agents/harness-ses-open-1/agent.md");
    let runner = Arc::new(ScriptedAgy::new());
    let cfg = AgyBridgeConfig {
        agy_bin: Some(bin.clone()),
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    // What the turn answers does not matter here: the agent file and the version come before it.
    let turn = async || {
        let folder = tmp.to_string_lossy().into_owned();
        let layers = vec!["Follow strict rules.".to_owned()];
        let model = "gemini-4-hydrogen-low";
        let started = bridge.run_turn("ses-open-1", "run", model, folder, layers, "hi", None, CancellationToken::new());
        if let Ok(mut stream) = started.await {
            while next_item(&mut stream).await.is_some() {}
        }
        runner.versions_asked.load(Ordering::SeqCst)
    };
    assert_eq!(turn().await, 1);
    assert!(std::fs::read_to_string(&agent).unwrap().contains("Follow strict rules."));
    assert_eq!(turn().await, 1, "asking again would start a process before every turn");
    std::fs::File::options().write(true).open(&bin).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(turn().await, 2, "an update has replaced the program");
    bridge.close_session("ses-open-1");
    assert!(!agent.parent().unwrap().exists());
}
