//! Optional measurement of locally captured SDK prompts, independent of reconstructed text.
use super::{cuts, handoff_sections, percentiles, SESSION_KINDS};
use harness_store::Store;
use harness_types::handoff_prompt::HANDOFF_PROMPT;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

const MIN_FIELD_BYTES: usize = 32;
const MAX_CAPTURE_ROW_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Capture {
    new_native_session: String,
    prompt: String,
}

#[derive(Default)]
struct Overlap {
    eligible: usize,
    tower: usize,
    ledger: usize,
    either: usize,
}

#[derive(Default)]
struct Row {
    seen: bool,
    duplicate: bool,
    overlap: Option<Overlap>,
}

fn overlap(prompt: &str) -> Option<Overlap> {
    let labels = handoff_sections().map(|(_, label)| label);
    let mut tail = prompt.strip_prefix(HANDOFF_PROMPT.intro.as_str())?;
    let mut parts = [""; 5];
    for (i, label) in labels[..5].iter().enumerate() {
        tail = tail.strip_prefix(label)?;
        if i < 4 {
            let next = labels[i + 1];
            // A verbatim label inside private prompt content may be ambiguous.
            // Prefer an unknown sample to plausible but incorrectly split text.
            let (part, rest) = tail.split_once(next)?;
            if rest.contains(next) {
                return None;
            }
            parts[i] = part;
            tail = &tail[part.len()..];
        } else {
            parts[i] = tail;
        }
    }
    let tower = parts[1];
    let ledger: Vec<Value> = serde_json::from_str(parts[2]).ok()?;
    let ledger_texts: Vec<_> = ledger.iter().map(|v| v["text"].as_str()).collect::<Option<_>>()?;
    let mut stream = serde_json::Deserializer::from_str(parts[4]).into_iter::<Vec<Value>>();
    let actions = stream.next()?.ok()?;
    let suffix = &parts[4][stream.byte_offset()..];
    if !suffix.is_empty() && !suffix.starts_with(labels[5]) {
        return None;
    }
    let mut count = Overlap::default();
    for action in actions {
        if !action.is_object() {
            return None;
        }
        for field in ["input", "result"] {
            let value = action.get(field)?;
            if value.is_null() {
                continue;
            }
            let text = value.as_str()?;
            let bytes = text.len();
            if bytes < MIN_FIELD_BYTES || text.trim().is_empty() {
                continue;
            }
            let in_tower = tower.contains(text);
            let in_ledger = ledger_texts.iter().any(|other| other.contains(text));
            count.eligible += bytes;
            if in_tower {
                count.tower += bytes;
            }
            if in_ledger {
                count.ledger += bytes;
            }
            if in_tower || in_ledger {
                count.either += bytes;
            }
        }
    }
    Some(count)
}

pub fn captured_report(db: &Path, path: &Path) -> Result<Value, &'static str> {
    let store = Store::open_offline_snapshot(db).map_err(|_| "could not open captured-packet database")?;
    let cuts = cuts(&store).map_err(|_| "could not map captured-packet windows")?;
    let mut targets = BTreeMap::new();
    for (i, cut) in cuts.iter().enumerate() {
        if let Some(native) = cut.native.as_deref() {
            targets.entry(native).and_modify(|index| *index = None).or_insert(Some(i));
        }
    }
    let mut counts: Vec<Row> = (0..cuts.len()).map(|_| Row::default()).collect();
    let mut reader = BufReader::new(File::open(path).map_err(|_| "could not open captured packets")?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = (&mut reader)
            .take(MAX_CAPTURE_ROW_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| "could not read captured packets")?;
        if size == 0 {
            break;
        }
        if size > MAX_CAPTURE_ROW_BYTES {
            if line.last() != Some(&b'\n') {
                reader.skip_until(b'\n').map_err(|_| "could not read captured packets")?;
            }
            continue;
        }
        let Ok(capture) = serde_json::from_slice::<Capture>(&line) else {
            continue;
        };
        let Some(Some(index)) = targets.get(capture.new_native_session.as_str()) else {
            continue;
        };
        let row = &mut counts[*index];
        if row.seen {
            row.duplicate = true;
            row.overlap = None;
        } else {
            row.seen = true;
            row.overlap = overlap(&capture.prompt);
        }
    }
    let by_kind: BTreeMap<_,_> = SESSION_KINDS.into_iter().map(|(kind, name)| {
        let selected: Vec<_> = cuts.iter().zip(&counts).filter(|(cut,_)| cut.kind == kind)
            .map(|(_, row)| row).collect();
        let stats = |get: fn(&Overlap) -> usize| {
            percentiles(selected.iter().map(|row| row.overlap.as_ref().map(get)), selected.len())
        };
        (name, json!({
            "cuts":selected.len(),
            "capture_rows_matched_to_cut":selected.iter().filter(|r| r.seen).count(),
            "duplicate_capture_cuts":selected.iter().filter(|r| r.duplicate).count(),
            "unparsed_capture_cuts":selected.iter().filter(|r| r.seen && !r.duplicate && r.overlap.is_none()).count(),
            "eligible_action_field_utf8_bytes":stats(|x|x.eligible),
            "actions_against_tower_utf8_bytes":stats(|x|x.tower),
            "actions_against_ledger_utf8_bytes":stats(|x|x.ledger),
            "actions_against_either_utf8_bytes":stats(|x|x.either)
        }))
    }).collect();
    Ok(json!({
        "rule":"Count full, nonblank decoded input/result fields at least the minimum length when they are exact case-sensitive substrings of the captured tower text or any decoded ledger text field. Count each action field once in the union. Excludes labels, wrappers, partial matches and JSON escaping. Unknown captures are excluded; not an estimate of removable bytes or tokens.",
        "minimum_action_field_utf8_bytes":MIN_FIELD_BYTES,
        "by_session_kind":by_kind
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_framing_does_not_guess_ambiguous_sections() {
        let [request, tower, ledger, anchors, actions, resume_history] = handoff_sections().map(|(_, label)| label);
        let packet = format!(
            "{}{request}fixture request{tower}fixture tower{ledger}[]{anchors}{actions}[]",
            HANDOFF_PROMPT.intro
        );
        assert_eq!(overlap(&packet).unwrap().either, 0);
        assert_eq!(overlap(&format!("{packet}{resume_history}bounded past history")).unwrap().eligible, 0);
        assert!(overlap(&format!("{packet}{tower}ambiguous label")).is_none());
        assert!(overlap(&format!("{packet}unrecognized suffix")).is_none());
    }
}
