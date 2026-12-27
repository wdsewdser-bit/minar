//! The text a model gets about its window: reminders, and the first message of the next window.

use super::*;

/// Same words the Claude host gives for `need_ledger` (bridge/claude/window-switch.mjs).
pub(super) const NEED_LEDGER: &str = "Ledger is stale. Call ledger_append with the latest progress, next_step and edit anchors, then immediately call context(action:new) yourself. Do not leave the switch for the user to confirm.";
pub(super) const CALL_NEW: &str = "Call context(action:new) yourself; do not leave the switch to the user for confirmation. Call it immediately after writing the ledger.";
pub(super) const LEDGER_BYTES: usize = 48 * 1024;
pub(super) const HANDOFF_BYTES: usize = 96 * 1024;
pub(super) const MESSAGE_BYTES: usize = 16 * 1024;
pub(super) const HANDOFF_NEXT: &str = "\n\nNow carry out the next authorized unfinished step in the ledger; if none remains, report the result or blocker to the user. Start from the ledger notes and read only the part you are about to change, whole files only when that is not enough. The excerpts under 'Current disk anchors' were read from the files for this window: edit from them directly, unless one asks for a fresh read or a line is cut (at 160 characters). Notes may be stale: check lines that you know only from a note before you edit them.";

/// Shared reminder text. `can_switch` is false where the model cannot request a window itself.
pub(super) fn reminder(level: u8, tokens: u64, limit: u64, can_switch: bool) -> String {
    if level == 3 {
        let next = if can_switch {
            CALL_NEW
        } else {
            "Windows switch automatically; use ledger_read and history after a switch."
        };
        return format!("Context force: {tokens}/{limit} input tokens. Record progress and next_step with ledger_append now; do not start more work in this window. {next}");
    }
    let advice = if level == 1 {
        "No action is needed yet."
    } else {
        "Record progress, settled decisions, next_step and pending edit anchors before continuing."
    };
    format!("Context {}% ({tokens}/{limit} input tokens). {advice}", tokens.saturating_mul(100) / limit.max(1))
}

