//! Reads a part of a stored blob, checks it against the hash of the blob and cuts a page out of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::{params, Connection, OptionalExtension};

use super::{EvidenceAnchor, MAX_EVIDENCE_SLICE_BYTES};
use crate::blob_file::read_blob_file;
use crate::blobs::{get_blob_meta_with_conn, BlobRecord, BlobStorageKind};
use crate::cached_sql::CachedSql;
use crate::StoreError;

/// A checked part of a blob.
pub(super) struct EvidenceWindow {
    bytes: Vec<u8>,
    /// Offset of the first byte in the blob.
    base: usize,
    /// Length of the whole blob.
    pub(super) total_len: usize,
}

/// A page of a blob. No end of it lies inside a UTF-8 character.
pub(super) struct EvidencePage {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) text: String,
    /// Where the next page starts, counted from the side the request counted from.
    pub(super) next_offset: usize,
    pub(super) has_more: bool,
    /// The page cap or the read quota allowed less than the request wanted.
    pub(super) clipped: bool,
}

impl EvidenceWindow {
    /// Reads what a page at this offset needs and checks it against the hash of the blob.
    pub(super) fn load(
        conn: &Connection,
        root_dir: &Path,
        record: &BlobRecord,
        anchor: EvidenceAnchor,
        offset: usize,
    ) -> Result<Self, StoreError> {
        let hash = record.blob_ref.blake3.as_str();
        let missing = |entity| StoreError::NotFound { entity, id: hash.to_owned() };
        let corrupted = |kind| {
            StoreError::InvalidArgument(format!("EVIDENCE_BLOB_CORRUPTED: {kind} blob '{hash}' failed integrity check"))
        };
        let total_len = usize::try_from(record.blob_ref.bytes)
            .map_err(|_| StoreError::InvalidArgument(format!("blob byte_len overflow for {hash}")))?;
        let (bytes, base) = match record.storage {
            BlobStorageKind::Evicted => return Err(missing("blob")),
            BlobStorageKind::File => {
                let relpath = record
                    .relpath
                    .as_deref()
                    .ok_or_else(|| StoreError::InvalidArgument(format!("missing relpath for file blob {hash}")))?;
                let path = root_dir.join(relpath);
                if !path.exists() {
                    return Err(missing("blob_file"));
                }
                evidence_window(&path, total_len, hash, anchor, offset)?.ok_or_else(|| corrupted("disk"))?
            }
            BlobStorageKind::Inline => {
                let data: Option<Vec<u8>> = conn
                    .query_row_cached("SELECT inline_data FROM blob WHERE hash = ?1", params![hash], |r| r.get(0))
                    .optional()?
                    .flatten();
                let data = data.ok_or_else(|| missing("blob"))?;
                if data.len() != total_len || blake3::hash(&data).to_hex().as_str() != hash {
                    return Err(corrupted("inline"));
                }
                (data, 0)
            }
        };
        Ok(Self { bytes, base, total_len })
    }

    /// `length_field` is the name under which the tool reports the length of the blob.
    pub(super) fn check_offset(&self, offset: usize, length_field: &str) -> Result<(), StoreError> {
        if offset > 0 && offset >= self.total_len {
            return Err(StoreError::InvalidArgument(format!(
                "OUT_OF_BOUNDS: evidence_slice offset {offset} is out of bounds ({length_field}: {})",
                self.total_len
            )));
        }
        Ok(())
    }

