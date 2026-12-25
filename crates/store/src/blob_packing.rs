//! Packs the blob files that earlier versions wrote as they were.
//!
//! The readers take both kinds of files, so this goes on file by file while the store is in use.

use std::fs;

use rusqlite::{Connection, OptionalExtension};

use crate::blob_file::{is_valid_disk_blob, pack, read_blob_file};
use crate::blobs::{write_tmp_file, StagedTmpFile};
use crate::{meta, Store, StoreError};

/// The key of the hash of the file that was looked at last.
const PLACE_KEY: &str = "blob_packing";

impl Store {
    /// Goes on with the packing until about `budget` bytes are read. Returns whether there may be more files.
    pub fn pack_old_blob_files(&self, budget: u64) -> Result<bool, StoreError> {
        let start = self.read_with(|conn| meta::get::<String>(conn, PLACE_KEY))?.unwrap_or_default();
        let (mut place, mut read, mut more) = (start.clone(), 0, true);
        while more && read < budget {
            match self.read_with(|conn| next_file(conn, &place))? {
                Some((hash, len)) => {
                    read += self.pack_blob_file(&hash, len)?;
                    place = hash;
                }
                None => more = false,
            }
        }
        if place != start {
            self.write_with(move |tx, _| meta::set(tx, PLACE_KEY, &place))?;
        }
        Ok(more)
    }

    /// Returns how many bytes were read. A file that is missing, damaged, packed already or in use stays as it is.
    fn pack_blob_file(&self, hash: &str, len: u64) -> Result<u64, StoreError> {
        let blobs_dir = self.root_dir().join("blobs");
        let path = blobs_dir.join(hash);
        if !fs::metadata(&path).is_ok_and(|file| file.len() == len) {
            return Ok(0);
        }
        let Ok(content) = read_blob_file(&path, len) else { return Ok(0) };
        let Some(packed) = pack(&content) else { return Ok(len) };
        let tmp_path = write_tmp_file(&blobs_dir, hash, &packed)?;
        let mut tmp = StagedTmpFile::new(tmp_path.clone());
        // This replaces the only copy, so what arrived on the disk is unpacked again first. It also finds a damaged file.
        if !is_valid_disk_blob(&tmp_path, content.len(), hash) {
            return Ok(len);
        }
        let hash = hash.to_owned();
        self.write_with(move |tx, _| {
            // The file of a deleted row is removed in a transaction of its own. A file that came back after it would stay.
            let mut find =
                tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM blob WHERE hash = ?1 AND storage = 'file')")?;
            let in_use: bool = find.query_row([&hash], |row| row.get(0))?;
            if in_use && fs::rename(&tmp_path, &path).is_ok() {
                tmp.disarm();
            }
            Ok(())
        })?;
        Ok(len)
    }
}

/// The next file in the order of the hashes, with the length of its content. Pictures are left out: they are packed by
/// their own format, and they are most of the bytes.
fn next_file(conn: &Connection, after: &str) -> Result<Option<(String, u64)>, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT hash, byte_len FROM blob
         WHERE hash > ?1 AND storage = 'file' AND relpath = 'blobs/' || hash AND media_type NOT LIKE 'image/%'
         ORDER BY hash LIMIT 1",
    )?;
    Ok(query.query_row([after], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u64))).optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;

    #[test]
    fn a_file_whose_row_was_deleted_meanwhile_does_not_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let text = "the same words again and again; ".repeat(4_000);
        let blob = store.put_blob(text.as_bytes(), "text/plain").unwrap();
        let file = dir.path().join("blobs").join(&blob.blake3);
        fs::write(&file, &text).unwrap();
        let hash = blob.blake3.clone();
        store.write_with(move |tx, _| Ok(tx.execute("DELETE FROM blob WHERE hash = ?1", [hash])?)).unwrap();

        assert_eq!(store.pack_blob_file(&blob.blake3, blob.bytes).unwrap(), blob.bytes);
        assert!(fs::read(&file).unwrap() == text.as_bytes(), "the file is left to whoever deleted the row");
        assert_eq!(fs::read_dir(dir.path().join("blobs")).unwrap().count(), 1, "no temporary file stays");
    }
}
