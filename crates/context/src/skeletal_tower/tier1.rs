//! Tier 1: pins, standing rules, ledger notes and hot files.

use std::collections::{BTreeSet, HashMap, HashSet};

use harness_types::message::{Block, Message, NoteTag};
use harness_types::MessageId;

use super::types::{HotFileEntry, LedgerNoteEntry, SkeletalTowerInput};
use super::LineTokenTracker;
use crate::note_text::{note_label, open_work_first};
use crate::{count_token_chars, estimate_tokens, normalize_newlines, truncate_to_token_budget};

pub(super) const TIER1_HEADER: &str = "[L3.1 核心账本与 Pin 永驻]";
/// The tower travels in the system/developer role, so rules the model noted for itself must not
/// outrank a later change the user made or assigned.
pub const STANDING_LABEL: &str = "Standing requirements you wrote earlier (your own words, verbatim; they apply to the whole task and to every step, so keep following them and their self-checks, except any that a later instruction or assigned work item explicitly replaced):";

struct MessagePin<'a> {
    id: &'a str,
    prefix: String,
    body: String,
    source_seq: Option<u64>,
}

/// A line that is either there in full or not at all: a pinned record, note or file.
struct FixedLine {
    /// Newer lines get room first.
    seq: u64,
    text: String,
    /// The same note as the previous renderer wrote it, where that differs.
    original: Option<String>,
}

/// The newest note of each bridge task, in the order the notes were appended.
struct BridgeTaskHeads<'a>(HashMap<&'a str, &'a str>);

impl<'a> BridgeTaskHeads<'a> {
    /// Looks at every note, also pinned and revoked ones: a tombstone still closes its task.
    fn of(notes: &'a [LedgerNoteEntry]) -> Self {
        Self(notes.iter().filter_map(|note| Some((bridge_task(note)?, note.id.as_str()))).collect())
    }

    fn is_historical(&self, note: &LedgerNoteEntry) -> bool {
        bridge_task(note).and_then(|task| self.0.get(task)).is_some_and(|&head| head != note.id)
    }
}

fn bridge_task(note: &LedgerNoteEntry) -> Option<&str> {
    note.task_key.as_deref().filter(|_| note.id.starts_with("bridge-ledger-"))
}

/// The text of tier 1, its tokens, and whether the pins did not fit their budget.
pub(super) fn build_tier1(
    input: &SkeletalTowerInput,
    messages: &[Message],
    live_pins: &BTreeSet<MessageId>,
    latest_user: Option<&MessageId>,
    hard_limit: u64,
) -> (String, u64, bool) {
    let mut tracker = LineTokenTracker::default();
    tracker.push(TIER1_HEADER.to_owned());
    let heads = BridgeTaskHeads::of(&input.notes);
    let reserve_bridge_notes = input.notes.iter().any(|note| heads.is_historical(note))
        && input.notes.iter().any(|note| {
            bridge_task(note).is_some()
                && !note.is_pinned
                && note.kind != "progress"
                && note.status.as_deref() != Some("revoked")
        });

    let (mut fixed, mut message_pins) = collect_pins(input, messages, live_pins);
    fixed.extend(pinned_note_lines(&input.notes, &heads, reserve_bridge_notes));
    fixed.extend(pinned_file_lines(&input.hot_files));
    let evicted = evict_to_room(&mut fixed, hard_limit.saturating_sub(tracker.current_tokens()));
    let mut originals = Vec::new();
    for line in fixed {
        originals.extend(line.original.map(|original| (tracker.lines.len(), original)));
        tracker.push(line.text);
    }

    // Reserve all pin index lines before spending the remaining room on bodies.
    // A pinned latest input gets first claim; always leave a durable #seq for a shortened pin.
    message_pins.sort_by_key(|pin| latest_user.is_none_or(|id| id.as_str() != pin.id));
    let shortened_pins = push_message_pins(&mut tracker, message_pins, hard_limit);
    let pinned_overflow = evicted || shortened_pins || tracker.current_tokens() > input.budget.tier1_tokens;

    let limit = input.budget.tier1_tokens.min(hard_limit);
    let legacy = reserve_bridge_notes.then(|| {
        let mut legacy = legacy_lines(&tracker, originals);
        push_tier1_summary(&mut legacy, &input.core_ledger_summary, limit);
        legacy
    });
    push_tier1_summary(&mut tracker, &input.core_ledger_summary, limit);
    push_notes(&mut tracker, legacy, &input.notes, &heads, limit);
    push_hot_files(&mut tracker, &input.hot_files, limit);

    let (text, tokens) = tracker.finish();
    (text, tokens, pinned_overflow)
}

