use std::{
    fs,
    time::{Duration, SystemTime},
};

use serde_json::json;

use super::*;
use crate::temp_dir::TempDir;

fn tool(name: &str, text: &str, properties: Value) -> Value {
    json!({"name":name, "description":text, "inputSchema":{"type":"object", "properties":properties}})
}

/// What a session has in every window, and a tool of a server of the user.
fn tools_of_a_session() -> Vec<Value> {
    let limit = json!({"limit":{"type":["integer", "null"]}, "root":{"anyOf":[{"type":"string"}, {"type":"null"}]}});
    vec![
        tool(
            "run_code",
            "Runs a program.\nIt has helpers.",
            json!({"code":{"type":"string", "description":"The program."}}),
        ),
        tool("context", "Shows the window.", json!({"action":{"type":"string", "enum":["status", "new"]}})),
        tool("mcp__files__find", "Finds files.\r\n\r\nThey can be hidden.", limit),
    ]
}

/// The model of AGY gets nothing from the MCP server but the names of the tools.
#[test]
fn the_agent_file_says_what_each_tool_does_and_what_its_parameters_mean() {
    let mut tools = tools_of_a_session();
    let check = json!({"description":"How it is accepted.", "oneOf":[
        {"type":"object", "properties":{
            "command":{"type":"string", "description":"Runs in the workspace."}, "kind":{"const":"test"}
        }, "required":["command", "kind"]},
        {"type":"object", "properties":{"kind":{"const":"judgment"}}, "required":["kind"]}
    ]});
    let key = json!({"type":"string", "description":"As its producer\ncalls it."});
    let needs = json!({"type":"array", "items":{"type":"object", "properties":{"key":key}}});
    tools.insert(2, tool("card", "Plans a card.", json!({"check":check, "needs":needs})));
    let md = build_agent_markdown("fixture", &[], ".", &tools, false);
    let list = r#"
  - `run_code(code?: string)`
    - `code`: The program.
  - `context(action?: status|new)`: Shows the window. Make this the last call of a reply when you ask for a new window: a call after it may not run.
  - `card(check?: {command, kind: test} | {kind: judgment}, needs?: [{key?}])`: Plans a card.
    - `check`: How it is accepted.
    - `check.command`: Runs in the workspace.
    - `needs[].key`: As its producer
      calls it.
  - `mcp__files__find(limit?: integer|null, root?: string | null)`: Finds files.

    They can be hidden.

Harness `run_code` uses the `h.*` API."#;
    assert!(md.contains(list), "{md}");
    assert_eq!(md.matches("It has helpers.").count(), 1, "the text of run_code is long");

    let actions = json!({"action":{"type":"string", "enum":["status"]}});
    let only_status = [tool("context", "Shows the window.", actions)];
    assert!(!build_agent_markdown("fixture", &[], ".", &only_status, false).contains("the last call of a reply"));
}

/// The file is the start of every request. This is the text of the versions that only wrote signatures.
#[test]
fn a_conversation_that_began_without_descriptions_keeps_its_agent_file() {
    let layers = [" Be terse. ".to_owned(), String::new()];
    let md = build_agent_markdown("harness-old", &layers, "D:/work", &tools_of_a_session(), true);
    let older = r#"---
name: harness-old
description: Harness session execution agent (auto-generated)
mainAgent: true
excludeDefaultComponents: true
---

Working directory (workspace_root): D:/work

## Harness MCP Tools (call_mcp_tool)
You do NOT have built-in file or command execution tools. If allowed, use `call_mcp_tool` with:
- `ServerName`: `"harness"`
- `ToolName` and `Arguments`: use the names and parameter signatures below.
  - `run_code(code?: string)`
  - `context(action?: status|new)`

Harness `run_code` uses the `h.*` API. A separately configured `ptc/run_code` uses `tools.*`; do not mix their APIs.

Runs a program.
It has helpers.
All relative paths resolve inside `workspace_root`; paths outside `workspace_root` are rejected.

Be terse.
"#;
    assert_eq!(md, older);
}

#[test]
fn the_agent_file_shows_the_parameters_of_a_tool_as_a_short_signature() {
    let tools = default_harness_tools();
    let md = build_agent_markdown("fixture", &[], ".", &tools, true);
    let table: String = md.lines().filter(|line| line.starts_with("  - `")).map(|line| format!("{line}\n")).collect();
    let read = table.lines().find(|line| line.starts_with("  - `read(")).unwrap();
    assert!(read.contains("path: string") && read.contains("start?: integer"));
    let nested = json!({"type":"object", "properties":{
        "modes":{"type":"array","items":{"type":"object","properties":{
            "label":{"type":"string"}, "state":{"type":"string","enum":["a","b","c"]}
        },"required":["state"]}}
    },"required":["modes"]});
    assert_eq!(signature_fields(&nested, true), "modes: [{label?, state: a|b|c}]");
    let as_schemas: usize = tools
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap();
            format!("  - `{name}`: `{}`\n", tool["inputSchema"]).chars().count()
        })
        .sum();
    assert!(table.chars().count() * 3 < as_schemas, "signature table must stay compact");
}

