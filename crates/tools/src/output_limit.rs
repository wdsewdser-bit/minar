//! Head/tail budgets shared by text projections and bounded pipe readers.
use std::collections::VecDeque;

pub const MARK: &str = "\n[output truncated: middle omitted]\n";
/// Only a clipped h.read leaves this one, so h.write can tell a file with a hole from shortened shell output.
pub const READ_MARK: &str = "\n[h.read omitted the middle of this file]\n";
pub const MODEL_CHARS: usize = 16_000;

pub fn bounds(text: &str, cap: usize) -> (usize, usize) {
    let head = cap * 7 / 10;
    let left = text.char_indices().nth(head).map_or(text.len(), |(i, _)| i);
    let right = text.char_indices().rev().nth(cap - head).map_or(0, |(i, c)| i + c.len_utf8());
    (left, right)
}

pub fn clip(text: &str, cap: usize) -> String {
    clip_with(text, cap, MARK)
}

pub fn clip_with(text: &str, cap: usize, mark: &str) -> String {
    if text.len() <= cap || text.chars().nth(cap).is_none() {
        return text.to_owned();
    }
    let (left, right) = bounds(text, cap.saturating_sub(mark.len()));
    format!("{}{mark}{}", &text[..left], &text[right..])
}

/// Limit a serialized response without breaking JSON, preserving the status and
/// evidence handle even when one or both streams are very large.
pub fn bash_model_output(raw: &str) -> String {
    use serde_json::{json, Value};
    let Ok(Value::Object(mut value)) = serde_json::from_str(raw) else {
        return clip(raw, MODEL_CHARS);
    };
    if value.get("error_context").is_some_and(Value::is_object)
        && ["stdout", "stderr"].iter().any(|k| value.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
    {
        value.remove("error_context");
        value.remove("output");
    }
    let text = serde_json::to_string(&value).unwrap_or_else(|_| raw.to_owned());
    if text.len() <= MODEL_CHARS || text.chars().nth(MODEL_CHARS).is_none() {
        return text;
    }
    let mut kept = serde_json::Map::new();
    for key in [
        "job_id",
        "status",
        "exit_code",
        "timed_out",
        "cancelled",
        "evidence_handle",
        "output_ref",
        "stdout_truncated",
        "stderr_truncated",
    ] {
        if let Some(v) = value.remove(key) {
            kept.insert(key.to_owned(), v);
        }
    }
    let streams: Vec<_> = ["stdout", "stderr", "output"]
        .into_iter()
        .filter_map(|key| value.get(key).and_then(Value::as_str).map(|s| (key, s)))
        .collect();
    kept.insert("output_truncated".into(), json!(true));
    let mut budget = MODEL_CHARS - 600;
    loop {
        let share = budget / streams.iter().filter(|(_, s)| !s.is_empty()).count().max(1);
        for &(key, stream) in &streams {
            kept.insert(key.into(), json!(clip(stream, share)));
        }
        let out = serde_json::to_string(&kept).unwrap_or_else(|_| clip(raw, MODEL_CHARS));
        if out.len() <= MODEL_CHARS || out.chars().nth(MODEL_CHARS).is_none() || budget <= 64 {
            return out;
        }
        budget /= 2;
    }
}

#[derive(Default)]
pub(crate) struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    truncated: bool,
}
impl Capture {
    pub(crate) fn push(&mut self, data: &[u8], cap: usize) {
        let keep = if cap >= MARK.len() + 2 { (cap - MARK.len()) * 7 / 10 } else { cap * 7 / 10 };
        let n = data.len().min(keep.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&data[..n]);
        self.tail.extend(&data[n..]);
        if self.head.len() + self.tail.len() > cap {
            self.truncated = true;
        }
        let room = cap - keep - if self.truncated && cap >= MARK.len() + 2 { MARK.len() } else { 0 };
        self.tail.drain(..self.tail.len().saturating_sub(room));
    }
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
    pub(crate) fn finish(mut self, cap: usize) -> (Vec<u8>, bool) {
        if self.truncated && cap >= MARK.len() + 2 {
            // Trim any trailing incomplete UTF-8 multibyte sequence in O(1),
            // even if invalid bytes appeared earlier in `head`.
            trim_incomplete_utf8_tail(&mut self.head);
            while self.tail.front().is_some_and(|b| *b & 0xc0 == 0x80) {
                self.tail.pop_front();
            }
            self.head.extend_from_slice(MARK.as_bytes());
        }
        self.head.extend(self.tail);
        (self.head, self.truncated)
    }
}

fn trim_incomplete_utf8_tail(buf: &mut Vec<u8>) {
    let len = buf.len();
    if len == 0 {
        return;
    }
    let mut start = len - 1;
    let floor = len.saturating_sub(4);
    while start > floor && (buf[start] & 0xc0) == 0x80 {
        start -= 1;
    }
    let lead = buf[start];
    let expected = if lead < 0x80 {
        1
    } else if (lead & 0xe0) == 0xc0 {
        2
    } else if (lead & 0xf0) == 0xe0 {
        3
    } else if (lead & 0xf8) == 0xf0 {
        4
    } else {
        return;
    };
    if len - start < expected {
        buf.truncate(start);
    }
}

#[test]
fn retains_both_ends_across_chunks() {
    let text = format!("开始{}终止", "中".repeat(400));
    let mut cap = Capture::default();
    for bytes in text.as_bytes().chunks(17) {
        cap.push(bytes, 120);
    }
    let (bytes, truncated) = cap.finish(120);
    assert!(truncated && bytes.len() <= 120);
    assert!(bytes.starts_with("开始".as_bytes()) && bytes.ends_with("终止".as_bytes()));
    let preview = clip(&text, 80);
    assert!(preview.starts_with("开始") && preview.ends_with("终止") && preview.contains(MARK));
}
