//! What a caller asks for, checked before anything is read, queued or started.

use super::*;
use harness_context::ultra_review::{find_ultra_review_perspective, UltraReviewPerspective};

pub(super) struct Request {
    pub input: Value,
    pub task: String,
    pub task_summary: String,
    pub name: String,
    pub tier: Tier,
    /// The caller chose the tier, so it beats defaults and the last run of a resumed child.
    pub explicit_tier: bool,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    pub perspective: Option<&'static UltraReviewPerspective>,
    pub kind: Option<TeamKind>,
    pub context: &'static str,
    /// The child to continue, by name or id.
    pub resume: Option<String>,
    /// Started by the runtime itself after repeated tool failures.
    pub automatic: bool,
}

impl Request {
    /// `lead`: the caller leads a team, whose members start with a context of their own.
    pub fn parse(input: Value, lead: bool) -> std::result::Result<Self, String> {
        let task = dispatch_task(&input)?.to_owned();
        let task_summary = task_summary(&task);
        let name = match input.get("name").filter(|name| !name.is_null()) {
            None => short_name(&task_summary).to_lowercase(),
            Some(name) => {
                let name = name.as_str().filter(|name| name.chars().any(char::is_alphanumeric));
                short_name(name.ok_or("INVALID_ARGUMENT: subagent 'name' must contain a letter or number")?)
            }
        };
        let (tier, explicit_tier) = parse_tier(&input).map_err(delegation_failed)?;
        let thinking = parse_thinking(&input).map_err(delegation_failed)?;
        let automatic = input["automatic"] == true;
        let perspective = match text(&input, "perspective") {
            None => None,
            Some(key) => Some(
                find_ultra_review_perspective(key)
                    .ok_or_else(|| format!("INVALID_ARGUMENT: unknown ultra review perspective '{key}'"))?,
            ),
        };
        let kind = match input.get("kind") {
            None => None,
            Some(kind) => Some(
                serde_json::from_value(kind.clone()).map_err(|_| "kind must be lead, one_shot, resident, or review")?,
            ),
        };
        let own_context = automatic || perspective.is_some() || kind.is_some() || lead;
        let context = if own_context && input.get("context").is_none() {
            "fresh"
        } else {
            parse_context(&input).map_err(delegation_failed)?
        };
        let resume = parse_resume(&input).map_err(delegation_failed)?;
        let model = text(&input, "model").map(str::to_owned);
        Ok(Self {
            input,
            task,
            task_summary,
            name,
            tier,
            explicit_tier,
            model,
            thinking,
            perspective,
            kind,
            context,
            resume,
            automatic,
        })
    }
}

/// A text field that says something.
fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().map(str::trim).filter(|text| !text.is_empty())
}

pub(super) fn dispatch_task(input: &Value) -> std::result::Result<&str, &'static str> {
    let task = input.get("task").or_else(|| input.get("brief")).and_then(Value::as_str);
    task.map(str::trim).filter(|task| !task.is_empty()).ok_or("INVALID_ARGUMENT: subagent 'task' (or legacy 'brief') must be a non-empty task description; fill in the task and retry")
}

/// The tier, and whether the caller chose it. A `preset` with the name of a tier counts as one.
fn parse_tier(input: &Value) -> std::result::Result<(Tier, bool), String> {
    if let Some(tier) = input.get("tier").filter(|tier| !tier.is_null()) {
        return serde_json::from_value(tier.clone())
            .map(|tier| (tier, true))
            .map_err(|_| "INVALID_ARGUMENT: subagent 'tier' must be low, med, high, or xhigh".to_owned());
    }
    let preset = input["preset"].as_str().map(|preset| json!(preset.to_ascii_lowercase()));
    let preset = preset.and_then(|preset| serde_json::from_value(preset).ok());
    Ok(preset.map_or((Tier::Med, false), |tier| (tier, true)))
}

fn parse_thinking(input: &Value) -> std::result::Result<Option<ThinkingLevel>, String> {
    let Some(thinking) = input.get("thinking").filter(|thinking| !thinking.is_null()) else { return Ok(None) };
    serde_json::from_value(thinking.clone()).map(Some).map_err(|_| {
        "INVALID_ARGUMENT: subagent 'thinking' must be off, low, medium, high, xhigh, max, or persistent".to_owned()
    })
}

fn parse_context(input: &Value) -> std::result::Result<&'static str, String> {
    match input["context"].as_str() {
        None | Some("fork") => Ok("fork"),
        Some("fresh") => Ok("fresh"),
        Some(other) => Err(format!("unsupported subagent context '{other}'")),
    }
}

fn parse_resume(input: &Value) -> std::result::Result<Option<String>, String> {
    if input.get("resume").is_none_or(Value::is_null) {
        return Ok(None);
    }
    let child = text(input, "resume").map(|child| Some(child.to_owned()));
    child.ok_or_else(|| "INVALID_ARGUMENT: subagent 'resume' must be a non-empty subagent name or ID".to_owned())
}

/// The first sentence of a task, for lists and cards.
pub(in crate::runtime_bridge) fn task_summary(task: &str) -> String {
    let task = task.trim();
    let end = task
        .char_indices()
        .find_map(|(i, c)| {
            let end = i + c.len_utf8();
            match c {
                '\n' | '\r' if i > 0 => Some(i),
                '。' | '！' | '？' | '.' | '!' | '?'
                    if i > 0 && (!c.is_ascii() || task[end..].chars().next().is_none_or(char::is_whitespace)) =>
                {
                    Some(end)
                }
                _ => None,
            }
        })
        .unwrap_or(task.len());
    short_line(&task[..end].split_whitespace().collect::<Vec<_>>().join(" "), 80)
}

/// The beginning of `line` that fits into `columns`, with "…" when something is left out. A character that is not ASCII
/// takes two columns. A word is only cut when it is as long as half a line, like a path.
fn short_line(line: &str, columns: usize) -> String {
    let mut width = 0;
    let end = line.char_indices().find_map(|(i, c)| {
        width += if c.is_ascii() { 1 } else { 2 };
        (width > columns).then_some(i)
    });
    let Some(end) = end else { return line.to_owned() };
    let (head, rest) = line.split_at(end);
    let in_word = |c: char| c.is_ascii() && c != ' ';
    let words = if rest.starts_with(in_word) { head.trim_end_matches(in_word) } else { head };
    let kept = if words.len() * 2 < head.len() { head } else { words };
    format!("{}…", kept.trim_end())
}

fn short_name(source: &str) -> String {
    let mut words = source.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty());
    let name = bounded(&words.by_ref().take(5).collect::<Vec<_>>().join("-"), 24);
    let name = name.trim_end_matches('-');
    if name.is_empty() {
        "Subagent".into()
    } else {
        name.into()
    }
}

#[cfg(test)]
mod tests {
    use super::task_summary;

    #[test]
    fn a_summary_is_the_first_sentence_and_ends_between_two_words() {
        assert_eq!(task_summary("  Fix the\tparser. Then test it."), "Fix the parser.");
        let long = "The network of this computer was down for a few minutes and the work goes on where it stopped";
        assert_eq!(task_summary(long), "The network of this computer was down for a few minutes and the work goes on…");
        assert_eq!(task_summary(&format!("{} more", "a".repeat(80))), format!("{}…", "a".repeat(80)));
        let path = format!("Read D:/{}", "x".repeat(90));
        assert_eq!(task_summary(&path), format!("{}…", &path[..80]));
        assert_eq!(task_summary(&"查".repeat(41)), format!("{}…", "查".repeat(40)));
        assert_eq!(task_summary(&"查".repeat(40)), "查".repeat(40));
    }
}
