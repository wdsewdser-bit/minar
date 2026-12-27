//! What the `run_code` programs of a session keep for the later ones: the JSON text of each value by its key.

use std::collections::BTreeMap;

use rusqlite::Connection;

use crate::{meta, StoreError};

pub type StoredValues = BTreeMap<String, String>;

fn meta_key(session_id: &str) -> String {
    format!("run_code_stored:{session_id}")
}

pub fn get(conn: &Connection, session_id: &str) -> Result<StoredValues, StoreError> {
    Ok(meta::get(conn, &meta_key(session_id))?.unwrap_or_default())
}

/// Without a text the key is forgotten.
pub fn set(conn: &Connection, session_id: &str, key: &str, text: Option<&str>) -> Result<(), StoreError> {
    let mut values = get(conn, session_id)?;
    match text {
        Some(text) => values.insert(key.to_owned(), text.to_owned()),
        None => values.remove(key),
    };
    meta::set(conn, &meta_key(session_id), &values)
}