/// The pinned records: a fixed line each, except for messages, whose text may be shortened.
fn collect_pins<'a>(
    input: &'a SkeletalTowerInput,
    messages: &'a [Message],
    live_pins: &BTreeSet<MessageId>,
) -> (Vec<FixedLine>, Vec<MessagePin<'a>>) {
    // Keep one projection per message ID, not per sequence or by matching text.
    // Prefer the rich projection while the structured message is still available;
    // older snapshots can still render just the durable Pin record.
    let mut pinned_msgs: Vec<_> = messages.iter().filter(|m| m.is_pinned).collect();
    pinned_msgs.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.id.cmp(&b.id)));
    let by_id: HashMap<_, _> = pinned_msgs.iter().map(|m| (m.id.as_str(), *m)).collect();
    let mut seen_messages = HashSet::new();
    let live_ids: HashSet<_> = live_pins.iter().map(MessageId::as_str).collect();

    let mut fixed = Vec::new();
    let mut message_pins = Vec::new();
    let mut sorted_pins: Vec<_> = input.pinned_items.iter().collect();
    sorted_pins.sort_by(|a, b| {
        a.source_seq
            .cmp(&b.source_seq)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.content.cmp(&b.content))
    });
    for pin in sorted_pins {
        let source = (pin.kind == "message").then(|| by_id.get(pin.id.as_str()).copied()).flatten();
        let source_seq = source.map(|m| m.seq).or(pin.source_seq);
        let seq_hint = source_seq.map(|s| format!(" @#{s}")).unwrap_or_default();
        let prefix =
            format!("- 📌 [PIN:{}{}] {}: ", normalize_newlines(&pin.kind), seq_hint, normalize_newlines(&pin.title),);
        if pin.kind != "message" {
            fixed.push(FixedLine {
                seq: source_seq.unwrap_or_default(),
                text: format!("{prefix}{}", normalize_newlines(&pin.content)),
                original: None,
            });
        } else if seen_messages.insert(pin.id.as_str()) && !live_ids.contains(pin.id.as_str()) {
            let body = source.and_then(render_pinned_message).unwrap_or_else(|| normalize_newlines(&pin.content));
            message_pins.push(MessagePin { id: &pin.id, prefix, body, source_seq });
        }
    }
    for msg in pinned_msgs {
        if seen_messages.insert(msg.id.as_str()) && !live_pins.contains(&msg.id) {
            message_pins.push(MessagePin {
                id: msg.id.as_str(),
                prefix: format!("- 📌 [MSG #{}] ", msg.seq),
                body: render_pinned_message(msg).unwrap_or_else(|| normalize_newlines(&msg.skeletal_summary)),
                source_seq: Some(msg.seq),
            });
        }
    }
    (fixed, message_pins)
}

