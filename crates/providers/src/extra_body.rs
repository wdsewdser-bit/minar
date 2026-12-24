//! 自定义请求参数：渠道级与模型级 JSON 深度合并 / Channel- and model-level custom request JSON, deep-merged.
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Keys owned by the harness; custom parameters can never set them (ignored at merge, rejected at save).
pub const PROTECTED_KEYS: &[&str] =
    &["model", "messages", "input", "tools", "stream", "stream_options", "tool_choice", "system", "instructions"];

pub const MAX_MODEL_ID_LEN: usize = 200;

/// Resolved custom body for one adapter. Not Debug-printed anywhere on purpose.
#[derive(Clone, Default)]
pub struct ExtraBody {
    pub channel: Option<Value>,
    pub models: BTreeMap<String, Value>,
}

impl ExtraBody {
    pub fn new(channel: Option<Value>, models: BTreeMap<String, Value>) -> Self {
        Self { channel, models }
    }
    pub fn is_empty(&self) -> bool {
        self.channel.is_none() && self.models.is_empty()
    }

    /// Merge channel then model overrides (model wins) into `payload`. Protected keys are dropped.
    pub fn apply(&self, payload: &mut Value, model_id: &str) {
        let Some(target) = payload.as_object_mut() else { return };
        for src in [self.channel.as_ref(), self.models.get(model_id)].into_iter().flatten() {
            if let Some(obj) = src.as_object() {
                merge_into(target, obj, true);
            }
        }
    }
}

fn merge_into(target: &mut Map<String, Value>, src: &Map<String, Value>, top: bool) {
    for (k, v) in src {
        if top && PROTECTED_KEYS.contains(&k.as_str()) {
            continue;
        }
        match (target.get_mut(k), v) {
            (Some(Value::Object(t)), Value::Object(s)) => merge_into(t, s, false),
            _ => {
                target.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Model id: non-empty, <=200 chars, no whitespace or control characters. '@', '/', ':' and '.' are fine.
pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= MAX_MODEL_ID_LEN && !id.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Save-time validation of a custom body: must be a JSON object without protected top-level keys.
pub fn validate_body(v: &Value) -> bool {
    v.as_object().is_some_and(|o| !o.keys().any(|k| PROTECTED_KEYS.contains(&k.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_wins_deep_merge_and_protected_ignored() {
        let eb = ExtraBody::new(
            Some(
                json!({"provider":{"order":["a"],"allow_fallbacks":false},"temperature":0.1,"model":"evil","stream":false}),
            ),
            [("m".to_owned(), json!({"provider":{"order":["b"]},"service_tier":"flex","messages":[]}))].into(),
        );
        let mut p = json!({"model":"m","stream":true,"messages":[1]});
        eb.apply(&mut p, "m");
        assert_eq!(p["provider"], json!({"order":["b"],"allow_fallbacks":false}));
        assert_eq!(p["service_tier"], "flex");
        assert_eq!(p["temperature"], 0.1);
        assert_eq!(p["model"], "m");
        assert_eq!(p["stream"], true);
        assert_eq!(p["messages"], json!([1]));
        let mut q = json!({"model":"other"});
        eb.apply(&mut q, "other");
        assert!(q.get("service_tier").is_none());
        assert_eq!(q["provider"]["order"], json!(["a"]));
    }

    #[test]
    fn ids_and_bodies() {
        for ok in ["@preset/dsk", "deepseek/deepseek-v4:floor", "a.b-c_d"] {
            assert!(valid_model_id(ok));
        }
        for bad in ["", "a b", "a\nb", &"x".repeat(201)] {
            assert!(!valid_model_id(bad));
        }
        assert!(valid_model_id(&"x".repeat(200)));
        assert!(validate_body(&json!({"provider":{}})));
        assert!(!validate_body(&json!([1])));
        assert!(!validate_body(&json!({"tools":[]})));
    }
}
