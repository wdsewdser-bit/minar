//! Names of models, tools, folders and transcripts.

use std::path::Path;

use harness_providers::claude_bridge::{
    compute_claude_project_slug, normalize_claude_model, resolve_claude_transcript_path, restore_mcp_tool_name,
    thinking_level_to_bridge_params,
};
use harness_types::ThinkingLevel;

use crate::support::temp_dir::TempDir;

#[test]
fn models_tools_and_thinking_levels_get_the_names_of_the_bridge() {
    assert_eq!(normalize_claude_model("claude/haiku"), "claude-haiku-5-5");
    assert_eq!(normalize_claude_model("claude/fable"), "claude-fable-5-2");
    assert_eq!(normalize_claude_model("claude-haiku-5-5"), "claude-haiku-5-5");
    assert_eq!(restore_mcp_tool_name("mcp__harness__write"), "write");
    assert_eq!(restore_mcp_tool_name("other_tool"), "other_tool");
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::XHigh), (Some("high"), Some(8192)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::XHigh), (Some("xhigh"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("fable", ThinkingLevel::Max), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("claude-opus-4-6", ThinkingLevel::XHigh), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::Max), (Some("high"), Some(8192)));
    assert_eq!(thinking_level_to_bridge_params("haiku", ThinkingLevel::Off), (None, Some(0)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::Off), (Some("low"), Some(1024)));
    assert_eq!(thinking_level_to_bridge_params("opus", ThinkingLevel::Persistent), (Some("max"), Some(16384)));
    assert_eq!(thinking_level_to_bridge_params("some-haiku", ThinkingLevel::Max), (Some("high"), Some(8192)));

    let tmp = TempDir::new();
    let slug = compute_claude_project_slug(&tmp);
    assert!(!slug.contains(':') && !slug.contains('\\') && !slug.contains('/'));
    let tp = resolve_claude_transcript_path("abc-123", &tmp, Some(&tmp)).unwrap();
    assert!(tp.ends_with("abc-123.jsonl"));
}

/// Claude Code names the transcript folder in JavaScript, where an emoji counts as two characters.
#[test]
fn a_project_folder_name_counts_characters_like_node() {
    assert_eq!(compute_claude_project_slug(Path::new("/w/项目 🚀/a")), "-w-------a");
}

#[test]
fn transcript_path_rejects_unsafe_session_ids() {
    let tmp = TempDir::new();
    for bad in ["", "   ", "../escape", "a/b", "a\\b", "id with space", "id?x", "id:stream"] {
        assert!(
            resolve_claude_transcript_path(bad, &tmp, Some(&tmp)).is_none(),
            "unsafe session id must be rejected: {bad:?}"
        );
    }
    let ok = resolve_claude_transcript_path("3f51934c-30cf-4a74-bff0-5a820b22a3b7", &tmp, Some(&tmp))
        .expect("valid session id resolves");
    assert!(ok.starts_with(tmp.join("projects")));
    assert_eq!(ok.file_name().and_then(|n| n.to_str()), Some("3f51934c-30cf-4a74-bff0-5a820b22a3b7.jsonl"));
    // Even a not-yet-existing workspace yields a separator-free project slug.
    let missing = tmp.join("missing-ws");
    let slug = compute_claude_project_slug(&missing);
    assert!(!slug.contains('/') && !slug.contains('\\') && !slug.contains(':'));
}