fn pinned_note_lines(notes: &[LedgerNoteEntry], heads: &BridgeTaskHeads<'_>, keep_originals: bool) -> Vec<FixedLine> {
    let mut pinned: Vec<_> = notes.iter().filter(|note| note.is_pinned).collect();
    pinned.sort_by(|a, b| {
        b.evidence_seq.cmp(&a.evidence_seq).then_with(|| a.id.cmp(&b.id)).then_with(|| a.content.cmp(&b.content))
    });
    let line = |note: &LedgerNoteEntry| {
        let old = heads.is_historical(note);
        FixedLine {
            seq: note.evidence_seq.unwrap_or_default(),
            text: format_note_line(note, old),
            original: (old && keep_originals).then(|| format_note_line(note, false)),
        }
    };
    pinned.into_iter().map(line).collect()
}

fn pinned_file_lines(files: &[HotFileEntry]) -> Vec<FixedLine> {
    let mut pinned: Vec<_> = files.iter().filter(|file| file.is_pinned).collect();
    pinned.sort_by(|a, b| {
        a.path_display
            .cmp(&b.path_display)
            .then_with(|| a.rev_short.cmp(&b.rev_short))
            .then_with(|| a.last_touched_seq.cmp(&b.last_touched_seq))
    });
    let line = |file: &HotFileEntry| FixedLine {
        seq: file.last_touched_seq,
        text: format_file_line("📌 [FILE]", file),
        original: None,
    };
    pinned.into_iter().map(line).collect()
}

/// Drops the oldest lines that do not fit and says whether there were any. Only the rendered line goes: the record
/// stays in the history, and the remaining lines keep their order.
fn evict_to_room(lines: &mut Vec<FixedLine>, limit: u64) -> bool {
    let mut token_room = limit;
    let mut room = (limit * 4).min(32 * 1024);
    let mut order = (0..lines.len()).collect::<Vec<_>>();
    order.sort_by_key(|&i| (lines[i].seq, i));
    let mut keep = vec![false; lines.len()];
    for i in order.into_iter().rev() {
        let bytes = lines[i].text.len() as u64 + 1;
        let tokens = estimate_tokens(&lines[i].text) + 1;
        if bytes <= room && tokens <= token_room {
            room -= bytes;
            token_room -= tokens;
            keep[i] = true;
        }
    }
    let mut kept = keep.iter();
    lines.retain(|_| *kept.next().expect("one flag per line"));
    keep.contains(&false)
}

/// The lines so far as the previous renderer wrote them. `originals` are the lines that got shorter since, with their
/// index.
fn legacy_lines(tracker: &LineTokenTracker, originals: Vec<(usize, String)>) -> LineTokenTracker {
    let mut legacy = LineTokenTracker::default();
    let mut originals = originals.into_iter().peekable();
    for (i, line) in tracker.lines.iter().enumerate() {
        match originals.next_if(|(index, _)| *index == i) {
            Some((_, original)) => legacy.push(original),
            None => legacy.push(line.clone()),
        }
    }
    legacy
}

/// Adds the notes that are not pinned. `legacy` is set when current bridge notes and old decisions compete for the room.
fn push_notes(
    tracker: &mut LineTokenTracker,
    mut legacy: Option<LineTokenTracker>,
    notes: &[LedgerNoteEntry],
    heads: &BridgeTaskHeads<'_>,
    limit: u64,
) {
    // Preserve the old relative order; admission is decided independently under contention.
    let mut notes: Vec<_> = notes
        .iter()
        .filter(|n| !n.is_pinned && n.status.as_deref() != Some("revoked"))
        .map(|n| (n, heads.is_historical(n)))
        .filter(|(n, old)| legacy.is_some() || !*old || n.kind != "progress")
        .collect();
    notes.sort_by(|(a, _), (b, _)| {
        open_work_first(a.status.as_deref())
            .cmp(&open_work_first(b.status.as_deref()))
            .then_with(|| b.evidence_seq.cmp(&a.evidence_seq))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.content.cmp(&b.content))
    });
    // Label the notes only when one carries standing rules and both still fit.
    let labelled = notes
        .iter()
        .find(|(n, old)| !old && n.id.starts_with("bridge-ledger-") && has_standing_rules(&n.content))
        .is_some_and(|(n, old)| {
            tracker.tokens_if_push(&format!("{STANDING_LABEL}\n{}", format_note_line(n, *old))) <= limit
        });
    if labelled {
        tracker.push(STANDING_LABEL.to_owned());
        if let Some(legacy) = &mut legacy {
            legacy.push(STANDING_LABEL.to_owned());
        }
    }
    if let Some(legacy) = legacy {
        push_budgeted_bridge_notes(tracker, legacy, notes, limit);
        return;
    }
    for (note, old) in notes {
        let line = format_note_line(note, old);
        if tracker.tokens_if_push(&line) <= limit {
            tracker.push(line);
        }
    }
}

