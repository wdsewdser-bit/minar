//! JSON values stored by key in the `meta` table: settings, markers and per-session records.
//!
//! Every function takes a plain connection, so a read works on a pooled reader and a write joins the
//! caller's transaction.

use crate::StoreError;
use rusqlite::{Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Serialize};

/// The stored JSON text, or `None` when the key does not exist.
pub fn get_raw(conn: &Connection, key: &str) -> Result<Option<String>, StoreError> {
    let mut query = conn.prepare_cached("SELECT value_json FROM meta WHERE key = ?1")?;
    Ok(query.query_row([key], |row| row.get(0)).optional()?)
}

/// The decoded value. A value that no longer fits `T` is an error, never "missing": treating it as
/// missing is how a stored setting gets replaced by a default.
pub fn get<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>, StoreError> {
    match get_raw(conn, key)? {
        Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
        None => Ok(None),
    }
}

/// Inserts or replaces a value that is already JSON text.
pub fn set_raw(conn: &Connection, key: &str, json: &str) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO meta(key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
    )?
    .execute([key, json])?;
    Ok(())
}

/// Inserts or replaces a value.
pub fn set<T: Serialize + ?Sized>(conn: &Connection, key: &str, value: &T) -> Result<(), StoreError> {
    set_raw(conn, key, &serde_json::to_string(value)?)
}

/// Removes a key. Returns whether it existed.
pub fn delete(conn: &Connection, key: &str) -> Result<bool, StoreError> {
    Ok(conn.prepare_cached("DELETE FROM meta WHERE key = ?1")?.execute([key])? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT NOT NULL)").unwrap();
        conn
    }

    #[test]
    fn a_value_is_replaced_and_deleted_by_key() {
        let conn = database();
        assert_eq!(get::<u32>(&conn, "limit").unwrap(), None);
        set(&conn, "limit", &1).unwrap();
        set(&conn, "limit", &2).unwrap();
        assert_eq!(get::<u32>(&conn, "limit").unwrap(), Some(2));
        assert!(delete(&conn, "limit").unwrap());
        assert!(!delete(&conn, "limit").unwrap());
        assert_eq!(get_raw(&conn, "limit").unwrap(), None);
    }

    #[test]
    fn a_value_of_the_wrong_shape_is_an_error_and_not_a_missing_key() {
        let conn = database();
        set_raw(&conn, "limit", "\"many\"").unwrap();
        assert!(get::<u32>(&conn, "limit").is_err());
        assert_eq!(get_raw(&conn, "limit").unwrap().as_deref(), Some("\"many\""));
    }
}