/// The tower repeats pinned bodies and notes across tiers; the handoff prompt keeps each long line once.
pub(super) fn dedupe_tower(text: &str) -> String {
    const LONG: usize = 40;
    // Compare bodies without the per-tier line markers.
    fn body(line: &str) -> usize {
        let after = |start: usize, mark: &str| line[start..].find(mark).map(|at| start + at + mark.len());
        if line.starts_with("- 事务笔记 (<note:") {
            return after(0, ">): ").unwrap_or(0);
        }
        if !["- 📌 [PIN:", "- 📌 [MSG #", "- [note:", "[#"].iter().any(|p| line.starts_with(p)) {
            return 0;
        }
        let Some(at) = after(0, "] ") else { return 0 };
        if line.starts_with("- 📌 [PIN:message") {
            after(at, ": ").unwrap_or(at)
        } else {
            at
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut dropped = false;
    for line in text.lines() {
        let at = body(line);
        let key = line[at..].trim();
        if key.chars().count() >= LONG && !seen.insert(key) {
            if at > 0 {
                out.push(format!("{}（正文见前文）", &line[..at]));
                dropped = false;
            } else if !dropped {
                out.push("（重复内容见前文）".into());
                dropped = true;
            }
            continue;
        }
        dropped = false;
        out.push(line.to_owned());
    }
    out.join("\n")
}

pub(super) const OVERVIEW_IN_PICTURES: &str =
    "(The other messages, the summaries and the recent actions are in the pictures at the end; the #numbers give the order.)";
pub(super) const OVERVIEW_LABEL: &str =
    "The pictures show the other messages, the summaries and the recent actions of \
    the work so far. For the exact words read the history by its #number.";

/// The tower in two parts: what the user said and what is pinned, which the next window needs word for word, and the
/// rest, which is an overview.
pub(super) fn split_tower(tower: &str) -> (String, String) {
    let (mut kept, mut rest) = (String::new(), String::new());
    let mut is_exact = false;
    for line in tower.lines() {
        // The messages are the last part of the tower, and each begins with its number and who wrote it.
        if let Some((speaker, _)) = line.strip_prefix("[#").and_then(|line| line.split_once(']')) {
            is_exact = speaker.ends_with(" USER");
        }
        let part = if is_exact || line.starts_with("- 📌") { &mut kept } else { &mut rest };
        part.push_str(line);
        part.push('\n');
    }
    (kept, rest)
}

// Never truncate JSON or split a decision/anchor. A protected set that alone
// exceeds the soft budget wins over size; the durable ledger stays unchanged.
pub(super) fn budgeted_ledger(entries: Vec<Value>) -> String {
    let (mut keep, closed): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| {
        matches!(e["status"].as_str(), Some("in_progress" | "blocked"))
            || (e["status"] != "superseded"
                && e["text"].as_str().is_some_and(|s| s.trim_start().starts_with("Decision:")))
    });
    let mut used = serde_json::to_string(&keep).unwrap().len();
    if used > LEDGER_BYTES {
        for e in keep.iter_mut().rev() {
            if used <= LEDGER_BYTES {
                break;
            }
            if e["text"].as_str().is_some_and(|s| !s.trim_start().starts_with("Decision:")) {
                let before = e.to_string().len();
                e.as_object_mut().unwrap().remove("text");
                used -= before - e.to_string().len();
            }
        }
    }
    for mut entry in closed {
        let mut size = entry.to_string().len() + 1;
        if used + size > LEDGER_BYTES {
            entry = json!({"task_id":entry["task_id"],"status":entry["status"],"title":entry["title"]});
            size = entry.to_string().len() + 1;
        }
        if used + size > LEDGER_BYTES {
            break;
        }
        keep.push(entry);
        used += size;
    }
    serde_json::to_string(&keep).unwrap()
}

/// The request itself says when the task is finished. A bare history reference
/// let a new window finish the ledger's current step and stop with work left.
pub(super) fn continuation_request(original: &str, input_seq: Option<u64>) -> String {
    if original.len() <= 8192 {
        return original.to_owned();
    }
    let reference =
        input_seq.map_or_else(|| "history search".to_owned(), |seq| format!("history(action:read, seq:{seq})"));
    let head = original.floor_char_boundary(1024);
    let tail = original.ceil_char_boundary(original.len() - 1024);
    format!(
        "{}\n[… original request: {reference}; consult before acting if details matter …]\n{}",
        &original[..head],
        &original[tail..]
    )
}

/// What reached the turn after its request stands behind it: the next window knows nothing of it. If it is too much, the
/// newest messages are kept.
pub(super) fn with_messages(request: String, messages: &Value) -> String {
    let messages: Vec<&str> = messages.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut room = MESSAGE_BYTES;
    let mut kept = Vec::new();
    for text in messages.iter().rev() {
        let end = text.floor_char_boundary(room);
        if end == text.len() {
            kept.push((*text).to_owned());
        } else if kept.is_empty() {
            kept.push(format!("{}\n[… cut here …]", &text[..end]));
        } else {
            break;
        }
        room -= end;
    }
    if kept.is_empty() {
        return request;
    }
    let left_out = if kept.len() < messages.len() { " Older ones are left out." } else { "" };
    kept.reverse();
    format!(
        "{request}\n\n[Messages that arrived while you worked on this request, oldest first. The last window has read them.{left_out}]\n{}",
        kept.join("\n\n")
    )
}

/// Standing items are compared only to warn about silent drops; never extracted.
pub(super) fn standing_items(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| {
            let l = l.trim().trim_start_matches(['-', '*', '•']).trim_start();
            let digits = l.chars().take_while(|c| c.is_ascii_digit()).count();
            let l = if digits > 0 && matches!(l[digits..].chars().next(), Some('.' | ')')) {
                l[digits + 1..].trim_start()
            } else {
                l
            };
            l.trim().to_owned()
        })
        .filter(|l| !l.is_empty())
        .collect()
}

pub(super) fn removed_standing(old: &str, new: &str) -> Vec<String> {
    let new_items = standing_items(new);
    standing_items(old)
        .into_iter()
        .filter(|item| !new_items.iter().any(|n| n == item || n.contains(item.as_str())))
        .collect()
}

/// Append the model's new lines below the stored ones, skipping any it repeated.
pub(super) fn add_lines(old: &str, new: &str) -> String {
    let fresh: Vec<&str> =
        new.lines().filter(|l| !l.trim().is_empty() && !old.lines().any(|o| o.trim() == l.trim())).collect();
    match (old.trim().is_empty(), fresh.is_empty()) {
        (true, _) => new.to_owned(),
        (_, true) => old.to_owned(),
        _ => format!("{}\n{}", old.trim_end(), fresh.join("\n")),
    }
}

/// Latest standing of each open task, verbatim; empty when none was written.
pub(super) fn standing_text(entries: &[Value]) -> String {
    let open: Vec<(&str, &str)> = entries
        .iter()
        .filter(|e| matches!(e["status"].as_str(), Some("in_progress" | "blocked")))
        .filter_map(|e| {
            Some((e["task_id"].as_str().unwrap_or(""), e["standing"].as_str().filter(|s| !s.trim().is_empty())?))
        })
        .collect();
    match open.as_slice() {
        [] => String::new(),
        [(_, s)] => (*s).to_owned(),
        many => many.iter().map(|(id, s)| format!("Task {id}:\n{s}")).collect::<Vec<_>>().join("\n\n"),
    }
}

/// How much of the values that programs have stored the handoff shows: of each, and of all.
const STORED_VALUE_BYTES: usize = 240;
const STORED_BYTES: usize = 4096;

