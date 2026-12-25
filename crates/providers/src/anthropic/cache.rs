//! Where the prompt cache ends.

use serde_json::{json, Map, Value};

/// Maximum Anthropic `cache_control` breakpoints.
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

fn is_cacheable_anthropic_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        // The API rejects a breakpoint on an empty text block.
        Some("text") => block["text"].as_str().is_some_and(|text| !text.trim().is_empty()),
        _ => true,
    }
}

fn attach_ephemeral_cache(obj: &mut Map<String, Value>, cache_ttl_secs: u64) {
    let val = if cache_ttl_secs >= 3600 {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    };
    obj.insert("cache_control".to_owned(), val);
}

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
    // A breakpoint on a thinking block is not allowed: remove any first.
    for msg in messages.iter_mut() {
        if let Some(arr) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in arr {
                if !is_cacheable_anthropic_block(block) {
                    if let Some(obj) = block.as_object_mut() {
                        obj.remove("cache_control");
                    }
                }
            }
        }
    }

    let budget = max_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    let mut used = 0usize;

    // Tools definition boundary.
    if used < budget {
        if let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
            attach_ephemeral_cache(last_tool, cache_ttl_secs);
            used += 1;
        }
    }

    // Only the stable system layers: a Role::System or SystemSquash that is added later would break the cached prefix
    // when it is folded.
    let stable_end = if stable_system_len > 0 { stable_system_len.min(system.len()) } else { system.len() };
    if used < budget && stable_end > 1 {
        if let Some(first_sys) = system.first_mut().and_then(Value::as_object_mut) {
            attach_ephemeral_cache(first_sys, cache_ttl_secs);
            used += 1;
        }
    }
    if used < budget && stable_end >= 1 {
        if let Some(last_stable_sys) = system.get_mut(stable_end - 1).and_then(Value::as_object_mut) {
            attach_ephemeral_cache(last_stable_sys, cache_ttl_secs);
            used += 1;
        }
    }

    // The last cacheable block of the request.
    if used < budget {
        if let Some(tail) = messages
            .iter_mut()
            .rev()
            .filter_map(|message| message.get_mut("content").and_then(Value::as_array_mut))
            .find_map(|blocks| blocks.iter_mut().rev().find(|block| is_cacheable_anthropic_block(block)))
            .and_then(Value::as_object_mut)
        {
            attach_ephemeral_cache(tail, cache_ttl_secs);
        }
    }
}
