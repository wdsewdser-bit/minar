//! The store: one writer thread and a pool of read-only connections over one SQLite database.

use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fs, thread};

use harness_types::text::panic_message;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, Transaction};
use serde::{Deserialize, Serialize};

use self::checkpoint::{checkpoint_at_shutdown, run_periodic_checkpoint, WAL_LIMITS, WRITER_CHECKPOINT_PAGES};
use self::queue::{reopen_writer, writer_loop, StoreCommand, StreamWrite};
use self::read_pool::ReadPool;
use self::slow_log::{report_slow, slow_write_line};
use crate::blobs::cleanup_stale_tmp_files;
use crate::cached_sql::STATEMENT_CACHE;
use crate::disk_space::{volume_space, DiskSpaceBudget};
use crate::migrate::apply_migrations;
use crate::StoreError;

mod checkpoint;
mod queue;
mod read_pool;
mod slow_log;

#[cfg(feature = "test-support")]
pub mod test_support;

const DEFAULT_QUEUE_CAPACITY: usize = 256;
// Auth checks, handshakes, replay pages and RPC reads all borrow from this pool.
pub const READ_POOL_SIZE: usize = 8;
pub use crate::disk_space::{
    DEFAULT_FAIL_CLOSED_FREE_BYTES as FAIL_CLOSED_FREE_BYTES_DEFAULT,
    DEFAULT_WARN_FREE_BYTES as WARN_FREE_BYTES_DEFAULT,
};

#[derive(Clone, Debug)]
pub struct StoreConfig {
    pub root_dir: PathBuf,
    pub queue_capacity: usize,
    pub warn_free_bytes: u64,
    pub fail_closed_free_bytes: u64,
    pub simulated_free_bytes: Option<u64>,
}

impl StoreConfig {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            warn_free_bytes: WARN_FREE_BYTES_DEFAULT,
            fail_closed_free_bytes: FAIL_CLOSED_FREE_BYTES_DEFAULT,
            simulated_free_bytes: None,
        }
    }

    pub(crate) fn disk_budget(&self) -> DiskSpaceBudget {
        DiskSpaceBudget {
            fail_closed_free_bytes: self.fail_closed_free_bytes,
            simulated_free_bytes: self.simulated_free_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpaceStatus {
    pub available_bytes: u64,
    pub warning_below_threshold: bool,
    pub fail_closed: bool,
}

fn open_writer(path: &Path, create: bool, checkpoint_pages: u32) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | if create { OpenFlags::SQLITE_OPEN_CREATE } else { OpenFlags::empty() },
    )?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -64000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.pragma_update(None, "wal_autocheckpoint", checkpoint_pages)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    // The only triggers in the schema copy each message into message_search, which nothing reads.
    // They find the row by a column FTS5 does not index, so every message write scanned the text of
    // the whole history. Temporary triggers, such as the event envelope check, still fire.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    Ok(conn)
}

