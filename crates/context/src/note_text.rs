//! How notes are written in the texts a model reads.

use crate::normalize_newlines;

/// Stored notes and their parser use the kind "reasoning"; a model reads it as "rationale".
pub fn note_display_kind(kind: &str) -> &str {
    match kind {
        "reasoning" => "rationale",
        _ => kind,
    }
}

/// The label of a note: `note:<kind> task=.. status=.. evidence=#..`, without the parts the note does not have.
pub(crate) fn note_label(
    kind: &str,
    task_key: Option<&str>,
    status: Option<&str>,
    evidence_seq: Option<u64>,
) -> String {
    let mut label = format!("note:{}", note_display_kind(kind));
    if let Some(task) = task_key {
        label.push_str(&format!(" task={task}"));
    }
    if let Some(status) = status {
        label.push_str(&format!(" status={status}"));
    }
    if let Some(seq) = evidence_seq {
        label.push_str(&format!(" evidence=#{seq}"));
    }
    normalize_newlines(&label)
}

/// First part of a sort key that puts open work before everything else.
pub(crate) fn open_work_first(status: Option<&str>) -> u8 {
    match status {
        Some("todo" | "active" | "blocked") => 0,
        _ => 1,
    }
}
