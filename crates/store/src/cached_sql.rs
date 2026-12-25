//! Statements that run for every event, model request or tool call. Each connection parses them
//! once and keeps them prepared.

use rusqlite::{Connection, Params, Row};

/// Prepared statements kept per connection. One turn alone runs more different statements than the
/// 16 that rusqlite keeps by default.
pub(crate) const STATEMENT_CACHE: usize = 128;

/// `execute` and `query_row` through the statement cache of the connection. Only for fixed SQL: text
/// that is built per call would push the useful statements out of the cache.
pub trait CachedSql {
    fn execute_cached<P: Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;

    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, map: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>;
}

impl CachedSql for Connection {
    fn execute_cached<P: Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, map: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.prepare_cached(sql)?.query_row(params, map)
    }
}
