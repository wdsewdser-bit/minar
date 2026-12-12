//! Compact, non-billing, request-local response evidence. Meter checkpoints are
//! cumulative; a single SDK request can contain many distinct responses.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_SAMPLES: usize = 2048;
const MAX_CALLS: usize = 128;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Read,
    Edit,
    Execute,
    Verify,
    Ledger,
    Handoff,
    Other,
    Mixed,
    NoTool,
}

fn classify(name: &str) -> Class {
    match name
        .rsplit("__")
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "read" | "read_file" | "list_files" | "grep" | "glob" | "search" | "search_files"
        | "read_history" | "list_dir" => Class::Read,
        "apply_patch" | "edit" | "edit_file" | "write" | "write_file" | "replace" => Class::Edit,
        "bash" | "run_code" | "shell" | "run_command" => Class::Execute,
        "verify" | "verify_targets" => Class::Verify,
        "ledger_append" | "ledger" | "ledger_read" => Class::Ledger,
        "switch_window" | "request_window_switch" | "window_switch" => Class::Handoff,
        _ => Class::Other,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Sample {
    pub key: String,
    pub started_at_ms: Option<i64>,
    pub observed_at_ms: Option<i64>,
    pub direct: bool,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub read: Option<u64>,
    pub write: Option<u64>,
    pub short: Option<u64>,
    pub long: Option<u64>,
    has_content: bool,
    unknown_tools: bool,
    calls: BTreeMap<String, Class>,
}

impl Sample {
    fn add_call(&mut self, id: Option<&str>, name: &str) {
        let Some(id) = id.filter(|s| !s.is_empty()) else {
            self.unknown_tools = true;
            return;
        };
        if self.calls.len() >= MAX_CALLS && !self.calls.contains_key(id) {
            self.unknown_tools = true;
            return;
        }
        self.calls.insert(id.to_owned(), classify(name));
    }

    pub fn summary(&self) -> Option<(Class, usize)> {
        if !self.has_content || self.unknown_tools {
            return None;
        }
        let mut classes = self.calls.values().copied();
        let first = classes.next().unwrap_or(Class::NoTool);
        Some((
            if classes.all(|c| c == first) {
                first
            } else {
                Class::Mixed
            },
            self.calls.len(),
        ))
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Observations {
    pub truncated: bool,
    pub samples: Vec<Sample>,
}

fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|v| v.is_ascii_hexdigit())
}

impl Observations {
    pub fn observe<'a>(
        &mut self,
        marker: &Value,
        direct_tools: impl Iterator<Item = (&'a str, &'a str)>,
        dispatch_ms: i64,
        now: i64,
    ) {
        let Some(id) = marker["id_hash"].as_str().filter(|s| valid_hash(s)) else {
            return;
        };
        let Some(phase @ ("start" | "assistant" | "delta" | "stop" | "direct")) =
            marker["phase"].as_str()
        else {
            return;
        };
        let sample = if let Some(i) = self.samples.iter().rposition(|s| s.key == id) {
            &mut self.samples[i]
        } else {
            if self.samples.len() >= MAX_SAMPLES {
                self.truncated = true;
                return;
            }
            self.samples.push(Sample {
                key: id.to_owned(),
                ..Default::default()
            });
            self.samples.last_mut().unwrap()
        };
        match phase {
            "start" => {
                sample.started_at_ms.get_or_insert(now);
            }
            "direct" => {
                sample.started_at_ms.get_or_insert(dispatch_ms);
                sample.observed_at_ms.get_or_insert(now);
                sample.direct = true;
                sample.has_content = true;
                for (id, name) in direct_tools {
                    sample.add_call(
                        (!id.is_empty())
                            .then(|| blake3::hash(id.as_bytes()).to_hex().to_string())
                            .as_deref(),
                        name,
                    );
                }
            }
            "assistant" => {
                if let Some(tools) = marker["tools"].as_array() {
                    sample.has_content = true;
                    for tool in tools {
                        sample.add_call(
                            tool["id_hash"].as_str().filter(|s| valid_hash(s)),
                            tool["name"].as_str().unwrap_or(""),
                        );
                    }
                }
                // A split assistant snapshot need not be the last part.
                sample.observed_at_ms = Some(now);
            }
            "stop" => {
                sample.observed_at_ms = Some(now);
            }
            _ => {}
        }
        // Stream deltas and SDK snapshots describe the same counters. A later
        // smaller snapshot must not erase a known count; missing is not zero.
        let c = &marker["counters"];
        for (field, amount) in [
            (&mut sample.input, &c["input"]),
            (&mut sample.output, &c["output"]),
            (&mut sample.read, &c["read"]),
            (&mut sample.write, &c["write"]),
            (&mut sample.short, &c["short"]),
            (&mut sample.long, &c["long"]),
        ] {
            *field = (*field).max(amount.as_u64());
        }
        // A start-only frame isn't a completed response. A later terminal frame
        // can confirm a streamed count, but a dropped response remains absent.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn sdk_frames_deduplicate_by_identity_and_tools_across_fences() {
        let mut observations = Observations::default();
        let mid = "a".repeat(64);
        let tid = "c".repeat(64);
        for event in [
            json!({"id_hash":mid,"phase":"start","counters":{"input":100,"read":0}}),
            json!({"id_hash":mid,"phase":"delta","counters":{"output":23}}),
            json!({"id_hash":mid,"phase":"assistant","tools":[{"name":"mcp__harness__read_file","id_hash":tid}],"counters":{"output":2}}),
        ] {
            observations.observe(&event, std::iter::empty(), 10, 12);
        }
        let saved = serde_json::to_string(&observations).unwrap();
        assert!(!saved.contains("read_file"));
        let mut restored: Observations = serde_json::from_str(&saved).unwrap();
        restored.observe(
            &json!({"id_hash":mid,"phase":"assistant","tools":[
                {"name":"read_file","id_hash":tid},{"name":"read_file","id_hash":"d".repeat(64)}
            ]}),
            std::iter::empty(),
            10,
            21,
        );
        restored.observe(
            &json!({"id_hash":"e".repeat(64),"phase":"start"}),
            std::iter::empty(),
            10,
            30,
        );
        assert_eq!(restored.samples.len(), 2);
        let s = &restored.samples[0];
        assert_eq!(
            (s.input, s.output, s.read, s.write),
            (Some(100), Some(23), Some(0), None)
        );
        assert_eq!(s.summary(), Some((Class::Read, 2)));
        assert_eq!((s.started_at_ms, s.observed_at_ms), (Some(12), Some(21)));
        assert!(restored.samples[1].observed_at_ms.is_none());
    }
}
