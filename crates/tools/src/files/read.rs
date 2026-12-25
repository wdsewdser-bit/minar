//! Reads lines of a file, or its outline, together with the revision.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::edit::strip_line_ending;
use super::paths::resolve_workspace_path;
use super::{check_cancelled, file_step};
use crate::{CancelToken, ToolsError};

/// Parameters for h.read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOptions {
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub outline_only: bool,
}

/// Single symbol outline entry when outline_only is true.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineEntry {
    pub line: usize,
    pub text: String,
}

/// Result of h.read carrying full BLAKE3 digest and 8-char rev_short.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: String,
    pub rev_short: String,
    pub blake3: String,
    pub bytes: u64,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub numbered_content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<OutlineEntry>,
}

// Hash whole buffered reads, not individual lines (a log may have millions).
pub(super) struct HashReader {
    pub(super) file: fs::File,
    pub(super) hash: blake3::Hasher,
    pub(super) bytes: u64,
}

impl HashReader {
    pub(super) fn open(path: &Path) -> io::Result<BufReader<Self>> {
        Ok(BufReader::with_capacity(
            64 * 1024,
            Self { file: fs::File::open(path)?, hash: blake3::Hasher::new(), bytes: 0 },
        ))
    }
}

impl Read for HashReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

// Only a non-UTF-8 file needs a second pass. Rewind the same handle, retaining
// the hash of the original bytes, not the transcoded text used for line numbers.
pub(super) fn decode_again(reader: &mut BufReader<HashReader>) -> Result<io::Cursor<Vec<u8>>, ToolsError> {
    use std::io::Seek;
    let inner = reader.get_mut();
    inner.file.rewind()?;
    inner.hash.reset();
    inner.bytes = 0;
    let mut bytes = Vec::new();
    inner.read_to_end(&mut bytes)?;
    let (text, _) = crate::text_codec::decode(&bytes)?;
    Ok(io::Cursor::new(text.into_bytes()))
}

/// Read a file line slice or symbol outline along with its disk BLAKE3 revision.
pub fn read_file(workspace_root: &Path, user_path: &str, opts: ReadOptions) -> Result<ReadResult, ToolsError> {
    read_file_with_cancel(workspace_root, user_path, opts, None)
}

/// Cancellable variant of read_file.
pub fn read_file_with_cancel(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
) -> Result<ReadResult, ToolsError> {
    check_cancelled(cancel, "read cancelled before execution")?;
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let start = opts.start.unwrap_or(1);
    if start == 0 {
        return Err(ToolsError::InvalidArgument("start line must be >= 1".to_owned()));
    }
    let end = opts.end.unwrap_or(usize::MAX);
    if end < start {
        return Err(ToolsError::InvalidArgument(format!("end line ({end}) must be >= start line ({start})")));
    }
    let mut reader = HashReader::open(&wp.abs)?;
    let mut decoded = None;
    let mut total_lines = 0;
    let mut raw = Vec::new();
    // Bound both renderings during the scan, without shortening the digest or line count.
    // read_many charges the full serialized result against its shared 1 MiB limit.
    const LIMIT: usize = 1024 * 1024;
    let mut content = crate::output_limit::Capture::default();
    let mut numbered_content = crate::output_limit::Capture::default();
    let mut outline = Vec::new();
    let mut symbols = crate::outline::Outline::of(&wp.abs);
    let mut numbered = false;
    let mut stopped_at_end = false;
    loop {
        let input: &mut dyn BufRead = match &mut decoded {
            Some(text) => text,
            None => &mut reader,
        };
        if input.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        total_lines += 1;
        if total_lines & 0xff == 0 {
            check_cancelled(cancel, "read cancelled during line scan")?;
        }
        let Ok(line) = std::str::from_utf8(&raw) else {
            decoded = Some(decode_again(&mut reader)?);
            raw.clear();
            total_lines = 0;
            content = Default::default();
            numbered_content = Default::default();
            numbered = false;
            outline.clear();
            symbols = crate::outline::Outline::of(&wp.abs);
            continue;
        };
        let line = without_bom(total_lines, line);
        let selected = if opts.outline_only { symbols.takes(line) } else { (start..=end).contains(&total_lines) };
        if selected {
            let body = strip_line_ending(line);
            if numbered {
                numbered_content.push(b"\n", LIMIT);
            }
            numbered = true;
            numbered_content.push(format!("{total_lines}: ").as_bytes(), LIMIT);
            numbered_content.push(body.as_bytes(), LIMIT);
            if !opts.outline_only {
                content.push(line.as_bytes(), LIMIT);
            } else if !numbered_content.truncated() {
                outline.push(OutlineEntry { line: total_lines, text: body.to_owned() });
            }
        }
        raw.clear();
        if !opts.outline_only && total_lines >= end {
            stopped_at_end = true;
            file_step("read_line_parse_stopped");
            break;
        }
    }
    if stopped_at_end {
        // Stream-stop line parsing/UTF-8 validation once the requested range is read;
        // drain remaining bytes directly in 64 KiB chunks to compute exact blake3 & total_lines.
        if let Some(ref cursor) = decoded {
            let pos = (cursor.position() as usize).min(cursor.get_ref().len());
            let tail = &cursor.get_ref()[pos..];
            if !tail.is_empty() {
                total_lines += tail.iter().filter(|&&b| b == b'\n').count();
                if *tail.last().unwrap() != b'\n' {
                    total_lines += 1;
                }
            }
        } else {
            let mut saw_tail = false;
            let mut last_byte = b'\n';
            loop {
                check_cancelled(cancel, "read cancelled during tail scan")?;
                let chunk = reader.fill_buf()?;
                if chunk.is_empty() {
                    break;
                }
                saw_tail = true;
                last_byte = *chunk.last().unwrap();
                total_lines += chunk.iter().filter(|&&b| b == b'\n').count();
                let n = chunk.len();
                reader.consume(n);
            }
            if saw_tail && last_byte != b'\n' {
                total_lines += 1;
            }
        }
    }
    check_cancelled(cancel, "read cancelled after line scan")?;
    if !opts.outline_only && start > total_lines && (total_lines != 0 || opts.start.is_some()) {
        return Err(ToolsError::InvalidArgument(format!(
            "start line ({start}) is past EOF ({} has {total_lines} lines)",
            wp.display
        )));
    }
    if numbered_content.truncated() {
        outline.clear();
    }
    let content = String::from_utf8_lossy(&content.finish(LIMIT).0).into_owned();
    let numbered_content = String::from_utf8_lossy(&numbered_content.finish(LIMIT).0).into_owned();
    let reader = reader.into_inner();
    let blake3 = reader.hash.finalize().to_hex().to_string();
    Ok(ReadResult {
        path: wp.display,
        rev_short: blake3[..8].to_owned(),
        blake3,
        bytes: reader.bytes,
        total_lines,
        start_line: if opts.outline_only {
            1
        } else if total_lines == 0 {
            0
        } else {
            start
        },
        end_line: if opts.outline_only { total_lines } else { end.min(total_lines) },
        content,
        numbered_content,
        outline,
    })
}

/// A byte order mark says how the file is stored and is no part of its first line; edit and write keep it.
pub(super) fn without_bom(line: usize, text: &str) -> &str {
    if line == 1 {
        text.strip_prefix('\u{feff}').unwrap_or(text)
    } else {
        text
    }
}
