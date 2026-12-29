//! Names and values, one below the other, for the answers that are otherwise JSON or dense lines.

use super::{
    clean,
    settings::format_timestamp_ms,
    style::Paint,
    text::{pad, width},
    tui::render::wrap::wrap,
};
use ratatui::text::Span;
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub(super) enum Field {
    Heading(String),
    Pair { depth: usize, name: String, value: String },
    Text { depth: usize, text: String },
}

/// The settings as `SettingsSnapshot::to_text` writes them, taken apart again.
pub(super) fn settings_fields(text: &str) -> Vec<Field> {
    let mut fields = Vec::new();
    for line in text.trim_end().lines() {
        if let Some(title) = line.strip_prefix("=== ").and_then(|line| line.strip_suffix(" ===")) {
            fields.push(Field::Heading(title.rsplit_once(" (").map_or(title, |(label, _)| label).to_owned()));
            continue;
        }
        let trimmed = line.trim_start();
        let depth = ((line.len() - trimmed.len()) / 2).saturating_sub(1);
        if let Some(item) = trimmed.strip_prefix("- ") {
            fields.push(Field::Text { depth, text: format!("• {item}") });
            continue;
        }
        let parts: Vec<Option<(&str, &str)>> = trimmed.split(" | ").map(|part| part.split_once(": ")).collect();
        let is_split = parts.iter().all(Option::is_some);
        let pairs = if is_split { parts } else { vec![trimmed.split_once(": ")] };
        for (index, pair) in pairs.into_iter().enumerate() {
            let depth = depth + usize::from(index > 0);
            match pair {
                None => fields.push(Field::Text { depth, text: trimmed.trim_end_matches(':').to_owned() }),
                Some((name, value)) => match serde_json::from_str::<Value>(value) {
                    Ok(value) if value.is_object() || value.is_array() => {
                        value_fields(name, &value, depth, &mut fields)
                    }
                    _ => fields.push(Field::Pair { depth, name: words(name), value: value.to_owned() }),
                },
            }
        }
    }
    fields
}

pub(super) fn json_fields(value: &Value) -> Vec<Field> {
    let mut fields = Vec::new();
    match value.as_object() {
        Some(map) => map.iter().for_each(|(name, value)| value_fields(name, value, 0, &mut fields)),
        None => fields.push(Field::Text { depth: 0, text: simple(value) }),
    }
    fields
}

fn value_fields(name: &str, value: &Value, depth: usize, fields: &mut Vec<Field>) {
    if let Some((name, ms)) = name.strip_suffix("_ms").filter(|name| name.ends_with("_at")).zip(value.as_i64()) {
        fields.push(Field::Pair { depth, name: words(name), value: format_timestamp_ms(ms) });
        return;
    }
    let name = words(name);
    match value {
        Value::Object(map) if !map.is_empty() => {
            fields.push(Field::Text { depth, text: name });
            map.iter().for_each(|(name, value)| value_fields(name, value, depth + 1, fields));
        }
        Value::Array(items) if items.iter().any(Value::is_object) => {
            for (index, item) in items.iter().enumerate() {
                value_fields(&format!("{name} {}", index + 1), item, depth, fields);
            }
        }
        _ => fields.push(Field::Pair { depth, name, value: simple(value) }),
    }
}

fn simple(value: &Value) -> String {
    match value {
        Value::Null => "–".into(),
        Value::Bool(true) => "yes".into(),
        Value::Bool(false) => "no".into(),
        Value::String(text) if text.is_empty() => "–".into(),
        Value::String(text) => clean(text),
        Value::Array(items) if items.is_empty() => "–".into(),
        Value::Array(items) => items.iter().map(simple).collect::<Vec<_>>().join(", "),
        Value::Object(_) => "–".into(),
        Value::Number(number) => number.to_string(),
    }
}

fn words(name: &str) -> String {
    name.replace('_', " ")
}

pub(super) fn name_width(fields: &[Field]) -> usize {
    let cells = fields.iter().filter_map(|field| match field {
        Field::Pair { depth, name, .. } => Some(2 * depth + width(name)),
        _ => None,
    });
    cells.max().unwrap_or(0).min(32)
}

/// The fields as text for a terminal of this width.
pub(super) fn text(fields: &[Field], paint: Paint, cells: usize) -> String {
    let names = name_width(fields);
    let mut out = String::new();
    for field in fields {
        let line = match field {
            Field::Heading(title) => {
                let gap = if out.is_empty() { "" } else { "\n" };
                format!("{gap}{}", paint.accent(&paint.bold(title)))
            }
            Field::Pair { depth, name, value } => {
                let name = pad(&format!("{}{name}", "  ".repeat(*depth)), names);
                let room = cells.saturating_sub(names + 5).max(20);
                let lines = wrap(&[Span::raw(value)], room, false);
                let lines = lines.iter().map(|line| line.iter().map(|span| &*span.content).collect::<String>());
                let value = lines.collect::<Vec<_>>().join(&format!("\n{}", " ".repeat(names + 4)));
                format!("  {}  {value}", paint.dim(&name))
            }
            Field::Text { depth, text } => format!("  {}{text}", "  ".repeat(*depth)),
        };
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dense_lines_and_json_become_aligned_names_and_values() {
        let settings = "=== Decision API (decision) ===\n  configured: true | mode: soft\n    - one [on]\n  usage: {\"a_b\":1}\n  (not loaded)\n";
        assert_eq!(
            text(&settings_fields(settings), Paint::plain(), 80),
            "Decision API\n  configured  true\n    mode      soft\n    • one [on]\n  usage\n    a b       1\n  (not loaded)\n"
        );
        let value = json!({"enabled": true, "login": {"email": null}, "accounts": [{"id": "x"}], "tags": ["a", "b"], "seen_at_ms": 1_700_000_000_000_i64,
            "long": "one two three four five six seven eight nine ten eleven twelve thirteen fourteen"});
        let lines = text(&json_fields(&value), Paint::plain(), 80);
        for line in [
            "  enabled  yes",
            "  login",
            "    email  –",
            "  accounts 1",
            "    id     x",
            "  tags     a, b",
            "  seen at  2023-11-14 22:13:20 UTC",
            "  long     one two three four five six seven eight nine ten eleven twelve",
            "           thirteen fourteen",
        ] {
            assert!(lines.lines().any(|l| l == line), "{line:?} is missing:\n{lines}");
        }
    }
}