#[test]
fn the_agent_file_describes_a_main_agent_that_only_has_the_harness_tools() {
    let agent_name = agent_name_for_session("ses_123/abc");
    assert_eq!(agent_name, "harness-ses_123_abc");
    let md = build_agent_markdown(&agent_name, &["Be terse.".to_owned()], "D:/work", &default_harness_tools(), false);
    assert!(md.contains("mainAgent: true"));
    assert!(md.contains("excludeDefaultComponents: true"));
    assert!(!md.contains("mcpServers:"));
    assert!(!md.contains("\ntools:"));
    assert!(md.contains("call_mcp_tool"));
    assert!(md.contains("\"harness\""));
    assert!(md.contains("read") && md.contains("write") && md.contains("bash"));
    assert!(md.contains("  - `run_code(") && md.contains("  - `subagent(") && md.contains("  - `browser("));
    assert!(md.contains("Harness `run_code` uses the `h.*` API"));
    assert!(md.contains("`ptc/run_code` uses `tools.*`"));
}

#[test]
fn a_turn_starts_with_an_empty_prompt_an_explicit_model_and_the_harness_tools_allowed() {
    let settings = build_turn_settings(&default_harness_tools(), &[]);
    assert!(!settings.contains("dangerously"));
    for tool in ["read", "write", "edit", "glob", "grep", "bash", "run_code"] {
        assert!(settings.contains(&format!("mcp(harness/{tool})")), "missing {tool}");
    }
    let argv = build_turn_argv("gemini-4-hydrogen-low", "harness-ses1", Some("conv-99"), &settings).unwrap();
    assert_eq!(argv[0], "--print=");
    assert!(argv.windows(2).any(|w| w == ["--input-format", "stream-json"]));
    assert!(argv.windows(2).any(|w| w == ["--output-format", "stream-json"]));
    assert!(argv.windows(2).any(|w| w == ["--model", "gemini-4-hydrogen-low"]));
    assert!(argv.windows(2).any(|w| w == ["--conversation", "conv-99"]));

    assert!(build_turn_argv("", "harness-ses1", None, &settings).is_err());

    let line: Value = serde_json::from_str(encode_stdin_user_message("hello world").trim()).unwrap();
    assert_eq!(line["event"], "user");
    assert_eq!(line["message"]["content"], "hello world");
}

#[test]
fn an_exhausted_quota_names_the_reset_of_its_last_empty_window() {
    let window = |remaining_fraction, reset_time: &str| {
        let [id, name, window] = [(); 3].map(|()| String::new());
        Some(QuotaWindow { id, name, window, remaining_fraction, reset_time: reset_time.into() })
    };
    let quota = |five_hour, weekly| AgyBucketQuota { bucket_id: bucket_for_model("gemini"), five_hour, weekly };
    let (soon, late) = ("2026-11-16T05:00:00Z", "2026-11-16T04:00:00-08:00");
    assert_eq!(quota(window(0.0, soon), window(0.0, late)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.0, late), window(0.0, soon)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.0, soon), window(0.5, late)).usable_again_at(), Some(soon));
    assert_eq!(quota(window(0.5, soon), window(0.0, late)).usable_again_at(), Some(late));
    assert_eq!(quota(window(0.5, soon), window(0.5, late)).usable_again_at(), Some(soon));
    assert_eq!(quota(None, None).usable_again_at(), None);
}

#[test]
fn finds_agy_in_msix_local_cache_and_prefers_newest_mtime() {
    let dir = TempDir::new();
    let write = |path: &str, age_secs| {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age_secs)).unwrap();
        path
    };
    // Without a copy in %LOCALAPPDATA%\agy, the one an MSIX package has in its cache is found.
    let cached = "Packages/Claude_pzs8sxrjxfjjc/LocalCache/Local/agy/bin/agy.exe";
    let msix = write(cached, 60);
    assert_eq!(resolve_agy_bin_in_local_app_data(&dir), Some(msix.clone()));

    // With both, the newer one wins.
    let direct = write("agy/bin/agy.exe", 120);
    assert_eq!(resolve_agy_bin_in_local_app_data(&dir), Some(msix));
    write("agy/bin/agy.exe", 30);
    assert_eq!(resolve_agy_bin_in_local_app_data(&dir), Some(direct));
}
