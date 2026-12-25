//! The Claude models: the bundled list, or the one the user keeps in the data directory.

use serde::Deserialize;

use super::entry::AnthropicThinkingMode;

/// Claude models used when the subscription cannot be asked, and those known to work although it does not list them.
#[derive(Deserialize)]
pub(super) struct ClaudeModel {
    pub(super) id: String,
    pub(super) context: u64,
    pub(super) output: u64,
    pub(super) thinking: AnthropicThinkingMode,
    pub(super) prices: Option<[f64; 2]>,
    #[serde(default)]
    pub(super) aliases: Vec<String>,
    #[serde(default)]
    fallback: bool,
    #[serde(default)]
    supplemental: bool,
    pub(super) native_alias: Option<String>,
}

static MODEL_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Call before constructing the first capability table, including with --data-dir.
pub fn set_model_data_dir(dir: &std::path::Path) {
    let _ = MODEL_DIR.set(dir.to_owned());
}

pub(super) static CLAUDE_MODELS: std::sync::LazyLock<Vec<ClaudeModel>> = std::sync::LazyLock::new(|| {
    let default_dir = || harness_process::harness_home().map(|home| home.join("data"));
    if let Some(dir) = MODEL_DIR.get().cloned().or_else(default_dir) {
        let path = dir.join("claude-models.json");
        if let Ok(raw) = std::fs::read_to_string(path) {
            match serde_json::from_str::<Vec<ClaudeModel>>(&raw) {
                Ok(rows) if !rows.is_empty() => return rows,
                _ => eprintln!("Invalid claude-models.json; using bundled catalog"),
            }
        }
    }
    serde_json::from_str(include_str!("../claude-models.json")).expect("bundled Claude models")
});

pub static CLAUDE_FALLBACK: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| CLAUDE_MODELS.iter().filter(|m| m.fallback).map(|m| m.id.as_str()).collect());

pub static CLAUDE_KNOWN_AVAILABLE: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| CLAUDE_MODELS.iter().filter(|m| m.supplemental).map(|m| m.id.as_str()).collect());
