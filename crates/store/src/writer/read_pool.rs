//! Read-only connections shared by all readers.

use std::panic::Location;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use rusqlite::{Connection, OpenFlags};

use super::slow_log::{report_slow, slow_read_line};
use crate::cached_sql::STATEMENT_CACHE;
use crate::StoreError;

pub(super) struct ReadPoolState {
    conns: Vec<Connection>,
    in_use: usize,
    closed: bool,
}

pub(super) struct ReadPool {
    pub(crate) state: Mutex<ReadPoolState>,
    pub(crate) cv: Condvar,
    pub(crate) size: usize,
    pub(crate) quiet: bool,
}

struct PooledConnGuard<'a> {
    pool: &'a ReadPool,
    conn: Option<Connection>,
}

impl Drop for PooledConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut guard = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_use = guard.in_use.saturating_sub(1);
            if guard.closed {
                drop(conn);
                self.pool.cv.notify_all();
            } else {
                guard.conns.push(conn);
                self.pool.cv.notify_one();
            }
        }
    }
}

impl ReadPool {
    pub(crate) fn open(db_path: &Path, size: usize) -> Result<Self, StoreError> {
        Self::open_with_flags(db_path, size, false)
    }

    pub(super) fn open_with_flags(db_path: &Path, size: usize, immutable: bool) -> Result<Self, StoreError> {
        let mut conns = Vec::with_capacity(size);
        let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if immutable {
            flags |= OpenFlags::SQLITE_OPEN_URI;
        }
        for _ in 0..size {
            let conn = Connection::open_with_flags(db_path, flags)?;
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA query_only = ON;
                 PRAGMA cache_size = -64000;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA mmap_size = 268435456;",
            )?;
            conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
            conns.push(conn);
        }
        Ok(Self {
            state: Mutex::new(ReadPoolState { conns, in_use: 0, closed: false }),
            cv: Condvar::new(),
            size,
            quiet: immutable,
        })
    }

    pub(super) fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.conns.clear();
        self.cv.notify_all();
        while guard.in_use > 0 {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn with_conn<F, T>(&self, at: &'static Location<'static>, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        let asked = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.closed && guard.conns.is_empty() {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if guard.closed {
            return Err(StoreError::ChannelClosed);
        }
        let conn = guard.conns.pop().expect("non-empty read pool");
        guard.in_use += 1;
        drop(guard);

        let conn_guard = PooledConnGuard { pool: self, conn: Some(conn) };
        let acquired = Instant::now();
        let out = f(conn_guard.conn.as_ref().expect("guard holds conn"));
        drop(conn_guard);
        if !self.quiet {
            if let Some(line) = slow_read_line(acquired - asked, acquired.elapsed(), self.size, at) {
                report_slow(line);
            }
        }
        out
    }
}