/// Most files listed that are not pinned. Without a cap the list grew to fill whatever room the notes left.
const HOT_FILES_SHOWN: usize = 20;

/// Adds the files that are not pinned, last touched first.
fn push_hot_files(tracker: &mut LineTokenTracker, files: &[HotFileEntry], limit: u64) {
    let mut files: Vec<_> = files.iter().filter(|file| !file.is_pinned).collect();
    files.sort_by(|a, b| {
        b.last_touched_seq
            .cmp(&a.last_touched_seq)
            .then_with(|| a.path_display.cmp(&b.path_display))
            .then_with(|| a.rev_short.cmp(&b.rev_short))
    });
    for file in files.into_iter().take(HOT_FILES_SHOWN) {
        let line = format_file_line("[HOT]", file);
        if tracker.tokens_if_push(&line) <= limit {
            tracker.push(line);
        }
    }
}

fn format_file_line(label: &str, file: &HotFileEntry) -> String {
    let path = normalize_newlines(&file.path_display);
    format!("- {label} {path} (rev: {}, seq: #{})", file.rev_short, file.last_touched_seq)
}

fn push_message_pins(tracker: &mut LineTokenTracker, pins: Vec<MessagePin<'_>>, limit: u64) -> bool {
    let mut pins: Vec<_> = pins
        .into_iter()
        .map(|pin| {
            let hint = pin.source_seq.map_or_else(|| "[原文见消息记录]".to_owned(), |seq| format!("[原文见 #{seq}]"));
            let full = format!("{}{}", pin.prefix, pin.body);
            let reference = format!("{}{hint}", pin.prefix);
            let reserve = if pin.body.is_empty() {
                estimate_tokens(&reference)
            } else {
                estimate_tokens(&full).min(estimate_tokens(&reference))
            } + 1;
            (pin, hint, full, reference, reserve)
        })
        .collect();
    let mut remaining = pins.iter().map(|(_, _, _, _, reserve)| *reserve).sum::<u64>();
    let mut shortened = false;
    if tracker.current_tokens() + remaining > limit {
        let mut tokens = limit.saturating_sub(tracker.current_tokens());
        let mut bytes = tokens * 4;
        pins.sort_by_key(|(pin, ..)| std::cmp::Reverse(pin.source_seq));
        pins.retain(|(_, _, full, reference, reserve)| {
            let size = full.len().min(reference.len()) as u64 + 1;
            if size > bytes || *reserve > tokens {
                remaining -= reserve;
                shortened = true;
                return false;
            }
            tokens -= reserve;
            bytes -= size;
            true
        });
    }
    for (pin, hint, full, reference, reserve) in pins {
        remaining -= reserve;
        let available = limit.saturating_sub(remaining);
        if !pin.body.is_empty()
            && (tracker.tokens_if_push(&full) <= available || estimate_tokens(&full) <= estimate_tokens(&reference))
        {
            tracker.push(full);
            continue;
        }
        shortened |= !pin.body.is_empty();
        let room = available.saturating_sub(tracker.tokens_if_push(&reference) + 1);
        let excerpt = truncate_to_token_budget(&pin.body, room);
        tracker.push(if excerpt.is_empty() { reference } else { format!("{}{excerpt} {hint}", pin.prefix) });
    }
    shortened
}

