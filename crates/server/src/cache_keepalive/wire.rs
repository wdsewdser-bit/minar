//! How a cache lifetime and an output limit are written into a native request.

use super::*;

/// Rewrite only Anthropic wire cache markers, never nested application data.
pub(crate) fn set_wire_ttl(channel: ChannelKind, payload: &mut Value, ttl: u64) {
    if channel != ChannelKind::Anthropic || !matches!(ttl, 300 | 3600) {
        return;
    }
    let rewrite = |block: &mut Value| {
        let Some(marker) = block.get_mut("cache_control").and_then(Value::as_object_mut) else {
            return;
        };
        if marker.get("type").and_then(Value::as_str) != Some("ephemeral") {
            return;
        }
        if ttl == 3600 {
            marker.insert("ttl".into(), json!("1h"));
        } else {
            marker.remove("ttl");
        }
    };
    rewrite(payload);
    for key in ["tools", "system"] {
        if let Some(blocks) = payload.get_mut(key).and_then(Value::as_array_mut) {
            blocks.iter_mut().for_each(&rewrite);
        }
    }
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                blocks.iter_mut().for_each(&rewrite);
            }
        }
    }
}

pub(crate) fn minimum_output(payload: &Value) -> u64 {
    // Anthropic budgeted thinking requires max_tokens strictly greater than the unchanged budget.
    payload.pointer("/thinking/budget_tokens").and_then(Value::as_u64).map(|n| n.saturating_add(1)).unwrap_or(1)
}

pub(super) fn limit_output(payload: &mut Value) {
    let n = if payload.get("max_output_tokens").is_some() { 16 } else { minimum_output(payload) };
    if payload.get("max_output_tokens").is_some() {
        payload["max_output_tokens"] = json!(n);
        payload["store"] = json!(false);
    } else if payload.get("max_completion_tokens").is_some() {
        payload["max_completion_tokens"] = json!(n);
    } else {
        payload["max_tokens"] = json!(n);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_cap_preserves_prefix_and_thinking() {
        for body in [
            json!({"model":"m","system":[{"type":"text","text":"prefix","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"x"}],"thinking":{"type":"enabled","budget_tokens":1024},"messages":[{"role":"user","content":"unchanged"}],"max_tokens":8192}),
            json!({"model":"gpt","instructions":"same","tools":[],"reasoning":{"effort":"high"},"input":[{"role":"user","content":"same"}],"max_output_tokens":8192,"store":false}),
        ] {
            let mut after = body.clone();
            limit_output(&mut after);
            for key in ["model", "system", "tools", "thinking", "messages", "reasoning", "input", "instructions"] {
                assert_eq!(body.get(key), after.get(key), "{key}");
            }
            if after.get("max_tokens").is_some() {
                assert_eq!(after["max_tokens"], 1025);
            } else {
                assert_eq!(after["max_output_tokens"], 16);
                assert_eq!(after["store"], false);
            }
        }
    }
    #[test]
    fn ttl_does_not_rewrite_application_data() {
        let application_data = json!({"cache_control":{"type":"ephemeral","ttl":"user-value"}});
        let inert_control = json!({"type":"custom","ttl":"custom-value"});
        let mut wire = json!({
            "cache_control":{"type":"ephemeral"},
            "tools":[
                {"name":"sample","cache_control":{"type":"ephemeral","ttl":"1h"},
                 "input_schema":{"type":"object","examples":[application_data.clone()]}},
                {"name":"custom","cache_control":inert_control.clone()}
            ],
            "system":[{"type":"text","text":"prefix","cache_control":{"type":"ephemeral"}}],
            "messages":[{"role":"assistant","content":[
                {"type":"tool_use","input":application_data.clone(),"cache_control":{"type":"ephemeral"}},
                {"type":"tool_result","content":[application_data.clone()]}
            ]}]
        });

        for ttl in [300, 3600] {
            set_wire_ttl(ChannelKind::Anthropic, &mut wire, ttl);
            let long = json!("1h");
            let expected = (ttl == 3600).then_some(&long);
            for marker in [
                "/cache_control",
                "/tools/0/cache_control",
                "/system/0/cache_control",
                "/messages/0/content/0/cache_control",
            ] {
                assert_eq!(wire.pointer(marker).unwrap().get("ttl"), expected);
            }
            assert_eq!(wire["tools"][0]["input_schema"]["examples"][0], application_data);
            assert_eq!(wire["tools"][1]["cache_control"], inert_control);
            assert_eq!(wire["messages"][0]["content"][0]["input"], application_data);
            assert_eq!(wire["messages"][0]["content"][1]["content"][0], application_data);
        }
    }

    #[test]
    fn ttl_leaves_compatible_wires_and_unsupported_settings_unchanged() {
        let orig = json!({"tools":[{"cache_control":{"type":"ephemeral","ttl":"1h"}}]});
        for (channel, ttl) in
            [(ChannelKind::Responses, 300), (ChannelKind::ChatGpt, 300), (ChannelKind::Anthropic, 301)]
        {
            let mut copy = orig.clone();
            set_wire_ttl(channel, &mut copy, ttl);
            assert_eq!(copy, orig);
        }
    }

    #[test]
    fn ttl_applies_identically_without_moving_breakpoints() {
        let mut v = json!({"system":[{"text":"prefix","cache_control":{"type":"ephemeral"}}],"messages":[{"content":[{"text":"stable","cache_control":{"type":"ephemeral"}}]}]});
        set_wire_ttl(ChannelKind::Anthropic, &mut v, 3600);
        assert_eq!(v["system"][0]["cache_control"]["ttl"], "1h");
        set_wire_ttl(ChannelKind::Anthropic, &mut v, 300);
        assert!(v["system"][0]["cache_control"].get("ttl").is_none());
        assert_eq!(v["messages"][0]["content"][0]["text"], "stable");
    }
}
