//! The commands that ask once and print the answer.

use serde_json::json;

use crate::support::{free_port, Client, TestServer};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn help_the_version_and_wrong_arguments_need_no_server() {
    let client = Client::new(free_port());
    let commit = include_str!(concat!(env!("OUT_DIR"), "/build_commit.txt"));
    let version = client.run(&["--version"], "").await;
    assert_eq!(version.output.trim(), format!("harness {} ({commit})", env!("CARGO_PKG_VERSION")));
    for (args, text) in [
        (&["--help"][..], "Harness CLI\n"),
        (&["help"], "harness settings"),
        (&["help", "settings"], "harness settings [SECTION]"),
        (&["settings", "--help"], "harness settings [SECTION]"),
        (&["serve", "--help"], "--port PORT"),
        (&["vacuum", "--help"], "harness vacuum --data-dir DIR"),
    ] {
        let help = client.run(args, "").await;
        assert_eq!(help.code, Some(0), "{args:?}: {}", help.notices);
        assert!(help.output.contains(text) && !help.output.contains('\u{1b}'), "{args:?}: {}", help.output);
    }
    let prompt = client.run(&["run", "--no-autostart", "--", "--help"], "").await;
    assert_eq!((prompt.code, &*prompt.output), (Some(1), ""), "a prompt after -- is no option");
    for args in [
        &["run"][..],
        &["frob"],
        &["help", "frob"],
        &["settings", "nonexistent"],
        &["settings", "--session", "s1"],
        &["keeper", "nonexistent"],
    ] {
        let refused = client.run(args, "").await;
        assert_eq!(refused.code, Some(2), "{args:?}: {}", refused.notices);
    }
    assert!(!client.home.path().join("logs").exists(), "a server was started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_show_every_section_or_the_one_that_was_asked_for() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let sections = [
        ("features", "=== Features & Presets (features) ==="),
        ("tiers", "=== Model Tiers (tiers) ==="),
        ("decision", "=== Decision API (decision) ==="),
        ("providers", "=== Providers & Accounts (providers) ==="),
        ("mcp", "=== MCP Servers (mcp) ==="),
        ("devices", "=== Devices (devices) ==="),
        ("usage", "=== Usage & Quota (usage) ==="),
        ("appearance", "=== Appearance & Language (appearance) ==="),
    ];
    let all = client.run(&["settings"], "").await;
    assert_eq!(all.code, Some(0), "{}", all.notices);
    let titles: Vec<_> = all.output.lines().filter(|line| line.starts_with("===")).collect();
    assert_eq!(titles, sections.map(|(_, title)| title));
    let all = client.run(&["settings", "--json"], "").await;
    let all: serde_json::Value = serde_json::from_str(&all.output).unwrap();
    for (section, _) in sections {
        assert!(all[section].is_object(), "{section}: {all}");
    }
    // The logins of the user of this computer are not for tests.
    assert_eq!(all["providers"]["chatgpt"]["logged_in"], false, "{}", all["providers"]["chatgpt"]);

    let one = client.run(&["settings", "tiers"], "").await;
    assert!(one.output.starts_with(sections[1].1) && one.output.contains("model-b"), "{}", one.output);
    assert_eq!(one.output.matches("===").count(), 2, "{}", one.output);
    let one = client.run(&["settings", "tiers", "--json"], "").await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&one.output).unwrap(), all["tiers"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sessions_are_the_ones_that_a_browser_lists() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let mut old = server.chat("old", "vanilla_classic").await;
    old.update(json!({"archived": true})).await;
    let _held = server.model.push_held("the first half", " and the rest");
    let mut busy = server.chat("busy", "vanilla_classic").await;
    busy.send("Work for long").await;
    busy.events_until("run.started").await;

    let ran = client.run(&["sessions"], "").await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    let mut lines = ran.output.lines().map(|line| line.split('\t').collect::<Vec<_>>());
    assert_eq!(lines.next().unwrap(), ["SESSION", "STATE", "ARCHIVED", "LAST ACTIVE", "TITLE", "WORKSPACE"]);
    let sessions = busy.call("session.list", json!({"limit": 500})).await;
    let sessions = sessions["items"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    for session in sessions {
        let line = lines.next().unwrap();
        assert_eq!(
            [line[0], line[1], line[4]],
            ["session_id", "state", "title"].map(|key| session[key].as_str().unwrap())
        );
        assert_eq!(line[2], session["archived"].to_string());
        assert!(line[3].ends_with(" UTC"), "{line:?}");
    }
    assert_eq!(lines.next(), None);
}