fn push_tier1_summary(tracker: &mut LineTokenTracker, summary: &str, limit: u64) {
    let summary = normalize_newlines(summary.trim());
    if !summary.is_empty() {
        let full_line = format!("摘要: {}", summary);
        if tracker.tokens_if_push(&full_line) <= limit {
            tracker.push(full_line);
        } else {
            let remaining = limit.saturating_sub(tracker.current_tokens()).saturating_sub(1); // for the line break
            let prefix_cost = estimate_tokens("摘要: ");
            if remaining > prefix_cost {
                let truncated = truncate_to_token_budget(&summary, remaining - prefix_cost);
                if !truncated.is_empty() {
                    let line = format!("摘要: {}", truncated);
                    if tracker.tokens_if_push(&line) <= limit {
                        tracker.push(line);
                    }
                }
            }
        }
    }
}

/// Tier 1 keeps current unfinished bridge progress and the bodies of independent bridge notes
/// the old renderer admitted, if they fit together. A newly affordable historical decision
/// may use spare space but cannot evict either. Under pressure compact progress first; when
/// even that is too large, preserve old admissions before admitting additional current steps.
fn push_budgeted_bridge_notes(
    tracker: &mut LineTokenTracker,
    mut legacy: LineTokenTracker,
    notes: Vec<(&LedgerNoteEntry, bool)>,
    limit: u64,
) {
    struct Candidate {
        full: String,
        compact: Option<String>,
        current: bool,
        protected: bool,
        legacy_kept: bool,
        chosen: bool,
    }
    // All notes follow the Tier 1 header. Each costs one ASCII separator in either order.
    let cost = |line: &str| {
        let (ascii, non_ascii) = count_token_chars(line);
        (ascii + 1, non_ascii)
    };
    let fits = |(ascii, non_ascii): (u64, u64)| ascii.div_ceil(4) + non_ascii <= limit;
    let add = |a: (u64, u64), b: (u64, u64)| (a.0 + b.0, a.1 + b.1);
    let prefix = (tracker.ascii_chars, tracker.non_ascii_chars);
    let mut candidates = Vec::new();
    for (note, old) in notes {
        let original = format_note_line(note, false);
        let legacy_kept = legacy.tokens_if_push(&original) <= limit;
        if legacy_kept {
            legacy.push(original.clone());
        }
        if old && note.kind == "progress" {
            continue;
        }
        let bridge = note.id.starts_with("bridge-ledger-") && note.task_key.is_some();
        let current = bridge && !old && open_work_first(note.status.as_deref()) == 0;
        let protected = bridge && note.kind != "progress" && legacy_kept;
        let full = if old { format_note_line(note, true) } else { original };
        candidates.push((note, Candidate { full, compact: None, current, protected, legacy_kept, chosen: false }));
    }

    let mut total = candidates
        .iter()
        .filter(|(_, c)| c.current || c.protected)
        .fold(prefix, |total, (_, c)| add(total, cost(&c.full)));
    // Shorten only as many progress bodies as needed, starting with lower-ranked progress.
    // Keep the state, next step, evidence and anchors in the note; omit only free-form text.
    if !fits(total) {
        for (note, c) in candidates.iter_mut().rev() {
            if !c.current || note.kind != "progress" {
                continue;
            }
            if let Some(compact) = compact_bridge_progress(note) {
                let old = cost(&c.full);
                let new = cost(&compact);
                let smaller = (total.0 - old.0 + new.0, total.1 - old.1 + new.1);
                if smaller.0.div_ceil(4) + smaller.1 < total.0.div_ceil(4) + total.1 {
                    total = smaller;
                    c.compact = Some(compact);
                    if fits(total) {
                        break;
                    }
                }
            }
        }
    }
    let mut used = prefix;
    for priority in 0..3 {
        for (_, c) in &mut candidates {
            let required = c.current || c.protected;
            let rank = if required && c.legacy_kept {
                0
            } else if required {
                1
            } else {
                2
            };
            if rank != priority {
                continue;
            }
            let size = cost(c.compact.as_deref().unwrap_or(&c.full));
            let after = add(used, size);
            if fits(after) {
                used = after;
                c.chosen = true;
            }
        }
    }
    for (_, c) in candidates {
        if c.chosen {
            tracker.push(c.compact.unwrap_or(c.full));
        }
    }
}

