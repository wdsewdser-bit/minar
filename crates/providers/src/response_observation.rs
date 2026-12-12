//! Host-only response identity markers. Never forward upstream IDs, quota
//! buckets, text, arguments, or arbitrary native metadata to the receipt.
use harness_types::{ModelEvent, NativeItem, TokenUsage};
use serde_json::{json, Value};

pub(super) fn marker(
    backend: &str,
    id: &str,
    phase: &str,
    counters: Value,
    tools: Value,
) -> ModelEvent {
    ModelEvent::NativeItemCaptured {
        item: NativeItem {
            backend: backend.into(),
            kind: "response_observation".into(),
            payload: json!({
                "id_hash":blake3::hash(id.as_bytes()).to_hex().as_str(),
                "phase":phase,"counters":counters,"tools":tools
            }),
        },
    }
}

pub(super) fn sdk(id: &str, phase: &str, usage: &Value, content: &Value) -> ModelEvent {
    let tools = content.as_array().map(|blocks| {
        blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                json!({
                    "id_hash":b["id"].as_str().filter(|id|!id.is_empty())
                        .map(|id|blake3::hash(id.as_bytes()).to_hex().to_string()),
                    // Keep only the name until the runtime reduces it to a class.
                    "name":b["name"].as_str()
                })
            })
            .collect::<Vec<_>>()
    });
    marker(
        "claude-bridge",
        id,
        phase,
        json!({
            "input":usage["input_tokens"].as_u64(),
            "output":usage["output_tokens"].as_u64(),
            "read":usage["cache_read_input_tokens"].as_u64(),
            "write":usage["cache_creation_input_tokens"].as_u64(),
            "short":usage["cache_creation"]["ephemeral_5m_input_tokens"].as_u64(),
            "long":usage["cache_creation"]["ephemeral_1h_input_tokens"].as_u64()
        }),
        json!(tools),
    )
}

pub(super) fn direct(
    backend: &str,
    id: &str,
    usage: Option<&TokenUsage>,
    input_known: bool,
    output_known: bool,
    read_known: bool,
    write_known: bool,
) -> ModelEvent {
    marker(
        backend,
        id,
        "direct",
        usage.map_or(Value::Null, |u| {
            json!({
                "input":(input_known && read_known).then_some(u.input_tokens),
                "output":output_known.then_some(u.output_tokens),
                "read":read_known.then_some(u.cache_read_tokens),
                "write":(u.cache_write_known && write_known).then_some(u.cache_write_tokens),
                "short":u.cache_write_5m_tokens,
                "long":u.cache_write_1h_tokens
            })
        }),
        Value::Null,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_never_copy_tool_arguments_or_raw_provider_identity() {
        let event = sdk(
            "private-provider-id",
            "assistant",
            &json!({"output_tokens":9, "credentials":"private"}),
            &json!([{"type":"tool_use","name":"bash","id":"private-id","input":"private-content"}]),
        );
        let ModelEvent::NativeItemCaptured { item } = event else {
            panic!()
        };
        assert!(!item.payload.to_string().contains("private"));
        assert_eq!(item.payload["counters"]["output"], 9);
        assert!(item.payload["counters"]["read"].is_null());
    }
}
