//! Keeps the write-ahead log small: pages are copied back in the background and the log is cut when writers pause.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::StoreError;

/// When the write-ahead log is copied back into the database file.
#[derive(Clone, Copy)]
pub(super) struct WalLimits {
    /// Commits between two looks at the size of the log.
    check_every: u64,
    /// From this size on, a quiet period copies the log back and cuts the file.
    truncate_bytes: u64,
    /// From this size on, the log is copied back while commits keep coming: constant streaming has no quiet period.
    busy_bytes: u64,
}

pub(super) const WAL_LIMITS: WalLimits =
    WalLimits { check_every: 256, truncate_bytes: 2 * 1024 * 1024, busy_bytes: 64 * 1024 * 1024 };
/// Last resort when the background copy never catches up: from this many pages on (128 MiB with SQLite's default
/// page size) the writer copies the rest back itself, so the next commit starts again at the head of the file.
pub(super) const WRITER_CHECKPOINT_PAGES: u32 = 32 * 1024;
const CHECKPOINT_IDLE: Duration = Duration::from_millis(250);
const CHECKPOINT_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const CHECKPOINT_BACKOFF_MAX: Duration = Duration::from_secs(30);

fn next_checkpoint_backoff(current: Option<Duration>) -> Duration {
    match current {
        None => CHECKPOINT_BACKOFF_INITIAL,
        Some(prev) => prev.saturating_mul(2).min(CHECKPOINT_BACKOFF_MAX),
    }
}

fn checkpoint_wait_duration(now: Instant, next_retry_at: Option<Instant>) -> Duration {
    match next_retry_at {
        Some(deadline) => deadline.saturating_duration_since(now).max(CHECKPOINT_IDLE),
        None => CHECKPOINT_IDLE,
    }
}

pub(super) fn checkpoint_truncate(conn: &Connection) -> Result<(), StoreError> {
    let (busy, _, _): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if busy != 0 {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("wal_checkpoint(TRUNCATE) blocked by active reader".to_owned()),
        )));
    }
    Ok(())
}

/// The last checkpoint, before the database closes. A reader that outlasts the busy timeout only keeps the log from being
/// cut: every commit is on disk in it, and the next process that opens the database reads it from there.
pub(super) fn checkpoint_at_shutdown(conn: &Connection) -> Result<(), StoreError> {
    match checkpoint_truncate(conn) {
        Err(StoreError::Sqlite(e)) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            eprintln!("Store closed with its write-ahead log in place: {e}");
            Ok(())
        }
        result => result,
    }
}

/// Copy the log back without taking the write lock. Commits may arrive meanwhile, so a few passes chase the end.
fn copy_back(conn: &Connection) -> Result<(), StoreError> {
    let mut seen = None;
    for _ in 0..3 {
        let frames: i64 = conn.query_row("PRAGMA wal_checkpoint(PASSIVE);", [], |r| r.get(1))?;
        // Nothing was written since the last pass.
        if seen.replace(frames) == Some(frames) {
            break;
        }
    }
    Ok(())
}

/// TRUNCATE keeps the write lock from start to finish, so on its own it makes every write wait for the
/// whole copy and its fsync: seconds on a busy disk. After `copy_back` it only has to cut the file.
fn checkpoint_in_background(conn: &Connection) -> Result<(), StoreError> {
    copy_back(conn)?;
    checkpoint_truncate(conn)
}

