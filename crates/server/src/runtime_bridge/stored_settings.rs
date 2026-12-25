//! Stored settings and feature switches. Every part of the bridge reads them through these functions.

use super::*;
use harness_store::{meta, StoreError};
use rusqlite::{OptionalExtension, Transaction};
use serde::de::DeserializeOwned;

/// A stored setting. One that cannot be read counts as missing, so its default applies, and the log says so.
pub(super) fn stored_setting<T: DeserializeOwned>(store: &Store, key: &str) -> Option<T> {
    store.read_with(|c| meta::get(c, key)).unwrap_or_else(|error| {
        eprintln!("stored setting {key} cannot be read, its default applies: {error}");
        None
    })
}

/// Changes the settings of a machine or a workspace. Settings that cannot be read are an error: replacing them would lose
/// all the others.
pub(super) fn update_config_in_tx(
    tx: &Transaction<'_>,
    scope: &str,
    owner_id: &str,
    change: impl FnOnce(&mut serde_json::Map<String, Value>) -> std::result::Result<(), StoreError>,
) -> std::result::Result<(), StoreError> {
    let stored = "SELECT body_json FROM config_entry WHERE scope=?1 AND owner_id=?2";
    let stored: Option<String> = tx.query_row(stored, [scope, owner_id], |r| r.get(0)).optional()?;
    let mut settings = stored.map(|raw| serde_json::from_str(&raw)).transpose()?.unwrap_or_default();
    change(&mut settings)?;
    tx.execute(
        "INSERT INTO config_entry (scope, owner_id, revision, body_json) VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(scope, owner_id) DO UPDATE SET
            revision = config_entry.revision + 1, body_json = excluded.body_json",
        (scope, owner_id, serde_json::to_string(&settings)?),
    )?;
    Ok(())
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
