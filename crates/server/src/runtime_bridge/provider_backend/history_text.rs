//! The conversation as prompt text, for a backend that did not take part in all of it.

use super::*;

pub(super) fn native_user_prompt(
    store: Option<&Store>,
    messages: &[Message],
    restore_history: bool,
) -> std::result::Result<Vec<Value>, ProviderError> {
    crate::image_resolver::native_images(store, messages, restore_history)
}

pub(super) fn native_user_text(messages: &[Message]) -> String {
    let Some(last) = messages
        .iter()
        .rposition(|m| m.role == Role::User || (m.role == Role::System && message_text(m).starts_with("[ANTI-SLUMP:")))
    else {
        return String::new();
    };
    let mut first = last;
    while first > 0 && messages[first - 1].role == Role::User {
        first -= 1;
    }
    messages[first..=last].iter().map(message_text).collect::<Vec<_>>().join("\n")
}

pub(in crate::runtime_bridge) fn message_text(m: &Message) -> String {
    m.blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.clone()),
            Block::SystemSquash { summary, .. } => Some(summary.clone()),
            Block::PrefetchedContext { slices } => Some(
                slices
                    .iter()
                    .map(|s| {
                        format!(
                            "<prefetched_slice path=\"{}\" lines=\"{}-{}\" rev=\"{}\">\n{}\n</prefetched_slice>",
                            s.path, s.start_line, s.end_line, s.rev_short, s.verbatim_lines
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Block::HarnessNote { source, text } => Some(harness_types::format_harness_note(source, text)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where the current group of user messages starts.
fn current_turn_start(messages: &[Message]) -> usize {
    messages.iter().rposition(|m| m.role == Role::User).map_or(messages.len(), |mut first| {
        while first > 0 && messages[first - 1].role == Role::User {
            first -= 1;
        }
        first
    })
}

/// Earlier messages a native conversation has not seen: where they start, and their text. A new one has seen
/// nothing, a resumed one missed the turns another backend answered since its own last answer, and one rebuilt
/// from an accepted activation (`handed_over`) only what came after it.
pub(super) fn unseen_history(
    messages: &[Message],
    handed_over: Option<&[Message]>,
    continues: bool,
    kind: &str,
    context_window: Option<u64>,
) -> (Option<usize>, String) {
    let prior = &messages[..current_turn_start(messages)];
    // request_backend names the backend that really answered; `source` keeps the primary after a fallback.
    let last_answer = |own: bool| {
        prior.iter().rposition(|m| {
            m.native_items.iter().any(|item| item.kind == "request_backend" && (item.backend == kind) == own)
        })
    };
    let first = if handed_over.is_some() || !continues {
        Some(0)
    } else {
        last_answer(false).and_then(|other| match last_answer(true) {
            Some(own) if own > other => None,
            own => Some(own.map_or(0, |index| index + 1)),
        })
    };
    let text = first.map_or_else(String::new, |first| {
        let seen = handed_over.unwrap_or_default();
        conversation_text(prior[first..].iter().filter(|m| !seen.iter().any(|s| s.id == m.id)), context_window)
    });
    (first, text)
}

pub(super) fn with_unseen_history(user_prompt: String, unseen: &str) -> String {
    if unseen.is_empty() {
        return user_prompt;
    }
    format!("[Accepted public conversation so far, for context only]\n{unseen}\n\n[Current request]\n{user_prompt}")
}

pub(super) async fn note_context_rebuilt(dispatcher: &Dispatcher, session_id: &str, run_id: &str, continues: bool) {
    let message = if continues {
        "Model changed: the session now has the turns that other models answered"
    } else {
        "Model changed: a separate native session was built from the public text; the thinking of the earlier model is not passed on"
    };
    warn(dispatcher, session_id, run_id, json!({"code":"MODEL_SWITCH_CONTEXT_REBUILT","message":message})).await;
}

/// Earlier messages as prompt text. Roles stay and tool traffic becomes one line each; beyond half of the
/// context window the oldest messages are left out, and the text says so.
pub(super) fn conversation_text<'a>(
    messages: impl DoubleEndedIterator<Item = &'a Message>,
    context_window: Option<u64>,
) -> String {
    let mut left = context_window.unwrap_or(200_000) / 2;
    let mut omitted = 0;
    let mut lines = Vec::new();
    for message in messages.rev() {
        let mut parts = vec![message_text(message)];
        parts.extend(message.blocks.iter().filter_map(tool_line));
        parts.retain(|part| !part.trim().is_empty());
        if parts.is_empty() {
            continue;
        }
        if left == 0 {
            omitted += 1;
            continue;
        }
        let line = format!("{:?}: {}", message.role, parts.join("\n"));
        let tokens = harness_context::estimate_tokens(&line);
        lines.push(harness_context::truncate_to_token_budget(&line, left));
        left = left.saturating_sub(tokens);
    }
    if omitted > 0 {
        lines.push(format!("[{omitted} earlier messages omitted for length]"));
    }
    lines.reverse();
    lines.join("\n")
}

fn tool_line(block: &Block) -> Option<String> {
    match block {
        Block::ToolUse { name, input, .. } => {
            let args = serde_json::to_string(input).unwrap_or_default();
            Some(format!("[tool call {name}({})]", clip_chars(&args, 120, "...")))
        }
        Block::ToolResult { content, is_error, .. } => {
            let status = if *is_error { "error" } else { "ok" };
            Some(format!("[tool result ({status}): {}]", clip_chars(content.trim(), 160, "...")))
        }
        _ => None,
    }
}

pub(super) fn summarize_gateway_history_for_native_switch(messages: &[Message]) -> String {
    let cutoff = match messages
        .iter()
        .rposition(|m| m.role == Role::User || (m.role == Role::System && message_text(m).starts_with("[ANTI-SLUMP:")))
    {
        Some(mut first) => {
            while first > 0 && messages[first - 1].role == Role::User {
                first -= 1;
            }
            first
        }
        None => messages.len(),
    };
    let history = &messages[..cutoff];
    if history.is_empty() {
        return String::new();
    }
    const MAX_RECENT_MESSAGES: usize = 16;
    let start = history.len().saturating_sub(MAX_RECENT_MESSAGES);
    let mut lines = Vec::new();
    for m in &history[start..] {
        let role_label = match m.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => "System",
        };
        let mut parts = Vec::new();
        for b in &m.blocks {
            match b {
                Block::Text { text } if !text.trim().is_empty() => {
                    parts.push(clip_chars(text.trim(), 300, "..."));
                }
                Block::SystemSquash { summary, .. } if !summary.trim().is_empty() => {
                    parts.push(clip_chars(summary.trim(), 300, "..."));
                }
                other => parts.extend(tool_line(other)),
            }
        }
        if !parts.is_empty() {
            lines.push(format!("{role_label}: {}", parts.join(" | ")));
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    harness_context::truncate_to_token_budget(&lines.join("\n"), 1200)
}