fn compact_bridge_progress(note: &LedgerNoteEntry) -> Option<String> {
    let mut entry = serde_json::from_str::<serde_json::Value>(&note.content).ok()?;
    let entry = entry.as_object_mut()?;
    if entry.get("next_step")?.as_str()?.trim().is_empty() || !entry.contains_key("text") {
        return None;
    }
    entry.insert("text".into(), serde_json::Value::String("[Progress details omitted; see task ledger.]".into()));
    Some(format_note_line_with_content(note, false, &serde_json::to_string(entry).ok()?))
}

fn render_pinned_message(msg: &Message) -> Option<String> {
    let mut parts = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text } => {
                let t = text.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
            Block::Image { blob, alt_text } => {
                let alt = alt_text.as_deref().unwrap_or("原始图像");
                parts.push(format!("[📌 保留图像 #{}: {}]", blob.rev_short, alt));
            }
            Block::ToolUse { name, rationale, .. } => {
                let rat = rationale.as_deref().map(|r| format!(" ({})", r.trim())).unwrap_or_default();
                parts.push(format!("[工具 {}#{}{}]", name, msg.seq, rat));
            }
            Block::SystemSquash { summary, .. } => {
                if !summary.trim().is_empty() {
                    parts.push(summary.trim().to_string());
                }
            }
            Block::Reasoning { .. }
            | Block::ToolResult { .. }
            | Block::PrefetchedContext { .. }
            | Block::HarnessNote { .. } => {}
        }
    }
    for n in &msg.extracted_notes {
        parts.push(format_extracted_note(n));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

fn has_standing_rules(content: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|entry| entry.get("standing")?.as_str().map(|text| !text.trim().is_empty()))
        .unwrap_or(false)
}

fn format_note_line(n: &LedgerNoteEntry, historical: bool) -> String {
    // Keep the pinned/decision content, evidence and anchors, not its obsolete execution fields.
    // Work on a rendering copy only: ledger reads and checkpoint bytes retain the original entry.
    let is_bridge = n.id.starts_with("bridge-ledger-");
    let mut content = normalize_newlines(&n.content);
    if historical || is_bridge {
        if let Ok(serde_json::Value::Object(mut entry)) = serde_json::from_str(&n.content) {
            if historical {
                // The task's latest entry carries its current state, rules and experience.
                for key in ["status", "next_step", "standing", "work_style"] {
                    entry.remove(key);
                }
            }
            if is_bridge {
                entry.retain(|k, v| match v {
                    serde_json::Value::Array(arr) => !arr.is_empty(),
                    serde_json::Value::String(s) if matches!(k.as_str(), "standing" | "work_style") => {
                        !s.trim().is_empty()
                    }
                    serde_json::Value::Null => false,
                    _ => true,
                });
            }
            content = serde_json::Value::Object(entry).to_string();
        }
    }
    format_note_line_with_content(n, historical, &content)
}

fn format_note_line_with_content(n: &LedgerNoteEntry, historical: bool, content: &str) -> String {
    let pin_prefix = if n.is_pinned { "📌 " } else { "" };
    let status = if historical { Some("historical") } else { n.status.as_deref() };
    format!("- {pin_prefix}[{}] {content}", note_label(&n.kind, n.task_key.as_deref(), status, n.evidence_seq))
}

pub(super) fn format_extracted_note(n: &NoteTag) -> String {
    format!("[{}] {}", note_label(&n.kind, n.task_key.as_deref(), n.status.as_deref(), n.evidence_seq), n.content)
}
