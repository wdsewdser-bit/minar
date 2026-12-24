//! Reads a part of a stored blob, checks it against the hash of the blob and cuts a page out of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::Connection;

use super::{EvidenceAnchor, MAX_EVIDENCE_SLICE_BYTES};
use crate::blobs::{get_blob_meta_with_conn, BlobStorageKind};

/// Checks a large evidence file before the writer is taken, because hashing it would hold up every
/// other write. The page digests stay cached, so the transaction only checks the pages it returns.
/// A failure is left to the transaction, which repeats every check.
pub(crate) fn verify_evidence_file(conn: &Connection, root_dir: &Path, blob_hash: &str) {
    let Ok(Some(record)) = get_blob_meta_with_conn(conn, blob_hash) else { return };
    let (BlobStorageKind::File, Some(relpath)) = (record.storage, record.relpath) else { return };
    let Ok(len) = usize::try_from(record.blob_ref.bytes) else { return };
    let _ = evidence_window(&root_dir.join(relpath), len, blob_hash, EvidenceAnchor::Head, 0);
}

// Files are content-addressed. Cache only page digests derived from a verified
// file, never access decisions or evidence bytes. Recheck the pages we serve
// even if a same-length overwrite did not advance the filesystem timestamp.
pub(super) fn evidence_window(
    path: &Path,
    len: usize,
    hash: &str,
    anchor: EvidenceAnchor,
    offset: usize,
) -> std::io::Result<Option<(Vec<u8>, usize)>> {
    use std::collections::VecDeque;
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::{Arc, Mutex};
    const PAGE: usize = 16 * 1024;
    type Key = (PathBuf, String, usize, SystemTime);
    type Pages = Arc<Vec<blake3::Hash>>;
    static VERIFIED: Mutex<VecDeque<(Key, Pages)>> = Mutex::new(VecDeque::new());

    let mut file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() != len as u64 {
        return Ok(None);
    }
    let key = meta.modified().ok().map(|time| (path.to_owned(), hash.to_owned(), len, time));
    let cached = key.as_ref().and_then(|key| {
        let cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        cache.iter().find(|(k, _)| k == key).map(|(_, pages)| Arc::clone(pages))
    });
    let pages = if let Some(pages) = cached {
        pages
    } else {
        let mut hasher = blake3::Hasher::new();
        let mut digests = Vec::new();
        let mut buf = vec![0; PAGE];
        for start in (0..len).step_by(PAGE) {
            let chunk = &mut buf[..PAGE.min(len - start)];
            file.read_exact(chunk)?;
            hasher.update(chunk);
            digests.push(blake3::hash(chunk));
        }
        if hasher.finalize().to_hex().as_str() != hash {
            return Ok(None);
        }
        let pages = Arc::new(digests);
        if let Some(key) = key {
            let mut cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
            cache.truncate(15);
            cache.push_front((key, Arc::clone(&pages)));
        }
        pages
    };
    // Include enough bytes on both sides to snap UTF-8 boundaries.
    let (lo, hi) = match anchor {
        EvidenceAnchor::Head => (offset.min(len), offset.saturating_add(MAX_EVIDENCE_SLICE_BYTES)),
        EvidenceAnchor::Tail => {
            let end = len.saturating_sub(offset);
            (end.saturating_sub(MAX_EVIDENCE_SLICE_BYTES), end)
        }
    };
    let first = lo.saturating_sub(4) / PAGE;
    let base = first * PAGE;
    let end = hi.saturating_add(4).min(len).div_ceil(PAGE).saturating_mul(PAGE).min(len);
    file.seek(SeekFrom::Start(base as u64))?;
    let mut bytes = vec![0; end - base];
    file.read_exact(&mut bytes)?;
    for (i, chunk) in bytes.chunks(PAGE).enumerate() {
        if blake3::hash(chunk) != pages[first + i] {
            return Ok(None);
        }
    }
    Ok(Some((bytes, base)))
}

pub(super) fn slice_utf8_safe(bytes: &[u8], offset: usize, effective_limit: usize) -> (usize, String, usize, bool) {
    let total_len = bytes.len();
    if total_len == 0 {
        return (0, String::new(), 0, true);
    }
    if let Ok(full_str) = std::str::from_utf8(bytes) {
        let mut start = offset.min(total_len);
        while start > 0 && !full_str.is_char_boundary(start) {
            start -= 1;
        }
        if effective_limit == 0 {
            return (start, String::new(), 0, start >= total_len);
        }
        let raw_end = start.saturating_add(effective_limit).min(total_len);
        let mut end = raw_end;
        while end > start && !full_str.is_char_boundary(end) {
            end -= 1;
        }
        let sub = &full_str[start..end];
        let len = end - start;
        let eof = end >= total_len;
        return (start, sub.to_owned(), len, eof);
    }
    let mut start = offset.min(total_len);
    let mut back = 0usize;
    while back < 3 && start > 0 && (bytes[start] & 0xC0) == 0x80 {
        start -= 1;
        back += 1;
    }
    if effective_limit == 0 {
        return (start, String::new(), 0, start >= total_len);
    }
    let tail = &bytes[start..];
    let len = utf8_safe_prefix_len(tail, effective_limit);
    let end = start + len;
    let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
    (start, text, len, end >= total_len)
}

