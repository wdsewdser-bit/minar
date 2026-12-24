//! The writer thread: it takes write commands from a queue and runs each in a transaction of its own.
//! Streamed parts share a transaction. After a panic the thread is replaced.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::StoreConfig;
use crate::StoreError;

type WriteTxOp = Box<dyn FnOnce(&Transaction<'_>, &StoreConfig, &mut Vec<PathBuf>) -> Result<(), StoreError> + Send>;

// Stream callbacks contain only SQL and an acknowledgement. They must not
// re-enter the store. Retrying individually isolates a malformed part from
// unrelated sessions when the shared transaction rolls back.
pub(super) struct StreamWrite {
    pub(crate) op: Box<dyn Fn(&Transaction<'_>) -> Result<(), StoreError> + Send>,
    pub(crate) done: Option<Box<dyn FnOnce(Result<(), StoreError>) + Send>>,
    pub(crate) pending: Arc<AtomicU64>,
    pub(crate) queued: Instant,
}

impl StreamWrite {
    pub(crate) fn finish(&mut self, result: Result<(), StoreError>) {
        if let Some(done) = self.done.take() {
            done(result);
        }
    }
}

impl Drop for StreamWrite {
    fn drop(&mut self) {
        self.finish(Err(StoreError::ChannelClosed));
        self.pending.fetch_sub(1, Ordering::Release);
    }
}

pub(super) enum StoreCommand {
    Stream(StreamWrite),
    Barrier(SyncSender<()>),
    WriteTx { op: WriteTxOp, ack: SyncSender<Result<(), StoreError>> },
    Flush { ack: SyncSender<Result<(), StoreError>> },
    Shutdown { ack: SyncSender<Result<(), StoreError>> },
}

struct CreatedBlobsGuard(Vec<PathBuf>);

impl CreatedBlobsGuard {
    pub(crate) fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for CreatedBlobsGuard {
    fn drop(&mut self) {
        for path in self.0.drain(..) {
            let _ = fs::remove_file(path);
        }
    }
}

fn run_write_tx(conn: &mut Connection, config: &StoreConfig, op: WriteTxOp) -> Result<(), StoreError> {
    let mut guard = CreatedBlobsGuard(Vec::new());
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    op(&tx, config, &mut guard.0)?;
    tx.commit()?;
    guard.disarm();
    Ok(())
}

pub(super) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_owned())
}

const STREAM_WINDOW: Duration = Duration::from_millis(16);
const STREAM_BATCH: usize = 32;

fn commit_parts(conn: &mut Connection, parts: &[StreamWrite]) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for part in parts {
        (part.op)(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

// The supervisor owns the receiver. Unwinding drops the failed command's ack,
// transaction and connection, but never the queue or the checkpoint worker.
pub(super) fn writer_loop(
    mut conn: Connection,
    rx: &mut Receiver<StoreCommand>,
    deferred: &mut Option<StoreCommand>,
    config: &StoreConfig,
    committed: &AtomicU64,
    wake: &SyncSender<()>,
) -> (Connection, Option<SyncSender<Result<(), StoreError>>>) {
    let on_commit = || {
        committed.fetch_add(1, Ordering::Release);
        let _ = wake.try_send(());
    };
    while let Some(cmd) = deferred.take().or_else(|| rx.recv().ok()) {
        match cmd {
            StoreCommand::Stream(first) => {
                let deadline = first.queued + STREAM_WINDOW;
                let mut parts = vec![first];
                while parts.len() < STREAM_BATCH {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(StoreCommand::Stream(part)) => parts.push(part),
                        Ok(other) => {
                            // Do not cross a tool, terminal, flush or shutdown. Keep the
                            // lookahead in the supervisor even if this batch panics.
                            *deferred = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                match commit_parts(&mut conn, &parts) {
                    Ok(()) => {
                        on_commit();
                        for part in &mut parts {
                            part.finish(Ok(()));
                        }
                    }
                    Err(error) if parts.len() == 1 => parts[0].finish(Err(error)),
                    Err(_) => {
                        for part in &mut parts {
                            let result = commit_parts(&mut conn, std::slice::from_ref(part));
                            if result.is_ok() {
                                on_commit();
                            }
                            part.finish(result);
                        }
                    }
                }
            }
            StoreCommand::Barrier(ack) => {
                let _ = ack.send(());
            }
            StoreCommand::WriteTx { op, ack } => {
                let result = run_write_tx(&mut conn, config, op);
                if result.is_ok() {
                    on_commit();
                }
                let _ = ack.send(result);
            }
            StoreCommand::Flush { ack } => {
                let result = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                let _ = ack.send(result.map_err(StoreError::from));
            }
            // shutdown takes the sole sender out of its mutex before sending;
            // all admitted commands are already ahead of this one in the FIFO.
            StoreCommand::Shutdown { ack } => return (conn, Some(ack)),
        }
    }
    (conn, None)
}

const REOPEN_DELAY_INITIAL: Duration = Duration::from_millis(100);
const REOPEN_DELAY_MAX: Duration = Duration::from_secs(5);

/// Reopen the database after the writer panicked, however long that takes. Meanwhile queued writes fail at once, so
/// nobody waits for a disk that may not come back. Returns the shutdown request (or none) that ended the wait.
pub(super) fn reopen_writer(
    rx: &Receiver<StoreCommand>,
    deferred: &mut Option<StoreCommand>,
    mut open: impl FnMut() -> Result<Connection, StoreError>,
) -> Result<Connection, Option<SyncSender<Result<(), StoreError>>>> {
    let mut delay = REOPEN_DELAY_INITIAL;
    loop {
        match open() {
            Ok(conn) => return Ok(conn),
            Err(error) => {
                eprintln!("store writer cannot reopen the database, next try in {} ms: {error}", delay.as_millis())
            }
        }
        let retry_at = Instant::now() + delay;
        while let Some(left) = retry_at.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
            match deferred.take().map_or_else(|| rx.recv_timeout(left), Ok) {
                Ok(StoreCommand::Shutdown { ack }) => return Err(Some(ack)),
                Ok(rejected) => drop(rejected),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err(None),
            }
        }
        delay = (delay * 2).min(REOPEN_DELAY_MAX);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::sync_channel;
    use std::thread;

    use super::*;
    use crate::writer::Store;

    #[test]
    fn stream_writes_share_a_transaction_and_flush_before_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let (go, gate) = sync_channel(1);
        let (ready, wait) = sync_channel(1);
        let writer = store.clone();
        let init = thread::spawn(move || {
            writer.write_with(move |tx, _| {
                tx.execute_batch("CREATE TABLE parts(n INTEGER PRIMARY KEY)")?;
                ready.send(()).unwrap();
                gate.recv().unwrap();
                Ok(())
            })
        });
        wait.recv().unwrap();
        let (sent, received) = sync_channel(10);
        let enqueue = |n: i64| {
            let ack = sent.clone();
            store
                .enqueue_stream_write(
                    move |tx| {
                        tx.execute("INSERT INTO parts VALUES(?1)", [n])?;
                        Ok(())
                    },
                    move |result| ack.send(result.is_ok()).unwrap(),
                )
                .unwrap();
        };
        for n in 0..8 {
            enqueue(n);
        }
        go.send(()).unwrap();
        init.join().unwrap().unwrap();
        store.flush_stream_parts().unwrap();
        assert_eq!(store.write_generation(), 2);
        for _ in 0..8 {
            assert!(received.recv().unwrap());
        }
        enqueue(7);
        enqueue(8);
        let count = store
            .write_with(|tx, _| Ok(tx.query_row("SELECT count(*) FROM parts", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(count, 9);
        assert!(!received.recv().unwrap());
        assert!(received.recv().unwrap());
    }

    #[test]
    fn isolated_stream_write_is_committed_without_a_followup_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let (done, wait) = sync_channel(1);
        store
            .enqueue_stream_write(
                |tx| {
                    tx.execute_batch("CREATE TABLE stream_probe(n INTEGER); INSERT INTO stream_probe VALUES (17)")?;
                    Ok(())
                },
                move |result| {
                    let _ = done.send(result);
                },
            )
            .unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        let n =
            store.read_with(|db| Ok(db.query_row("SELECT n FROM stream_probe", [], |r| r.get::<_, i64>(0))?)).unwrap();
        assert_eq!(n, 17);
    }

    #[test]
    fn writer_panic_rolls_back_and_existing_clone_uses_new_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let other = store.clone();
        let original = store.write_with(|_, _| Ok(thread::current().id())).unwrap();
        let result: Result<(), _> = store.write_with(|tx, _| {
            tx.execute_batch("CREATE TABLE panic_probe(value INTEGER)")?;
            panic!("writer probe");
        });
        assert!(matches!(result, Err(StoreError::ChannelClosed)));
        let replacement = other
            .write_with(|tx, _| {
                tx.execute_batch("CREATE TABLE panic_probe(value INTEGER); INSERT INTO panic_probe VALUES(7)")?;
                assert_eq!(tx.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?, 1);
                Ok(thread::current().id())
            })
            .unwrap();
        assert_ne!(original, replacement);
        assert_eq!(
            store.read_with(|c| Ok(c.query_row("SELECT value FROM panic_probe", [], |r| r.get::<_, i64>(0))?)).unwrap(),
            7
        );
        store.shutdown().unwrap();
        Store::open_hot(StoreConfig::new(dir.path())).unwrap().shutdown().unwrap();
    }

    #[test]
    fn a_rejected_stream_write_does_not_break_the_pending_counter() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        // A sender whose receiver is gone: what callers hold once the writer thread has ended.
        *store.inner.tx.lock().unwrap() = Some(sync_channel(1).0);
        assert!(store.enqueue_stream_write(|_| Ok(()), |_| {}).is_err());
        assert_eq!(store.inner.pending_parts.load(Ordering::Acquire), 0);
        store.flush_stream_parts().expect("nothing is pending, so reads need no writer");
    }

    #[test]
    fn queued_writes_fail_while_a_panicked_writer_cannot_reopen_the_database() {
        let (commands, rx) = sync_channel(1);
        let (ack, acked) = sync_channel(1);
        commands.send(StoreCommand::Flush { ack }).unwrap();
        let mut failures = 2;
        let reopened = reopen_writer(&rx, &mut None, || {
            if failures > 0 {
                failures -= 1;
                return Err(StoreError::ChannelClosed);
            }
            Ok(Connection::open_in_memory()?)
        });
        assert!(reopened.is_ok(), "the writer must come back once the database can be opened");
        assert!(acked.recv().is_err(), "a queued write must get an error, not wait");
    }

    #[test]
    fn shutdown_ends_the_wait_for_an_unavailable_database() {
        let (commands, rx) = sync_channel(1);
        let (ack, acked) = sync_channel(1);
        commands.send(StoreCommand::Shutdown { ack }).unwrap();
        let ended = reopen_writer(&rx, &mut None, || Err(StoreError::ChannelClosed));
        ended.unwrap_err().expect("the shutdown request is handed back").send(Ok(())).unwrap();
        assert!(acked.recv().unwrap().is_ok());
    }
}
