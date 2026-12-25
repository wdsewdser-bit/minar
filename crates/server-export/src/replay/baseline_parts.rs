//! The parts of a message that a baseline has sent, so that the finished message does not repeat them.

use super::*;

// A bounded dictionary of parts actually sent on this connection. References are
// emitted only for byte-identical bodies; after a reconnect the dictionary starts empty.
#[derive(Default)]
pub(super) struct BaselineParts(BTreeMap<(String, String, String), (String, String)>);

impl BaselineParts {
    pub(super) fn compact(&mut self, events: &mut [Value]) {
        for event in events {
            let kind = event["type"].as_str().unwrap_or_default();
            if !matches!(kind, "message.part" | "message.finalized") {
                continue;
            }
            let (Some(stream), Some(message)) = (event["stream_id"].as_str(), event["data"]["message_id"].as_str())
            else {
                continue;
            };
            if kind == "message.part" {
                let (Some(field @ ("text" | "reasoning")), Some(gseq), Some(text)) =
                    (event["data"]["kind"].as_str(), event["gseq"].as_str(), event["data"]["text"].as_str())
                else {
                    continue;
                };
                let key = (stream.to_owned(), message.to_owned(), field.to_owned());
                if self.0.len() >= 32 && !self.0.contains_key(&key) {
                    self.0.clear();
                }
                let (_, body) = self.0.entry(key.clone()).or_insert_with(|| (gseq.to_owned(), String::new()));
                if body.len().saturating_add(text.len()) <= 64 * 1024 {
                    body.push_str(text);
                } else {
                    self.0.remove(&key);
                }
                continue;
            }
            let mut references = serde_json::Map::new();
            for field in ["text", "reasoning"] {
                if let Some((first, body)) = self.0.remove(&(stream.to_owned(), message.to_owned(), field.to_owned())) {
                    if body.len() >= 128 && event["data"][field].as_str() == Some(body.as_str()) {
                        references.insert(field.into(), Value::String(first));
                    }
                }
            }
            if let Some(data) = event["data"].as_object_mut().filter(|_| !references.is_empty()) {
                for field in references.keys() {
                    data.remove(field);
                }
                data.insert("baseline_from_parts".into(), Value::Object(references));
            }
        }
    }
}