/// What the programs of the session have stored. The next window does not remember that it can load it.
pub(super) fn stored_section(values: &harness_store::stored_values::StoredValues) -> String {
    if values.is_empty() {
        return String::new();
    }
    let mut left = STORED_BYTES;
    let mut section = "Stored by your programs, each still there for load(key):".to_owned();
    for (key, text) in values {
        let function = serde_json::from_str::<Value>(text).ok().and_then(|v| Some(v["$function"].as_str()?.to_owned()));
        let shown = function.as_deref().unwrap_or(text).split_whitespace().collect::<Vec<_>>().join(" ");
        let end = shown.floor_char_boundary(STORED_VALUE_BYTES.min(left).min(shown.len()));
        left -= end;
        section.push_str(&format!("\n- {}: {}{}", json!(key), &shown[..end], if end < shown.len() { "…" } else { "" }));
    }
    section
}

// Count sections at assembly, never find delimiters in user- or model-provided strings.
pub(super) fn prepare_prompt(
    sections: [&str; 5],
    standing: &str,
    experience: &str,
    history: Option<&str>,
    switch_mode: u8,
) -> (String, Option<BridgeFirstRequestMetrics>) {
    let mut standing_block =
        if standing.trim().is_empty() { String::new() } else { format!("\n\n{STANDING_LABEL}\n{standing}") };
    if !experience.is_empty() {
        standing_block.push_str("\n\n");
        standing_block.push_str(experience);
    }
    let [request, tower, ledger, anchors, actions] = sections;
    // Reserve framing and protected material before optional history.
    let left = HANDOFF_BYTES
        .saturating_sub(1536 + request.len() + tower.len() + standing_block.len() + ledger.len() + anchors.len());
    let actions = if actions.len() <= left { actions } else { "[]" };
    let history = history.map(|h| &h[..h.floor_char_boundary(left.saturating_sub(actions.len()).min(h.len()))]);
    let text = &*HANDOFF_PROMPT;
    let mut prompt = [
        text.intro.as_str(),
        &text.request,
        request,
        &text.tower,
        tower,
        &standing_block,
        &text.ledger,
        ledger,
        &text.anchors,
        anchors,
        &text.actions,
        actions,
    ]
    .concat();
    let resume_history_bytes = if let Some(history) = history {
        prompt.push_str(&text.resume_history);
        prompt.push_str(history);
        text.resume_history.len() + history.len()
    } else {
        0
    };
    let request_bytes = text.request.len() + request.len();
    let tower_bytes = text.tower.len() + tower.len();
    let ledger_bytes = text.ledger.len() + ledger.len() + standing_block.len();
    let anchors_bytes = text.anchors.len() + anchors.len();
    let actions_bytes = text.actions.len() + actions.len();
    prompt.push_str(HANDOFF_NEXT);
    let intro_bytes = text.intro.len() + HANDOFF_NEXT.len();
    let measured =
        intro_bytes + request_bytes + tower_bytes + ledger_bytes + anchors_bytes + actions_bytes + resume_history_bytes;
    let metrics = (prompt.len() == measured).then_some(BridgeFirstRequestMetrics {
        text_utf8_bytes: measured as u64,
        image_count: 0,
        switch_mode,
        intro_bytes: intro_bytes as u64,
        request_bytes: request_bytes as u64,
        tower_bytes: tower_bytes as u64,
        ledger_bytes: ledger_bytes as u64,
        anchors_bytes: anchors_bytes as u64,
        actions_bytes: actions_bytes as u64,
        resume_history_bytes: resume_history_bytes as u64,
    });
    (prompt, metrics)
}

pub(super) fn confirm_first_sdk_request(
    prepared: Option<BridgeFirstRequestMetrics>,
    submitted: &Value,
) -> Option<BridgeFirstRequestMetrics> {
    let mut metrics = prepared?;
    // The SDK adds image origins/references and an optional directed team offer.
    // Accept only bounded numeric image framing, never the labels or the paths.
    metrics.image_count = submitted["image_count"].as_u64()?;
    if let Some(bytes) = submitted.get("image_reference_bytes") {
        let bytes = bytes.as_u64()?;
        if bytes > 2 * 1024 * 1024 || (metrics.image_count == 0 && bytes != 0) {
            return None;
        }
        metrics.text_utf8_bytes = metrics.text_utf8_bytes.checked_add(bytes)?;
    }
    let team_bytes = match submitted.get("team_bytes") {
        Some(n) => n.as_u64()?,
        None => 0,
    };
    metrics.text_utf8_bytes = metrics.text_utf8_bytes.checked_add(team_bytes)?;
    if submitted["text_utf8_bytes"].as_u64()? != metrics.text_utf8_bytes {
        return None;
    }
    Some(metrics)
}