struct StoreInner {
    pub(crate) committed: Arc<AtomicU64>,
    pub(crate) pending_parts: Arc<AtomicU64>,
    pub(crate) writes_enabled: Arc<AtomicBool>,
    pub(crate) config: StoreConfig,
    pub(crate) tx: Mutex<Option<SyncSender<StoreCommand>>>,
    pub(crate) writer_handle: Mutex<Option<JoinHandle<Result<(), StoreError>>>>,
    pub(crate) shutdown_lock: Mutex<()>,
    pub(crate) read_pool: ReadPool,
    pub(crate) offline_missing_blobs: AtomicU64,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        // Close read-only pool connections before the writer closes so SQLite can
        // checkpoint and unlink WAL/SHM sidecars when the last writer exits.
        self.read_pool.close();
        let sender = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            if tx.send(StoreCommand::Shutdown { ack: ack_tx }).is_ok() {
                let _ = ack_rx.recv();
            }
        }
        if let Some(handle) = self.writer_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl Store {
    /// Explicit maintenance only. VACUUM holds the SQLite write lock and may
    /// need twice the size of the database in free space. Never create a DB.
    pub fn vacuum_database(root: &Path) -> Result<(), StoreError> {
        let conn = open_writer(&root.join("database.sqlite"), false, WRITER_CHECKPOINT_PAGES)?;
        conn.execute_batch("VACUUM;")?;
        Ok(())
    }

    pub fn open(config: StoreConfig) -> Result<Self, StoreError> {
        Self::open_mode(config, false)
    }

    /// The previous writer has exited. Do not migrate, create directories,
    /// delete temp files, or clean old messages while the new brain waits for GO.
    pub fn open_hot(config: StoreConfig) -> Result<Self, StoreError> {
        crate::migrate::check_hot_schema(&config.root_dir.join("database.sqlite"))?;
        Self::open_mode(config, true)
    }

    fn open_mode(config: StoreConfig, hot: bool) -> Result<Self, StoreError> {
        if config.queue_capacity == 0 {
            return Err(StoreError::InvalidArgument("queue_capacity must be > 0".to_owned()));
        }

        if !hot {
            fs::create_dir_all(&config.root_dir)?;
            let blobs_dir = config.root_dir.join("blobs");
            fs::create_dir_all(&blobs_dir)?;
            fs::create_dir_all(config.root_dir.join("exports"))?;
            cleanup_stale_tmp_files(&blobs_dir);
        }

        let db_path = config.root_dir.join("database.sqlite");
        let wal_path = config.root_dir.join("database.sqlite-wal");
        let mut write_conn = open_writer(&db_path, !hot, WRITER_CHECKPOINT_PAGES)?;
        if !hot {
            write_conn.execute_batch("PRAGMA journal_mode = WAL;")?;
            if let Err(e) = crate::update_copy::copy_before_update(&write_conn, &config.root_dir) {
                // The update itself needs little room and is undone as a whole when it fails.
                eprintln!("Warning: there is no copy of the database from before this update: {e}");
            }
            apply_migrations(&mut write_conn)?;
            crate::message_cleanup::cleanup_duplicate_user_messages(&mut write_conn, &config.root_dir)?;
        }

        crate::event_contract::install(&write_conn)?;
        let read_pool = ReadPool::open(&db_path, READ_POOL_SIZE)?;
        let (tx, mut rx) = sync_channel::<StoreCommand>(config.queue_capacity);
        let config_for_thread = config.clone();
        let (checkpoint_tx, checkpoint_rx) = sync_channel(1);
        let committed = Arc::new(AtomicU64::new(0));
        let checkpoint_committed = committed.clone();
        let generation = committed.clone();
        let checkpoint_handle =
            thread::Builder::new().name("harness-store-checkpoint".to_owned()).spawn(move || {
                // Do not create a database here, or wait for locks held by a writer or reader.
                let Ok(conn) = Connection::open_with_flags(
                    &db_path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) else {
                    return;
                };
                let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
                if conn.busy_timeout(Duration::ZERO).is_ok() {
                    run_periodic_checkpoint(conn, &wal_path, checkpoint_rx, &checkpoint_committed, WAL_LIMITS);
                }
            })?;

        let writes_enabled = Arc::new(AtomicBool::new(!hot));
        let write_permission = writes_enabled.clone();
        let handle = thread::Builder::new().name("harness-store-supervisor".to_owned()).spawn(
            move || -> Result<(), StoreError> {
                let mut conn = write_conn;
                let mut deferred = None;
                let (conn, shutdown) = loop {
                    let outcome = thread::scope(|scope| {
                        thread::Builder::new()
                            .name("harness-store-writer".to_owned())
                            .spawn_scoped(scope, || {
                                writer_loop(
                                    conn,
                                    &mut rx,
                                    &mut deferred,
                                    &config_for_thread,
                                    &committed,
                                    &checkpoint_tx,
                                )
                            })
                            .map(|worker| worker.join())
                    })?;
                    match outcome {
                        Ok((conn, ack)) => break (Some(conn), ack),
                        Err(payload) => {
                            let message = panic_message(payload);
                            eprintln!("store writer panicked; restarting: {message}");
                            let db = config_for_thread.root_dir.join("database.sqlite");
                            let reopened = reopen_writer(&rx, &mut deferred, || {
                                let conn = open_writer(&db, false, WRITER_CHECKPOINT_PAGES)?;
                                crate::event_contract::install(&conn)?;
                                Ok(conn)
                            });
                            conn = match reopened {
                                Ok(conn) => conn,
                                Err(ack) => break (None, ack),
                            };
                        }
                    }
                };
                drop(checkpoint_tx);
                let _ = checkpoint_handle.join();
                if let Some(ack) = shutdown {
                    let result = match &conn {
                        Some(conn) if write_permission.load(Ordering::Acquire) => checkpoint_at_shutdown(conn),
                        Some(_) => Ok(()),
                        None => Err(StoreError::ChannelClosed),
                    };
                    let _ = ack.send(result);
                }
                Ok(())
            },
        )?;

        Ok(Self {
            inner: Arc::new(StoreInner {
                committed: generation,
                pending_parts: Arc::default(),
                writes_enabled,
                config,
                tx: Mutex::new(Some(tx)),
                writer_handle: Mutex::new(Some(handle)),
                shutdown_lock: Mutex::new(()),
                read_pool,
                offline_missing_blobs: AtomicU64::new(0),
            }),
        })
    }

    /// Offline replay only: an immutable, checkpointed database copy, with its optional
    /// blob directory beside it. Never start a writer, migrate, or create WAL sidecars.
    pub fn open_offline_snapshot(db: &Path) -> Result<Self, StoreError> {
        let db = if db.is_absolute() { db.to_owned() } else { std::env::current_dir()?.join(db) };
        let invalid = || StoreError::InvalidArgument("offline replay requires a checkpointed DB copy".into());
        if !db.is_file() {
            return Err(invalid());
        }
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        match fs::metadata(PathBuf::from(wal)) {
            Ok(m) if m.len() != 0 => return Err(invalid()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let path = db.to_str().ok_or_else(invalid)?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        #[cfg(windows)]
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        let mut uri = String::from("file:");
        #[cfg(windows)]
        if path.as_bytes().get(1) == Some(&b':') {
            uri.push_str("///");
        }
        for byte in path.as_bytes() {
            if byte.is_ascii_alphanumeric() || b"/:-._~".contains(byte) {
                uri.push(char::from(*byte));
            } else {
                use std::fmt::Write;
                let _ = write!(uri, "%{byte:02X}");
            }
        }
        uri.push_str("?immutable=1");
        let root = db.parent().ok_or_else(invalid)?.to_path_buf();
        Ok(Self {
            inner: Arc::new(StoreInner {
                committed: Arc::default(),
                pending_parts: Arc::default(),
                writes_enabled: Arc::new(AtomicBool::new(false)),
                config: StoreConfig::new(root),
                tx: Mutex::new(None),
                writer_handle: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                read_pool: ReadPool::open_with_flags(Path::new(&uri), 1, true)?,
                offline_missing_blobs: AtomicU64::new(0),
            }),
        })
    }

    pub fn root_dir(&self) -> &Path {
        &self.inner.config.root_dir
    }

    /// Called only on the keeper's irreversible GO (after port/MCP readiness).
    pub fn activate_hot_writer(&self) {
        self.inner.writes_enabled.store(true, Ordering::Release);
    }

    pub fn read_pool_size(&self) -> usize {
        READ_POOL_SIZE
    }

    pub(crate) fn ensure_writable(&self) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            return Err(StoreError::ChannelClosed);
        }
        Ok(())
    }

    fn sender(&self) -> Result<SyncSender<StoreCommand>, StoreError> {
        self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or(StoreError::ChannelClosed)
    }

    /// A store opened from a supplied database file: nothing may write to it or leave its directory.
    pub(crate) fn is_offline(&self) -> bool {
        self.inner.read_pool.quiet
    }

    pub(crate) fn count_missing_offline_blob(&self) {
        self.inner.offline_missing_blobs.fetch_add(1, Ordering::Relaxed);
    }

    pub fn offline_missing_blobs(&self) -> u64 {
        self.inner.offline_missing_blobs.load(Ordering::Relaxed)
    }

    pub(crate) fn disk_budget(&self) -> DiskSpaceBudget {
        self.inner.config.disk_budget()
    }

    pub fn disk_space_status(&self) -> Result<DiskSpaceStatus, StoreError> {
        let available_bytes = match self.inner.config.simulated_free_bytes {
            Some(v) => v,
            None => volume_space(&self.inner.config.root_dir)?.available,
        };
        Ok(DiskSpaceStatus {
            available_bytes,
            warning_below_threshold: available_bytes < self.inner.config.warn_free_bytes,
            fail_closed: available_bytes < self.inner.config.fail_closed_free_bytes,
        })
    }

    #[track_caller]
    pub fn read_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        self.inner.read_pool.with_conn(Location::caller(), f)
    }

    #[track_caller]
    pub fn write_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &Path) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.write_with_config(move |tx, cfg, _created| f(tx, &cfg.root_dir))
    }

    #[track_caller]
    pub(crate) fn write_with_config<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &StoreConfig, &mut Vec<PathBuf>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let at = Location::caller();
        let asked = Instant::now();
        let slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let slot_writer = Arc::clone(&slot);
        let (ack_tx, ack_rx) = sync_channel(1);

        let sender = self.sender()?;
        sender
            .send(StoreCommand::WriteTx {
                op: Box::new(move |tx, cfg, created| {
                    let val = f(tx, cfg, created)?;
                    *slot_writer.lock().expect("slot mutex poisoned") = Some(val);
                    Ok(())
                }),
                ack: ack_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;

        let acked = ack_rx.recv().map_err(|_| StoreError::ChannelClosed);
        if let Some(line) = slow_write_line(asked.elapsed(), at) {
            report_slow(line);
        }
        acked??;
        let out = slot.lock().expect("slot mutex poisoned").take().ok_or(StoreError::ChannelClosed)?;
        Ok(out)
    }

    /// Process-local invalidation token, including writes outside the dispatcher.
    pub fn write_generation(&self) -> u64 {
        self.inner.committed.load(Ordering::Acquire)
    }

    /// Enqueue a replayable SQL-only stream operation, not an arbitrary side
    /// effect. The completion runs on the writer and must not block or re-enter.
    pub fn enqueue_stream_write(
        &self,
        op: impl Fn(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
        done: impl FnOnce(Result<(), StoreError>) + Send + 'static,
    ) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let sender = self.sender()?;
        let pending = Arc::clone(&self.inner.pending_parts);
        pending.fetch_add(1, Ordering::Release);
        if sender
            .send(StoreCommand::Stream(StreamWrite {
                op: Box::new(op),
                done: Some(Box::new(done)),
                pending: Arc::clone(&pending),
                queued: Instant::now(),
            }))
            .is_err()
        {
            // Dropping the rejected write has already reported the failure and lowered the counter.
            return Err(StoreError::ChannelClosed);
        }
        Ok(())
    }

    /// Fence queued parts without checkpointing the WAL. Ordinary writes
    /// already act as a fence by virtue of their position in the same FIFO.
    pub fn flush_stream_parts(&self) -> Result<(), StoreError> {
        if self.inner.pending_parts.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let (ack, done) = sync_channel(1);
        let sender = self.sender()?;
        sender.send(StoreCommand::Barrier(ack)).map_err(|_| StoreError::ChannelClosed)?;
        done.recv().map_err(|_| StoreError::ChannelClosed)
    }

    pub fn flush(&self) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let (ack_tx, ack_rx) = sync_channel(1);
        let sender = self.sender()?;
        sender.send(StoreCommand::Flush { ack: ack_tx }).map_err(|_| StoreError::ChannelClosed)?;
        ack_rx.recv().map_err(|_| StoreError::ChannelClosed)?
    }

    pub fn shutdown(&self) -> Result<(), StoreError> {
        let _shutdown_guard = self.inner.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Release read-only pool connections (which map SHM under mmap_size) before
        // checkpointing and closing the writer so SQLite unlinks -wal/-shm cleanly.
        self.inner.read_pool.close();
        let sender = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let checkpoint_res = if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            if tx.send(StoreCommand::Shutdown { ack: ack_tx }).is_err() {
                Err(StoreError::ChannelClosed)
            } else {
                match ack_rx.recv() {
                    Ok(res) => res,
                    Err(_) => Err(StoreError::ChannelClosed),
                }
            }
        } else {
            Ok(())
        };

        if let Some(handle) = self.inner.writer_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.join().map_err(|payload| StoreError::WriterPanicked(panic_message(payload)))??;
        }

        checkpoint_res
    }
}

#[cfg(test)]
mod slow_log_tests {
    use super::*;

    #[test]
    fn manual_vacuum_only_operates_on_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Store::vacuum_database(dir.path()).is_err());
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        store.write_with(|tx, _| {
            tx.execute_batch("CREATE TABLE vacuum_probe(value BLOB); INSERT INTO vacuum_probe VALUES(zeroblob(200000)); DELETE FROM vacuum_probe")?;
            Ok(())
        }).unwrap();
        let free =
            || store.read_with(|db| Ok(db.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))?)).unwrap();
        assert!(free() > 0);
        Store::vacuum_database(dir.path()).unwrap();
        assert_eq!(free(), 0);
    }
}
