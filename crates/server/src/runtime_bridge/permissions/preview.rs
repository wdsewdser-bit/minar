//! What an approval card shows.

use super::*;

/// Preview cap; a cut preview says so at its end.
const PERMISSION_PREVIEW_CHARS: usize = 12_000;

/// What the approval card shows, so that nobody approves blind: the real diff of a file change, the command, the
/// patch, else all arguments. As in `approval_resources`, a field the tool ignores is never shown in their place.
pub(in crate::runtime_bridge) fn tool_permission_preview(workspace: &Path, tool: &str, input: &Value) -> Value {
    let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let path = text("path").unwrap_or_default();
    let shown = match canonical_permission_action(tool) {
        "edit" => edit_preview(workspace, &path, input),
        "write" => text("content").map(|content| {
            let opts = harness_tools::files::WriteOptions { expected_rev: None, force: true };
            harness_tools::files::prepare_write(workspace, &path, &content, opts)
                .ok()
                .filter(|plan| plan.before_bytes.is_some() && !plan.unified_diff.is_empty())
                .map_or(content, |plan| plan.unified_diff)
        }),
        "bash" | "daemon_start" => text("cmd").map(|cmd| {
            // Where and how it runs, when that is not the default shell in the workspace root.
            let place: Vec<String> =
                ["cwd", "shell"].into_iter().filter_map(|key| Some(format!("{key}: {}", text(key)?))).collect();
            if place.is_empty() {
                cmd
            } else {
                format!("{cmd}\n[{}]", place.join(", "))
            }
        }),
        "apply_patch" => text("patch"),
        _ => None,
    };
    let shown = shown
        .filter(|shown| !shown.is_empty())
        .or_else(|| {
            input.as_object().filter(|args| !args.is_empty()).and_then(|_| serde_json::to_string_pretty(input).ok())
        })
        .unwrap_or_default();
    let total = shown.chars().count();
    if total <= PERMISSION_PREVIEW_CHARS {
        return json!(shown);
    }
    let head: String = shown.chars().take(PERMISSION_PREVIEW_CHARS).collect();
    json!(format!(
        "{head}\n…(Preview cut short: {total} characters, only the first {PERMISSION_PREVIEW_CHARS} are shown)"
    ))
}

/// A stale or mismatched edit is rejected after approval anyway; still list what the model asked for.
fn edit_preview(workspace: &Path, path: &str, input: &Value) -> Option<String> {
    let edits = input.get("edits")?;
    let rev = input.get("expected_rev").and_then(Value::as_str).map(str::to_owned);
    let mut meant = edits.clone();
    harness_tools::files::correct_copied_edits(workspace, path, &mut meant);
    let plan = harness_tools::files::resolve_edit_args(workspace, path, meant, rev)
        .and_then(|(hunks, rev)| harness_tools::files::prepare_edit(workspace, path, hunks, &rev));
    if let Ok(plan) = plan {
        return Some(plan.unified_diff);
    }
    let one = std::slice::from_ref(edits);
    let lines = |sign: char, text: Option<&Value>| -> String {
        text.and_then(Value::as_str).unwrap_or_default().lines().map(|line| format!("{sign}{line}\n")).collect()
    };
    Some(
        edits
            .as_array()
            .map_or(one, Vec::as_slice)
            .iter()
            .map(|hunk| {
                let at = hunk
                    .get("start")
                    .map(|start| format!("@@ {start}-{} @@\n", hunk.get("end").unwrap_or(start)))
                    .unwrap_or_default();
                format!(
                    "{at}{}{}",
                    lines('-', hunk.get("old_anchor").or_else(|| hunk.get("old"))),
                    lines('+', hunk.get("new_text").or_else(|| hunk.get("new")))
                )
            })
            .collect(),
    )
}
