use std::{
    fs,
    time::{Duration, SystemTime},
};

use serde_json::json;

use super::*;
use crate::temp_dir::TempDir;

#[test]
fn the_agent_file_shows_the_parameters_of_a_tool_as_a_short_signature() {
    let tools = default_harness_tools();
    let md = build_agent_markdown("fixture", &[], ".", &tools);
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
    let md = build_agent_markdown(&agent_name, &["Be terse.".to_owned()], "D:/work", &default_harness_tools());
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