/// Wait for a quiet period before using the separate connection for best-effort truncation. A log that grows
/// large before one comes is copied back in between, so that the writer can start again at the head of the file.
pub(super) fn run_periodic_checkpoint(
    conn: Connection,
    wal_path: &Path,
    activity: Receiver<()>,
    committed: &AtomicU64,
    limits: WalLimits,
) {
    let wal_len = || fs::metadata(wal_path).map(|m| m.len()).unwrap_or(0);
    let mut last_checked = 0;
    let mut last_busy_check = 0;
    let mut backoff: Option<Duration> = None;
    let mut next_retry_at: Option<Instant> = None;
    while activity.recv().is_ok() {
        loop {
            let wait_for = checkpoint_wait_duration(Instant::now(), next_retry_at);
            match activity.recv_timeout(wait_for) {
                Ok(()) => {
                    let count = committed.load(Ordering::Relaxed);
                    if count.wrapping_sub(last_busy_check) >= limits.check_every {
                        last_busy_check = count;
                        // Best effort: a reader may pin old pages, and the next round tries again.
                        if wal_len() >= limits.busy_bytes {
                            let _ = copy_back(&conn);
                        }
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if let Some(deadline) = next_retry_at {
                if Instant::now() < deadline {
                    continue;
                }
            }
            let count = committed.load(Ordering::Relaxed);
            if count.wrapping_sub(last_checked) < limits.check_every {
                break;
            }
            if wal_len() >= limits.truncate_bytes {
                // A reader can pin the WAL across the threshold. Retry after
                // an exponentially backed-off quiet interval, even if no further
                // commits arrive, so repeated busy/failed checkpoints do not spin.
                // Touch the schema here, not during startup while other clients can be writing.
                let result = conn
                    .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)
                    .and_then(|_| checkpoint_in_background(&conn));
                match result {
                    Ok(()) => {
                        backoff = None;
                        next_retry_at = None;
                    }
                    Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(err, _)))
                        if err.code == rusqlite::ErrorCode::DatabaseBusy
                            || err.code == rusqlite::ErrorCode::DatabaseLocked =>
                    {
                        let delay = next_checkpoint_backoff(backoff);
                        backoff = Some(delay);
                        next_retry_at = Some(Instant::now() + delay);
                        continue;
                    }
                    Err(_) => {
                        let delay = next_checkpoint_backoff(backoff);
                        backoff = Some(delay);
                        next_retry_at = Some(Instant::now() + delay);
                        last_checked = count;
                        break;
                    }
                }
            } else {
                backoff = None;
                next_retry_at = None;
            }
            last_checked = count;
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::sync_channel;
    use std::thread;

    use super::*;
    use crate::writer::open_writer;

    #[test]
    fn a_background_checkpoint_does_not_hold_up_writers_while_it_copies_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA synchronous=NORMAL; CREATE TABLE t(v BLOB);").unwrap();
        writer.busy_timeout(Duration::ZERO).unwrap();
        // How much of one checkpoint of a 32 MB WAL a writer spends locked out; None if the probe got in its way.
        let locked_out = || {
            writer.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000) INSERT INTO t SELECT randomblob(16000) FROM n;").unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            let started = Instant::now();
            let checkpoint = thread::spawn(move || checkpoint_in_background(&conn));
            let mut blocked = Duration::ZERO;
            while !checkpoint.is_finished() {
                let asked = Instant::now();
                let refused = writer.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_err();
                thread::sleep(Duration::from_millis(1));
                if refused {
                    blocked += asked.elapsed();
                }
            }
            let total = started.elapsed();
            checkpoint.join().unwrap().ok().map(|()| blocked.as_secs_f64() / total.as_secs_f64())
        };
        // Best of a few rounds, because a loaded machine can stall any one of them.
        let shares: Vec<f64> = (0..6).filter_map(|_| locked_out()).take(3).collect();
        assert!(
            shares.iter().any(|share| *share < 0.5),
            "share of the checkpoint in which writes were refused: {shares:?}"
        );
        assert_eq!(
            fs::metadata(dir.path().join("database.sqlite-wal")).unwrap().len(),
            0,
            "the WAL is still truncated"
        );
    }

    const MIB: u64 = 1024 * 1024;

    fn insert_quarter_mib(conn: &Connection) {
        conn.execute("INSERT INTO t VALUES (zeroblob(262144))", []).unwrap();
    }

    #[test]
    fn a_large_log_is_copied_back_although_commits_keep_coming() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("database.sqlite");
        let writer = open_writer(&db, true, 0).unwrap();
        writer.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(v BLOB);").unwrap();
        for _ in 0..16 {
            insert_quarter_mib(&writer);
        }
        let db_len = || fs::metadata(&db).unwrap().len();
        assert!(db_len() < MIB, "nothing has been copied back yet");

        // Only the busy limit can act: signals never pause for long, and a quiet period would find nothing to cut.
        let limits = WalLimits { check_every: 8, truncate_bytes: u64::MAX, busy_bytes: MIB };
        let checkpointer = Connection::open(&db).unwrap();
        let committed = AtomicU64::new(16);
        let (signal, activity) = sync_channel(1);
        let copied = thread::scope(|scope| {
            let wal = dir.path().join("database.sqlite-wal");
            let committed = &committed;
            scope.spawn(move || run_periodic_checkpoint(checkpointer, &wal, activity, committed, limits));
            let deadline = Instant::now() + Duration::from_secs(30);
            while db_len() < 4 * MIB && Instant::now() < deadline {
                let _ = signal.try_send(());
                thread::sleep(Duration::from_millis(5));
            }
            drop(signal);
            db_len()
        });
        assert!(copied >= 4 * MIB, "the log was not copied back: database has {copied} bytes");
    }

    #[test]
    fn the_writer_itself_keeps_the_log_bounded_without_any_pause() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("database.sqlite");
        let writer = open_writer(&db, true, 256).unwrap();
        writer.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(v BLOB);").unwrap();
        for _ in 0..32 {
            insert_quarter_mib(&writer);
        }
        let log = fs::metadata(dir.path().join("database.sqlite-wal")).unwrap().len();
        assert!(log < 3 * MIB, "8 MiB of commits left a log of {log} bytes");
    }

    #[test]
    fn checkpoint_retry_backoff_grows_exponentially_and_caps() {
        let mut backoff = None;
        let expected_ms = [500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000];
        for ms in expected_ms {
            let next = next_checkpoint_backoff(backoff);
            assert_eq!(next, Duration::from_millis(ms));
            backoff = Some(next);
        }
        let now = Instant::now();
        assert_eq!(checkpoint_wait_duration(now, None), CHECKPOINT_IDLE);
        assert_eq!(checkpoint_wait_duration(now, Some(now + Duration::from_millis(50))), CHECKPOINT_IDLE);
        assert_eq!(checkpoint_wait_duration(now, Some(now + Duration::from_secs(4))), Duration::from_secs(4));
    }
}
