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

/// Exactly the original text layout when handoff compression is off.
pub(super) fn join_experience(experience: &str, stored: &harness_store::stored_values::StoredValues) -> String {
    let stored = stored_section(stored);
    if experience.is_empty() || stored.is_empty() {
        format!("{experience}{stored}")
    } else {
        format!("{experience}\n\n{stored}")
    }
}

/// The exact stored-key lookup is through the session's ledger_read tool; no name or value is forgotten.
/// Prefer keys mentioned in the latest action inputs, then deterministic alphabetical order.
fn stored_index(values: &harness_store::stored_values::StoredValues, actions: &Value) -> String {
    const MAX_KEYS: usize = 80;
    if values.len() <= MAX_KEYS || values.keys().any(|key| key.len() > 1024) {
        return stored_section(values);
    }
    let mut chosen = harness_store::stored_values::StoredValues::new();
    for action in actions.as_array().into_iter().flatten().rev() {
        let Some(input) = action["input"].as_str() else { continue };
        let input: Value = match serde_json::from_str(input) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(code) = input["code"].as_str() else { continue };
        for (key, value) in values {
            if chosen.len() == MAX_KEYS {
                break;
            }
            let double = json!(key).to_string();
            let single = (!key.contains(['\'', '\\', '\n', '\r'])).then(|| format!("'{key}'"));
            if code.contains(&double) || single.as_ref().is_some_and(|word| code.contains(word)) {
                chosen.insert(key.clone(), value.clone());
            }
        }
    }
    for (key, value) in values {
        if chosen.len() >= MAX_KEYS {
            break;
        }
        chosen.entry(key.clone()).or_insert_with(|| value.clone());
    }
    format!(
        "{}\n({} other stored key names are not shown. Every key and value is unchanged. To find exact names call ledger_read(stored_keys:\"literal substring\"); use stored_keys:\"*\" to list all, and pass stored_after:next_after for the next page. Select the exact returned name for load(key); no approximate binding.)",
        stored_section(&chosen), values.len() - chosen.len(),
    )
}

/// Keep clauses with potentially ambiguous numeric fractions or changes word for word, with their record IDs.
fn numeric_guards(record: &str, text: &str, guards: &mut Vec<String>) {
    static RISK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[0-9]\s*(?:/|→|⇒)\s*[0-9]|[0-9]\s*(?:mm|px|MB|ms|s|%|处|帧|片)?\s*(?:→|⇒|->)\s*[0-9]")
            .expect("numeric handoff pattern")
    });
    for clause in text.split_inclusive(['。', '；', ';', '\n']) {
        if RISK.is_match(clause) {
            guards.push(format!("{record}: {}", clause.trim_end_matches('\n')));
        }
    }
}

