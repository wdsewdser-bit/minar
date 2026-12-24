//! Stored settings and feature switches. Every part of the bridge reads them through these functions.

use super::*;
use harness_store::{meta, StoreError};
use rusqlite::OptionalExtension;
use serde::de::DeserializeOwned;

/// A stored setting. One that cannot be read counts as missing, so its default applies, and the log says so.
pub(super) fn stored_setting<T: DeserializeOwned>(store: &Store, key: &str) -> Option<T> {
    store.read_with(|c| meta::get(c, key)).unwrap_or_else(|error| {
        eprintln!("stored setting {key} cannot be read, its default applies: {error}");
        None
    })
}

/// The feature switches of a session, or none without such a session.
pub(super) fn session_features(
    store: &Store,
    session_id: &str,
) -> std::result::Result<Option<HarnessFeatures>, StoreError> {
    store.read_with(|c| {
        let raw: Option<String> =
            c.query_row("SELECT features_json FROM session WHERE id=?1", [session_id], |r| r.get(0)).optional()?;
        Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
    })
}

/// The feature switches of this machine, or none as long as nobody changed one.
pub(super) fn machine_features(store: &Store) -> std::result::Result<Option<HarnessFeatures>, StoreError> {
    store.read_with(|c| {
        let raw: Option<String> = c.query_row(
            "SELECT (SELECT json_extract(body_json,'$.features') FROM config_entry
             WHERE scope='machine' AND owner_id='default')",
            [],
            |r| r.get(0),
        )?;
        Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
    })
}