pub(super) fn slice_utf8_safe_anchored(
    bytes: &[u8],
    anchor: EvidenceAnchor,
    offset: usize,
    effective_limit: usize,
) -> (usize, usize, String, bool, usize) {
    let total_len = bytes.len();
    if total_len == 0 {
        return (0, 0, String::new(), false, 0);
    }
    match anchor {
        EvidenceAnchor::Head => {
            if let Ok(full_str) = std::str::from_utf8(bytes) {
                let mut start = offset.min(total_len);
                while start > 0 && !full_str.is_char_boundary(start) {
                    start -= 1;
                }
                if effective_limit == 0 {
                    return (start, start, String::new(), start < total_len, start);
                }
                let raw_end = start.saturating_add(effective_limit).min(total_len);
                let mut end = raw_end;
                while end > start && !full_str.is_char_boundary(end) {
                    end -= 1;
                }
                let sub = &full_str[start..end];
                return (start, end, sub.to_owned(), end < total_len, end);
            }
            let mut start = offset.min(total_len);
            let mut back = 0usize;
            while back < 3 && start > 0 && (bytes[start] & 0xC0) == 0x80 {
                start -= 1;
                back += 1;
            }
            if effective_limit == 0 {
                return (start, start, String::new(), start < total_len, start);
            }
            let tail = &bytes[start..];
            let len = utf8_safe_prefix_len(tail, effective_limit);
            let end = start + len;
            let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            (start, end, text, end < total_len, end)
        }
        EvidenceAnchor::Tail => {
            if let Ok(full_str) = std::str::from_utf8(bytes) {
                let mut end = total_len.saturating_sub(offset);
                while end > 0 && !full_str.is_char_boundary(end) {
                    end -= 1;
                }
                if effective_limit == 0 {
                    return (end, end, String::new(), end > 0, total_len - end);
                }
                let raw_start = end.saturating_sub(effective_limit);
                let mut start = raw_start;
                while start < end && !full_str.is_char_boundary(start) {
                    start += 1;
                }
                let sub = &full_str[start..end];
                return (start, end, sub.to_owned(), start > 0, total_len - start);
            }
            let mut end = total_len.saturating_sub(offset);
            let mut back = 0usize;
            while back < 3 && end > 0 && end < total_len && (bytes[end] & 0xC0) == 0x80 {
                end -= 1;
                back += 1;
            }
            if effective_limit == 0 {
                return (end, end, String::new(), end > 0, total_len - end);
            }
            let mut start = end.saturating_sub(effective_limit);
            let mut fwd = 0usize;
            while fwd < 3 && start < end && (bytes[start] & 0xC0) == 0x80 {
                start += 1;
                fwd += 1;
            }
            let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            (start, end, text, start > 0, total_len - start)
        }
    }
}

fn utf8_safe_prefix_len(buf: &[u8], max_len: usize) -> usize {
    if buf.is_empty() || max_len == 0 {
        return 0;
    }
    let end = buf.len().min(max_len);
    let mut back = 0usize;
    while back < 3 && back < end {
        let idx = end - 1 - back;
        if (buf[idx] & 0xC0) == 0x80 {
            back += 1;
        } else {
            break;
        }
    }
    let lead_idx = end - 1 - back;
    if (buf[lead_idx] & 0xC0) == 0x80 {
        return end;
    }
    let b = buf[lead_idx];
    let expected_len = if b < 0x80 {
        1
    } else if (0xC2..=0xDF).contains(&b) {
        2
    } else if (0xE0..=0xEF).contains(&b) {
        3
    } else if (0xF0..=0xF4).contains(&b) {
        4
    } else {
        1
    };
    if lead_idx + expected_len <= end {
        end
    } else {
        lead_idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_windows_keep_absolute_offsets_and_check_cached_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence");
        let text = "甲😀乙".repeat(14_000);
        let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
        fs::write(&path, &text).unwrap();
        for offset in [0, 16_384, 54_322, 100_000, text.len() - 1] {
            for anchor in [EvidenceAnchor::Head, EvidenceAnchor::Tail] {
                let (window, base) = evidence_window(&path, text.len(), &hash, anchor, offset).unwrap().unwrap();
                assert!(window.len() < text.len());
                let local = match anchor {
                    EvidenceAnchor::Head => offset - base,
                    EvidenceAnchor::Tail => offset - (text.len() - base - window.len()),
                };
                let (s, e, t, _, _) = slice_utf8_safe_anchored(&window, anchor, local, 8192);
                let (a, b, expected, _, _) = slice_utf8_safe_anchored(text.as_bytes(), anchor, offset, 8192);
                assert_eq!((s + base, e + base, t), (a, b, expected));
            }
        }
        fs::write(&path, vec![b'x'; text.len()]).unwrap();
        assert!(evidence_window(&path, text.len(), &hash, EvidenceAnchor::Head, 0).unwrap().is_none());
    }
}
