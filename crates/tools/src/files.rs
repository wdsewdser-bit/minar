//! Workspace file ops (h.read / h.grep / h.edit / h.write), BLAKE3 rev CAS, and similar in-memory diff.

use std::io;

use harness_types::RejectionCode;
use serde_json::json;

use crate::{CancelToken, ToolsError};

mod atomic;
mod copied;
mod edit;
mod glob;
mod paths;
mod read;
mod search;
mod write;

pub use atomic::{atomic_remove_file, atomic_write_bytes, atomic_write_bytes_cas, file_write_lock};
pub(crate) use atomic::{atomic_remove_file_cas, copy_mode};
pub(crate) use copied::correct_copied_edits;
pub use edit::{prepare_edit, resolve_edit_args, EditHunk};
pub use paths::{resolve_workspace_path, WorkspacePath};
pub(crate) use read::ReadResult;
pub use read::{read_file, read_file_with_cancel, ReadOptions};
pub use search::{
    glob_workspace, glob_workspace_with_cancel, grep_workspace, grep_workspace_with_cancel, GlobOptions, GrepOptions,
};
pub(crate) use search::{GlobResult, GrepResult};
pub(crate) use write::prepare_write_bytes;
pub(crate) use write::PreparedWrite;
pub use write::{build_unified_diff, prepare_write, WriteOptions};

use edit::strip_line_ending;

fn check_cancelled(cancel: Option<&CancelToken>, context: &str) -> Result<(), ToolsError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ToolsError::Cancelled(format!("CANCELLED: {context}")));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FILE_STEP_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> = const { std::cell::RefCell::new(None) };
}

/// Calls `hook` with every step that a file operation of this thread reaches, until the guard is dropped.
#[cfg(test)]
pub(crate) fn on_file_step(hook: impl FnMut(&str) + 'static) -> impl Drop {
    struct Unhook;
    impl Drop for Unhook {
        fn drop(&mut self) {
            FILE_STEP_HOOK.set(None);
        }
    }
    FILE_STEP_HOOK.set(Some(Box::new(hook)));
    Unhook
}

/// Names a step of a file operation, so that a test can act exactly there.
fn file_step(_step: &str) {
    #[cfg(test)]
    FILE_STEP_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(_step);
        }
    });
}

/// Nothing is at this path. Unix has an error of its own for a path that goes through a file.
pub(crate) fn is_absent(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// Compute full 64-char hex BLAKE3 digest and 8-char short revision (rev_short).
pub fn compute_blake3(bytes: &[u8]) -> (String, String) {
    let full = blake3::hash(bytes).to_hex().to_string();
    let short = full[..8].to_owned();
    (full, short)
}

/// Folders that no walk of a workspace enters: version control, build output and installed packages.
pub fn is_skipped_dir(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules" | ".venv")
}

/// `expected_rev` does not name what is on disk. The detail has the actual revision and the lines first..=last, so that
/// the next call can be right without another read.
fn stale_revision(
    display: &str,
    message: String,
    expected_rev: Option<&str>,
    (blake3, rev_short): (&str, &str),
    lines: &[&str],
    (first, last): (usize, usize),
) -> ToolsError {
    let last = last.min(lines.len());
    let first = first.min(last);
    ToolsError::rejected(
        RejectionCode::StaleRevision,
        message,
        json!({
            "path": display,
            "expected_rev": expected_rev,
            "actual_rev_short": rev_short,
            "actual_blake3": blake3,
            "slice": {
                "start_line": first,
                "end_line": last,
                "numbered_lines": format_numbered_slice(lines, first, last),
            },
        }),
    )
}

/// Lines first..=last (from 1), each with its number and without its line ending.
fn format_numbered_slice(lines: &[&str], first: usize, last: usize) -> String {
    let numbered = lines.iter().enumerate().take(last).skip(first.max(1) - 1);
    numbered.map(|(i, line)| format!("{}: {}", i + 1, strip_line_ending(line))).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests;