/// Archive only sections identified by their trusted structured sources at assembly. All other sections remain text.
/// Unknown ledger shape, failed render, or an expensive picture sends the original packet instead.
#[allow(clippy::too_many_arguments)]
pub(super) fn hybrid_plan(
    original: &str,
    sections: [&str; 5],
    standing: &str,
    experience: &str,
    stored: &harness_store::stored_values::StoredValues,
    actions_for_keys: &Value,
    history: Option<&str>,
    switch_mode: u8,
    reader: crate::text_picture::Reader,
) -> Option<(crate::text_picture::handoff::Plan, Option<BridgeFirstRequestMetrics>)> {
    let [request, tower, ledger, anchors, actions] = sections;
    let mut parser = serde_json::Deserializer::from_str(ledger).into_iter::<Vec<Value>>();
    let mut entries = parser.next()?.ok()?;
    // Mistake notes, where present, are a separate exact section after the ledger array.
    let tail = &ledger[parser.byte_offset()..];
    let mut archive = String::new();
    let mut guards = Vec::new();

    for entry in &mut entries {
        if !matches!(entry["status"].as_str(), Some("done" | "superseded")) {
            continue;
        }
        let id = entry["task_id"].as_str()?.to_owned();
        let Some(text) = entry["text"].as_str() else { continue };
        // Decisions can bind current work even after the task closed. Do not paint them.
        let lower = text.to_ascii_lowercase();
        if lower.contains("decision:") || text.contains("决定") || text.contains("决策") {
            continue;
        }
        archive.push_str(&format!("\n\nClosed task {id:?} (historical detail):\n{text}"));
        numeric_guards(&format!("Task {id:?}"), text, &mut guards);
        entry["text"] = json!("(historical detail in archive; exact original via ledger_read with this task_id)");
    }
    let kept_ledger = serde_json::to_string(&entries).ok()? + tail;

    let mut kept_experience = String::new();
    if !experience.is_empty() {
        let ids: Vec<_> = experience
            .lines()
            .filter_map(|line| {
                let (id, _) = line.split_once(' ')?;
                id.strip_prefix('E')
                    .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))?;
                Some(id)
            })
            .collect();
        if ids.is_empty() {
            // An unfamiliar format is not evidence that a section can safely be removed.
            kept_experience.push_str(experience);
        } else {
            archive.push_str(&format!(
                "\n\nNumbered experience (historical; check whether each note still fits):\n{experience}"
            ));
            let mut record = "Experience".to_owned();
            for line in experience.lines() {
                if let Some((id, _)) = line.split_once(' ').filter(|(id, _)| ids.contains(id)) {
                    record = id.to_owned();
                }
                numeric_guards(&record, line, &mut guards);
            }
            kept_experience.push_str(&format!(
                "Numbered experience in the archive (historical; check whether it still fits; exact notes via ledger_read(experience:\"E<number>\")). IDs: {}.",
                ids.join(", ")
            ));
            if let Some(hidden) =
                experience.lines().last().filter(|line| line.starts_with('(') && line.contains("more not shown"))
            {
                kept_experience.push('\n');
                kept_experience.push_str(hidden);
            }
        }
    }
    let stored = stored_index(stored, actions_for_keys);
    if !stored.is_empty() {
        if !kept_experience.is_empty() {
            kept_experience.push_str("\n\n");
        }
        kept_experience.push_str(&stored);
    }

    let kept_actions = if let Ok(records) = serde_json::from_str::<Vec<Value>>(actions) {
        let mut index = Vec::new();
        for record in records {
            let seq = record["seq"].as_u64()?;
            if record["recorded_progress_excerpt"] == true {
                index.push(record);
                continue;
            }
            archive.push_str(&format!("\n\nCompleted action [#{seq}] (historical; do not replay):\n{record}"));
            // Input/result are JSON strings in the bridge history. Guard their decoded clauses.
            for field in ["input", "result", "output"] {
                if let Some(value) = record[field].as_str() {
                    numeric_guards(&format!("Action [#{seq}] {field}"), value, &mut guards);
                }
            }
            index.push(json!({"seq":seq,"name":record["name"],"is_error":record["is_error"],"detail":"historical archive; exact via history.read"}));
        }
        serde_json::to_string(&index).ok()?
    } else {
        // The Claude bridge may already have drawn these in its overview. Its progress snapshot
        // and ambiguous comparisons still remain exact in the new plan even in that case.
        for record in actions_for_keys.as_array().into_iter().flatten() {
            if record["recorded_progress_excerpt"] == true {
                continue;
            }
            let seq = record["seq"].as_u64()?;
            for field in ["input", "result", "output"] {
                if let Some(value) = record[field].as_str() {
                    numeric_guards(&format!("Action [#{seq}] {field}"), value, &mut guards);
                }
            }
        }
        let progress: Vec<_> = actions_for_keys
            .as_array()
            .into_iter()
            .flatten()
            .filter(|record| record["recorded_progress_excerpt"] == true)
            .cloned()
            .collect();
        if progress.is_empty() {
            actions.to_owned()
        } else {
            format!("{actions}\nExact progress: {}", json!(progress))
        }
    };

    if !guards.is_empty() {
        kept_experience.push_str("\n\nExact archival numeric clauses (historical reference only):\n");
        // Dedup exact repeats, keeping their traversal order.
        let mut seen = std::collections::HashSet::new();
        for guard in guards.into_iter().filter(|guard| seen.insert(guard.clone())) {
            kept_experience.push_str(&guard);
            kept_experience.push('\n');
        }
    }
    let (core, metrics) = prepare_prompt(
        [request, tower, &kept_ledger, anchors, &kept_actions],
        standing,
        &kept_experience,
        history,
        switch_mode,
    );
    // Do not lose a recent action index due to a full handoff budget.
    if metrics.as_ref()?.actions_bytes != (HANDOFF_PROMPT.actions.len() + kept_actions.len()) as u64 {
        return None;
    }
    Some((crate::text_picture::handoff::Plan::new(original, core, archive, reader)?, metrics))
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