    /// Cuts out the page this window was loaded for.
    pub(super) fn page(
        &self,
        anchor: EvidenceAnchor,
        offset: usize,
        limit: Option<usize>,
        quota_left: usize,
    ) -> Result<EvidencePage, StoreError> {
        let wanted = limit.unwrap_or(MAX_EVIDENCE_SLICE_BYTES);
        let capped = wanted.min(MAX_EVIDENCE_SLICE_BYTES);
        let allowed = capped.min(quota_left);
        let local_offset = match anchor {
            EvidenceAnchor::Head => offset - self.base,
            EvidenceAnchor::Tail => offset - (self.total_len - self.base - self.bytes.len()),
        };
        let (start, end, text) = cut_page(&self.bytes, anchor, local_offset, allowed);
        let (start, end) = (self.base + start, self.base + end);
        let next_offset = match anchor {
            EvidenceAnchor::Head => end,
            EvidenceAnchor::Tail => self.total_len - start,
        };
        let has_more = next_offset < self.total_len;
        // A quota smaller than the next character would return the same empty page forever.
        if start == end && has_more && 0 < allowed && allowed < capped {
            return Err(StoreError::InvalidArgument(
                "QUOTA_EXCEEDED: evidence_slice remaining read quota is smaller than the next UTF-8 character"
                    .to_owned(),
            ));
        }
        Ok(EvidencePage { start, end, text, next_offset, has_more, clipped: wanted > allowed })
    }
}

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
    if meta.len() < len as u64 {
        // A packed file has no pages, so it is read as a whole.
        let content = read_blob_file(path, len as u64).ok();
        let content = content.filter(|content| blake3::hash(content).to_hex().as_str() == hash);
        return Ok(content.map(|content| (content, 0)));
    }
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

/// Cuts at most `limit` bytes that start (head) or end (tail) `offset` bytes from that side. An end
/// inside a character moves to its border; bytes that are not UTF-8 are replaced in the text.
fn cut_page(bytes: &[u8], anchor: EvidenceAnchor, offset: usize, limit: usize) -> (usize, usize, String) {
    let is_inside = |at: usize| bytes.get(at).is_some_and(|byte| byte & 0xC0 == 0x80);
    let character_start = |mut at: usize| {
        let lowest = at.saturating_sub(3);
        while at > lowest && is_inside(at) {
            at -= 1;
        }
        at
    };
    let (start, end) = match anchor {
        EvidenceAnchor::Head => {
            let start = character_start(offset.min(bytes.len()));
            (start, start + utf8_safe_prefix_len(&bytes[start..], limit))
        }
        EvidenceAnchor::Tail => {
            let end = character_start(bytes.len().saturating_sub(offset));
            let mut start = end.saturating_sub(limit);
            let highest = end.min(start + 3);
            while start < highest && is_inside(start) {
                start += 1;
            }
            (start, end)
        }
    };
    (start, end, String::from_utf8_lossy(&bytes[start..end]).into_owned())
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
                let (s, e, t) = cut_page(&window, anchor, local, 8192);
                let (a, b, expected) = cut_page(text.as_bytes(), anchor, offset, 8192);
                assert_eq!((s + base, e + base, t), (a, b, expected));
            }
        }
        let packed = crate::blob_file::pack(text.as_bytes()).unwrap();
        fs::write(&path, &packed).unwrap();
        let whole = evidence_window(&path, text.len(), &hash, EvidenceAnchor::Tail, 100_000).unwrap();
        assert_eq!(whole, Some((text.clone().into_bytes(), 0)));
        for damaged in [&packed[..packed.len() / 2], &vec![b'x'; text.len()]] {
            fs::write(&path, damaged).unwrap();
            assert!(evidence_window(&path, text.len(), &hash, EvidenceAnchor::Head, 0).unwrap().is_none());
        }
    }

    #[test]
    fn a_page_ends_at_the_character_borders_of_the_standard_library() {
        let text = "a甲😀é乙b";
        for (offset, limit) in
            (0..=text.len()).flat_map(|offset| (0..=text.len() + 1).map(move |limit| (offset, limit)))
        {
            let start = text.floor_char_boundary(offset);
            let end = text.floor_char_boundary(start + limit);
            let head = cut_page(text.as_bytes(), EvidenceAnchor::Head, offset, limit);
            assert_eq!(head, (start, end, text[start..end].to_owned()), "head, offset {offset}, limit {limit}");

            let end = text.floor_char_boundary(text.len() - offset);
            let start = text.ceil_char_boundary(end.saturating_sub(limit));
            let tail = cut_page(text.as_bytes(), EvidenceAnchor::Tail, offset, limit);
            assert_eq!(tail, (start, end, text[start..end].to_owned()), "tail, offset {offset}, limit {limit}");
        }
    }
}
