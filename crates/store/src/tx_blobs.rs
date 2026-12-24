//! Blobs written inside a write transaction, next to the rows that name them.

use std::path::{Path, PathBuf};

use harness_types::{clock, BlobRef};
use rusqlite::Transaction;

use crate::blobs::{get_blob_with_conn, put_blob_with_ref_in_tx_with_budget, INLINE_BLOB_THRESHOLD};
use crate::disk_space::DiskSpaceBudget;
use crate::{Store, StoreError};

/// Stores blobs for one write transaction. Files it creates are removed again if the transaction fails.
pub struct TxBlobs<'a> {
    root_dir: &'a Path,
    budget: DiskSpaceBudget,
    created_files: &'a mut Vec<PathBuf>,
    now_ms: i64,
}

impl TxBlobs<'_> {
    /// Stores a record of the session itself: a message, a context, a chapter.
    ///
    /// The reserve of free disk space does not apply here. It turns away new tool output early, so that a
    /// finished turn can still be written.
    pub fn put(&mut self, tx: &Transaction<'_>, bytes: &[u8], media_type: &str) -> Result<BlobRef, StoreError> {
        let budget = DiskSpaceBudget { fail_closed_free_bytes: 0, ..self.budget };
        self.write(tx, bytes, BlobRef::from_bytes(bytes, media_type), budget)
    }

    /// Stores the content of a file that is about to be changed. This copy may become the only one, so it is
    /// read back instead of trusted, and it respects the reserve.
    pub fn put_snapshot(&mut self, tx: &Transaction<'_>, bytes: &[u8]) -> Result<BlobRef, StoreError> {
        let snapshot = BlobRef::from_bytes(bytes, "application/octet-stream");
        // A valid copy is good enough even below the reserve.
        if let Ok(Some(stored)) = get_blob_with_conn(tx, self.root_dir, &snapshot.blake3) {
            if stored == bytes {
                return Ok(snapshot);
            }
            if bytes.len() <= INLINE_BLOB_THRESHOLD {
                // The normal writer trusts existing inline blobs; repair a damaged one.
                tx.execute(
                    "UPDATE blob SET storage='inline', inline_data=?1, relpath=NULL
                     WHERE hash=?2 AND storage='inline'",
                    (bytes, &snapshot.blake3),
                )?;
            }
        }
        self.write(tx, bytes, snapshot, self.budget)
    }

    fn write(
        &mut self,
        tx: &Transaction<'_>,
        bytes: &[u8],
        blob: BlobRef,
        budget: DiskSpaceBudget,
    ) -> Result<BlobRef, StoreError> {
        put_blob_with_ref_in_tx_with_budget(tx, self.root_dir, bytes, blob, self.now_ms, budget, self.created_files)
    }
}

impl Store {
    /// Like [`Store::write_with`], with a blob writer that belongs to the transaction.
    #[track_caller]
    pub fn write_with_blobs<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &mut TxBlobs<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.write_with_config(move |tx, config, created_files| {
            let mut blobs = TxBlobs {
                root_dir: &config.root_dir,
                budget: config.disk_budget(),
                created_files,
                now_ms: clock::now_ms(),
            };
            f(tx, &mut blobs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;

    fn large(fill: u8) -> Vec<u8> {
        vec![fill; INLINE_BLOB_THRESHOLD + 1]
    }

    fn blob_file(root: &Path, blob: &BlobRef) -> PathBuf {
        root.join("blobs").join(&blob.blake3)
    }

    #[test]
    fn a_failed_transaction_leaves_no_blob_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let blob = BlobRef::from_bytes(&large(1), "text/plain");
        let file = blob_file(dir.path(), &blob);

        let seen = file.clone();
        let result: Result<(), _> = store.write_with_blobs(move |tx, blobs| {
            blobs.put(tx, &large(1), "text/plain")?;
            assert!(seen.exists());
            Err(StoreError::InvalidArgument("the next step failed".into()))
        });

        assert!(result.is_err());
        assert!(!file.exists());
        assert!(store.get_blob_meta(&blob.blake3).unwrap().is_none());
    }

    #[test]
    fn a_damaged_blob_file_is_replaced_and_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let blob = store.write_with_blobs(|tx, blobs| blobs.put(tx, &large(2), "text/plain")).unwrap();
        std::fs::write(blob_file(dir.path(), &blob), b"cut off").unwrap();

        store.write_with_blobs(|tx, blobs| blobs.put(tx, &large(2), "text/plain")).unwrap();

        assert_eq!(store.get_blob(&blob.blake3).unwrap(), Some(large(2)));
    }

    #[test]
    fn only_session_records_may_use_the_free_space_reserve() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path());
        config.fail_closed_free_bytes = u64::MAX;
        let store = Store::open(config).unwrap();

        let refused = store.write_with_blobs(|tx, blobs| blobs.put_snapshot(tx, &large(3))).unwrap_err();
        assert!(matches!(refused, StoreError::StorageFull { .. }), "{refused}");

        let blob = store.write_with_blobs(|tx, blobs| blobs.put(tx, &large(3), "text/plain")).unwrap();
        assert_eq!(store.get_blob(&blob.blake3).unwrap(), Some(large(3)));
        store.write_with_blobs(|tx, blobs| blobs.put_snapshot(tx, &large(3))).expect("a valid copy exists already");
    }
}
