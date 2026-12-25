//! What every model API takes from a request in the same way: pictures, tools, prefetched files, cache key, identity.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use harness_types::{BlobRef, PrefetchedSlice, PreparedRequest, ProviderError};
use serde_json::{json, Value};

use crate::ImageResolver;

/// The session a prompt cache belongs to. A subagent's id is its parent's plus `-subagent-…`; the whole
/// tree shares its root's cohort, so a fork reads the prefix its parent wrote instead of missing it all.
pub(crate) fn cache_cohort(session_id: &str) -> &str {
    session_id.split_once("-subagent-").map_or(session_id, |(root, _)| root)
}

/// The `prompt_cache_key` of OpenAI and of endpoints that forward to it: requests with the same key go to the machine
/// that holds their prefix. Hashed, so that it does not show the session id.
pub(crate) fn prompt_cache_key(session_id: &str) -> String {
    let digest = blake3::hash(format!("minar-prompt-cache:{}", cache_cohort(session_id)).as_bytes());
    format!("minar-{}", &digest.to_hex()[..32])
}

/// The base64 text of a picture. A request that shows one fails when nothing can read it, so that no picture turns
/// into a description unnoticed.
pub(crate) fn resolve_image_base64(
    resolver: Option<&dyn ImageResolver>,
    blob: &BlobRef,
) -> Result<String, ProviderError> {
    let Some(resolver) = resolver else {
        return Err(ProviderError::CapabilityUnsupported {
            capability: format!("vision image blob {} cannot be sent without an ImageResolver", blob.rev_short),
        });
    };
    Ok(encode_base64(&resolver.resolve(blob)?))
}

pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub(crate) fn prefetched_text(slice: &PrefetchedSlice) -> String {
    let PrefetchedSlice { path, start_line, end_line, rev_short, verbatim_lines, .. } = slice;
    format!("[prefetch {path}:{start_line}..{end_line} @ {rev_short}]\n{verbatim_lines}")
}

/// A tool as the model APIs describe it, whichever of their formats the host used.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub fn extract_tool_definitions(tools_schema: &Value) -> Vec<ToolDefinition> {
    let Some(tools) = tools_schema.as_array().or_else(|| tools_schema.get("tools")?.as_array()) else {
        return Vec::new();
    };
    tools
        .iter()
        .filter_map(|tool| {
            let tool = tool.get("function").filter(|function| function.is_object()).unwrap_or(tool);
            Some(ToolDefinition {
                name: tool.get("name")?.as_str()?.to_owned(),
                description: tool.get("description").and_then(Value::as_str).unwrap_or_default().to_owned(),
                parameters: tool
                    .get("parameters")
                    .or_else(|| tool.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            })
        })
        .collect()
}

/// Names a step the same way however often it is sent.
pub fn build_request_key(req: &PreparedRequest) -> String {
    format!("{}:{}:{}:{}", req.session_id, req.run_id, req.step_id, req.provider_id)
}

/// The BLAKE3 hash, in hex, of a payload as it is sent.
pub fn compute_wire_hash(payload: &Value) -> Result<String, ProviderError> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|err| ProviderError::Protocol { message: format!("failed to serialize wire payload: {err}") })?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

/// The system and developer text that a prepared request really carries, whatever its API. `None` when it has none.
pub fn wire_system_prompt(payload: &Value) -> Option<String> {
    let standing = |messages: &'static str| {
        let messages = payload[messages].as_array().into_iter().flatten();
        messages.filter(|m| m["role"] == "system" || m["role"] == "developer").map(|m| &m["content"])
    };
    let places = standing("messages")
        .chain([&payload["system"], &payload["systemInstruction"]["parts"]])
        .chain(standing("input"))
        .chain([&payload["instructions"]]);
    let texts: Vec<_> = places.flat_map(texts).filter(|text| !text.is_empty()).collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

/// A content is a text, or a list of blocks that can have one.
fn texts(content: &Value) -> Vec<&str> {
    match content {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks.iter().filter_map(|block| block["text"].as_str()).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_prompt_is_found_where_each_api_has_it() {
        for (payload, prompt) in [
            (json!({"messages":[{"role":"system","content":"primary"},{"role":"user","content":"no"}]}), "primary"),
            (json!({"messages":[{"role":"system","content":[{"type":"text","text":"in a block"}]}]}), "in a block"),
            (
                json!({"system":[{"type":"text","text":"a"},{"type":"text","text":""},{"type":"text","text":"b"}]}),
                "a\n\nb",
            ),
            (json!({"system":"one text"}), "one text"),
            (
                json!({"input":[{"role":"developer","content":[{"type":"input_text","text":"standing"}]}],"instructions":"of this run"}),
                "standing\n\nof this run",
            ),
            (json!({"systemInstruction":{"parts":[{"text":"Gemini rules"}]}}), "Gemini rules"),
        ] {
            assert_eq!(wire_system_prompt(&payload).as_deref(), Some(prompt), "{payload}");
        }
        assert_eq!(wire_system_prompt(&json!({"messages":[{"role":"user","content":"hi"}]})), None);
    }
}
