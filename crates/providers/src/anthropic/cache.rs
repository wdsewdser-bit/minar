//! Where the prompt cache ends.

use serde_json::{json, Value};

/// Maximum Anthropic `cache_control` breakpoints.
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

/// Sets the cache breakpoints: tool definitions, stable system layers and the end of the request.
/// Content after the last breakpoint is billed at the full input price on every request, so the last
/// one follows the tail: each tool-loop step then reads what the previous step wrote and pays only for
/// what it adds. The window is append-only, so the earlier tail stays a valid prefix.
/// Thinking blocks never carry a breakpoint; at most four are used.
pub(super) fn inject_anthropic_cache_breakpoints(
    tools: &mut [Value],
    system: &mut [Value],
    stable_system_len: usize,
    messages: &mut [Value],
    max_breakpoints: usize,
    cache_ttl_secs: u64,
) {
    // Only the stable system layers: a Role::System or SystemSquash that is added later would break the cached prefix
    // when it is folded.
    let stable_end = if stable_system_len > 0 { stable_system_len.min(system.len()) } else { system.len() };
    let (first_layer, last_layer) = match &mut system[..stable_end] {
        [] => (None, None),
        [only] => (None, Some(only)),
        [first, .., last] => (Some(first), Some(last)),
    };
    let tail = messages
        .iter_mut()
        .rev()
        .filter_map(|message| message["content"].as_array_mut())
        .find_map(|blocks| blocks.iter_mut().rev().find(|block| is_cacheable_anthropic_block(block)));

    let control = if cache_ttl_secs >= 3600 {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    };
    let places = [tools.last_mut(), first_layer, last_layer, tail];
    for place in places.into_iter().flatten().take(max_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS)) {
        place["cache_control"] = control.clone();
    }
}

fn is_cacheable_anthropic_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("thinking" | "redacted_thinking") => false,
        // The API rejects a breakpoint on an empty text block.
        Some("text") => block["text"].as_str().is_some_and(|text| !text.trim().is_empty()),
        _ => true,
    }
}
