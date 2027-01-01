//! Native subscription-wire Persistent for GPT-6.3 Astra. Separate from
//! ordinary /responses efforts; never enable it based on a model-name guess.
use chrono::{DateTime, SecondsFormat, Utc};
use harness_types::ProviderError;
use serde_json::{json, Value};

pub const MODEL: &str = "gpt-6.3-astra";
pub const LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
pub const SESSION_HEADER: &str = "session_id";
pub const CONVERSATION_HEADER: &str = "conversation_id";
const NAMESPACE: &str = "functions";

pub(super) fn unavailable() -> ProviderError {
    ProviderError::CapabilityUnsupported {
        capability: "GPT-6.3 Astra Persistent was not advertised by the active ChatGPT account".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Policy {
    pub budget_seconds: i64,
    pub refresh_seconds: Option<i64>,
}
impl Policy {
    pub(super) fn from_model(model: &Value) -> Option<Self> {
        if model["slug"] != MODEL
            || model["visibility"] == "hide"
            || model["use_responses_lite"] != true
            || !model["supported_reasoning_levels"].as_array()?.iter().any(|v| v["effort"] == "persistent")
        {
            return None;
        }
        let budget = model.pointer("/model_messages/persistent_turn_budget")?;
        let budget_seconds = budget["budget_seconds"].as_i64()?;
        if !(1..=86_400).contains(&budget_seconds) {
            return None;
        }
        let refresh_seconds = match budget["refresh_interval_seconds"].as_i64() {
            None | Some(0) => None,
            Some(seconds) if (1..budget_seconds).contains(&seconds) => Some(seconds),
            _ => return None,
        };
        Some(Self { budget_seconds, refresh_seconds })
    }
}

pub(super) fn is_wire(payload: &Value) -> bool {
    payload["model"] == MODEL
        && payload["reasoning"]["effort"] == "disabled"
        && payload["reasoning"]["context"] == "all_turns"
}

fn item_id(kind: &str, value: &Value) -> String {
    let hash = blake3::hash(value.to_string().as_bytes()).to_hex();
    let h = hash.as_str();
    format!("{kind}_{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

pub(super) fn deadline_text(deadline: DateTime<Utc>) -> String {
    format!("The task deadline is {}.", deadline.to_rfc3339_opts(SecondsFormat::Secs, true))
}

pub(super) fn encode(payload: &mut Value, deadline: Option<DateTime<Utc>>) -> Result<(), ProviderError> {
    let object = payload.as_object_mut().ok_or_else(unavailable)?;
    if object.get("model") != Some(&json!(MODEL)) {
        return Err(unavailable());
    }
    let functions = object.remove("tools").unwrap_or_else(|| json!([]));
    let functions =
        functions.as_array().filter(|a| a.iter().all(|x| x["type"] == "function")).ok_or_else(unavailable)?;
    let instructions = object.remove("instructions");
    let input = object.get_mut("input").and_then(Value::as_array_mut).ok_or_else(unavailable)?;
    for item in input.iter_mut() {
        if item["type"] == "function_call" {
            item["namespace"] = json!(NAMESPACE);
        }
    }
    if let Some(deadline) = deadline {
        input.insert(0, json!({
        "type":"message", "role":"developer", "content":[{"type":"input_text","text":
            "<developer_instructions>Work persistently on the user's task within their scope. Verify meaningful results before finishing; stop when done or cancelled.</developer_instructions>"}],
    }));
        // The deadline moves whenever the policy refreshes it. Keep it after the append-only
        // history so a change never invalidates the cached prefix (it is always the last item).
        input.push(json!({
            "type":"message", "role":"developer", "content":[{"type":"input_text","text":deadline_text(deadline)}],
        }));
    }
    if let Some(text) = instructions.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let content = json!([{"type":"input_text","text":text}]);
        input.insert(
            0,
            json!({"type":"message", "id":item_id("msg", &content),
            "role":"developer", "content":content}),
        );
    }
    if !functions.is_empty() {
        let tools = json!([{
            "type":"namespace", "name":NAMESPACE, "description":"Minar session tools", "tools":functions,
        }]);
        input.insert(
            0,
            json!({
                "type":"additional_tools", "id":item_id("at", &tools),
                "role":"developer", "tools":tools,
            }),
        );
    }
    object.insert("reasoning".into(), json!({"effort":"disabled","context":"all_turns","summary":"auto"}));
    object.insert("tool_choice".into(), json!("auto"));
    object.insert("parallel_tool_calls".into(), json!(false));
    object.insert("include".into(), json!(["reasoning.encrypted_content"]));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_visible_catalog_support_is_eligible() {
        let mut model = json!({"slug":MODEL,"use_responses_lite":true,
            "supported_reasoning_levels":[{"effort":"max"},{"effort":"persistent"}],
            "model_messages":{"persistent_turn_budget":{"budget_seconds":86400,"refresh_interval_seconds":43200}}});
        assert_eq!(Policy::from_model(&model), Some(Policy { budget_seconds: 86400, refresh_seconds: Some(43200) }));
        model["visibility"] = json!("hide");
        assert!(Policy::from_model(&model).is_none());
        model["visibility"] = json!("list");
        model["slug"] = json!("gpt-6.2-astra");
        assert!(Policy::from_model(&model).is_none());
    }

    #[test]
    fn persistent_subscription_wire_preserves_tool_history() {
        let mut p = json!({"model":MODEL,"reasoning":{"effort":"max"},
            "input":[{"type":"function_call","call_id":"c1","name":"read","arguments":"{}"},
                     {"type":"function_call_output","call_id":"c1","output":"saved"}],
            "tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]});
        encode(&mut p, DateTime::from_timestamp(86_400, 0)).unwrap();
        assert!(is_wire(&p));
        assert!(p.get("tools").is_none());
        assert_eq!(p["input"][0]["tools"][0]["tools"][0]["name"], "read");
        assert!(p["input"][1]["content"][0]["text"].as_str().unwrap().contains("developer_instructions"));
        assert_eq!(p["input"][2]["namespace"], "functions");
        assert_eq!(p["input"][3]["output"], "saved");
        assert!(p["input"][4]["content"][0]["text"].as_str().unwrap().contains("1970-01-02T00:00:00Z"));
    }

    #[test]
    fn consecutive_steps_keep_a_byte_stable_prefix_when_deadline_refreshes() {
        let call = json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{}"});
        let out = json!({"type":"function_call_output","call_id":"c1","output":"saved"});
        let tools = json!([{"type":"function","name":"read","parameters":{"type":"object"}}]);
        let mk = |input: Vec<Value>| {
            json!({"model":MODEL,"reasoning":{"effort":"max"},
            "instructions":"sys","input":input,"tools":tools})
        };
        let mut a = mk(vec![
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
            call.clone(),
        ]);
        let mut b = mk(vec![
            a["input"][0].clone(),
            call,
            out,
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}),
        ]);
        encode(&mut a, DateTime::from_timestamp(86_400, 0)).unwrap();
        // Deadline differs (refresh) between the two steps.
        encode(&mut b, DateTime::from_timestamp(86_460, 0)).unwrap();
        let (ia, ib) = (a["input"].as_array().unwrap(), b["input"].as_array().unwrap());
        let prefix = &ia[..ia.len() - 1]; // everything except the trailing deadline item
        assert_eq!(prefix, &ib[..prefix.len()]);
        assert!(ib.last().unwrap()["content"][0]["text"].as_str().unwrap().contains("deadline"));
    }
}
