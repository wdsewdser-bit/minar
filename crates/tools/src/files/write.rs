//! Writes of whole files, checked and prepared in memory.

use std::fs;
use std::path::Path;

use harness_types::RejectionCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::edit::split_lines_preserve_ending;
use super::paths::{resolve_workspace_path, WorkspacePath};
use super::{compute_blake3, stale_revision};
use crate::journal::ChangeOperation;
use crate::ToolsError;

/// Parameters for h.write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteOptions {
    #[serde(default)]
    pub expected_rev: Option<String>,
    #[serde(default)]
    pub force: bool,
}

/// A write that has passed all checks: the content before and after it. h.edit, h.write and h.apply_patch end here.
#[derive(Clone, Debug)]
pub struct PreparedWrite {
    pub wp: WorkspacePath,
    pub operation: ChangeOperation,
    pub before_bytes: Option<Vec<u8>>,
    pub before_rev_short: Option<String>,
    pub before_blake3: Option<String>,
    pub after_bytes: Vec<u8>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

/// Validate h.write CAS preconditions and generate in-memory unified diff.
pub fn prepare_write(
    workspace_root: &Path,
    user_path: &str,
    content: &str,
    opts: WriteOptions,
) -> Result<PreparedWrite, ToolsError> {
    prepare_write_bytes(workspace_root, user_path, content, opts, None)
}

pub(crate) fn prepare_write_bytes(
    workspace_root: &Path,
    user_path: &str,
    content: &str,
    opts: WriteOptions,
    encoded: Option<Vec<u8>>,
) -> Result<PreparedWrite, ToolsError> {
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    // Models often send the optional expected_rev as "": treat blank as absent.
    let mut opts = opts;
    if opts.expected_rev.as_deref().is_some_and(|s| s.trim().is_empty()) {
        opts.expected_rev = None;
    }
    let mut encoding = crate::text_codec::Encoding::Utf8;
    let (operation, before_bytes, before_blake3, before_rev_short, before_text) = if wp.abs.exists() {
        let raw = fs::read(&wp.abs)?;
        let (full, short) = compute_blake3(&raw);
        // Full replacement only requires the raw revision and rollback bytes.
        let (text, detected) = crate::text_codec::decode(&raw)
            .unwrap_or_else(|_| (String::from_utf8_lossy(&raw).into_owned(), crate::text_codec::Encoding::Utf8));
        encoding = detected;

        let refusal = match opts.expected_rev.as_deref() {
            _ if opts.force => None,
            Some(expected) if expected == short || expected == full => None,
            Some(expected) => Some(format!("stale revision on {}: expected {expected}, actual {short}", wp.display)),
            // Somebody else may have created or changed it: never overwrite blindly.
            None => Some(format!(
                "refusing to overwrite existing file {} without matching expected_rev or force=true (actual rev: {short})",
                wp.display
            )),
        };
        if let Some(message) = refusal {
            let lines = split_lines_preserve_ending(&text);
            let expected = opts.expected_rev.as_deref();
            return Err(stale_revision(&wp.display, message, expected, (&full, &short), &lines, (1, 15)));
        }

        (ChangeOperation::Replace, Some(raw), Some(full), Some(short), text)
    } else {
        if let Some(exp) = opts.expected_rev.as_deref() {
            if !opts.force {
                return Err(ToolsError::rejected(
                    RejectionCode::StaleRevision,
                    format!("stale revision on {}: expected {}, but file does not exist", wp.display, exp),
                    json!({
                        "path": wp.display,
                        "expected_rev": exp,
                        "actual_rev_short": Value::Null,
                        "actual_blake3": Value::Null,
                    }),
                ));
            }
        }
        (ChangeOperation::Create, None, None, None, String::new())
    };

    // A clipped read still carries the file's real revision, so the check above lets it through and
    // the middle would be deleted. Shell output is often saved as a log, hence only refused in place
    // of a file and without force. An apply_patch update is built from the file itself.
    if encoded.is_none() {
        use crate::output_limit::{MARK, READ_MARK};
        let hole = |mark: &str| content.contains(mark.trim()) && !before_text.contains(mark.trim());
        if hole(READ_MARK) {
            return Err(ToolsError::InvalidArgument(format!(
                "refusing to write {}: the content still has \"{}\", so the missing middle would be deleted. Change just the lines you need with h.edit (the same expected_rev works), or read the whole file with h.read(path, {{force: true}}) and write that",
                wp.display, READ_MARK.trim()
            )));
        }
        if before_bytes.is_some() && !opts.force && hole(MARK) {
            return Err(ToolsError::InvalidArgument(format!(
                "refusing to replace {}: the content still has \"{}\", so its middle is missing. Change just the lines you need with h.edit, or pass force: true if a shortened copy is what you want",
                wp.display, MARK.trim()
            )));
        }
    }

    let normalized;
    let (content, after_bytes) = if let Some(bytes) = encoded {
        (content, bytes)
    } else {
        normalized = crate::text_codec::match_eol(&before_text, content);
        let bytes = encoding.encode(&normalized).unwrap_or_else(|_| normalized.as_bytes().to_vec());
        (normalized.as_str(), bytes)
    };
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, content);

    Ok(PreparedWrite {
        wp,
        operation,
        before_bytes,
        before_rev_short,
        before_blake3,
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// Generate in-memory unified diff with similar crate.
pub fn build_unified_diff(path_display: &str, before: &str, after: &str) -> String {
    crate::text_codec::diff_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path_display}"), &format!("b/{path_display}"))
        .to_string()
}
