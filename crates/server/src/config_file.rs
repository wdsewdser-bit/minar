//! Changes of `config.json` by the settings page.
//!
//! The command line owns this file: `harness serve` creates it, brings an older one up to date and writes its
//! `schema_version`. The server replaces single sections and leaves the rest alone, the version included. A file that it
//! has to create has none, so that the next start fills in what is missing.
use std::path::{Path, PathBuf};

use harness_tools::files::atomic_write_bytes_cas;
use harness_types::RejectionCode;
use serde_json::{json, Value};

use crate::{Error, Result};

/// The file as it was read, to change `value` and write it back.
pub(crate) struct ConfigFile {
    path: PathBuf,
    before: Option<Vec<u8>>,
    pub value: Value,
}

impl ConfigFile {
    pub fn read(path: &Path) -> Result<Self> {
        // Replacing a link would leave the file behind it as it was.
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let before = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Error::internal()),
        };
        let value = before.as_deref().map_or_else(|| Ok(json!({})), serde_json::from_slice)?;
        if !Value::is_object(&value) {
            return Err(Error::invalid());
        }
        Ok(Self { path, before, value })
    }

    /// The content that was read, for a copy of it.
    pub fn before(&self) -> Option<&[u8]> {
        self.before.as_deref()
    }

    /// Replaces the file in one step, unless somebody edited it since it was read: an editor does not take the lock that
    /// the settings page saves under.
    pub fn save(self) -> Result<()> {
        let revision = self.before.map(|bytes| blake3::hash(&bytes).to_hex().to_string());
        let text = serde_json::to_vec_pretty(&self.value)?;
        atomic_write_bytes_cas(&self.path, revision.as_deref(), &text).map_err(|error| match error.rejection_code() {
            Some(RejectionCode::StaleRevision) => Error::rpc(-32000, "CONFIG_CHANGED"),
            _ => Error::internal(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_keeps_the_other_sections_and_leaves_no_other_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home").join("config.json");
        for (key, expected) in [("providers", json!({"providers": 1})), ("lan", json!({"providers": 1, "lan": 1}))] {
            let mut config = ConfigFile::read(&path).unwrap();
            config.value[key] = json!(1);
            config.save().unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(), expected);
        }
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn an_edit_from_outside_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for before in [None, Some("{}")] {
            if let Some(text) = before {
                std::fs::write(&path, text).unwrap();
            }
            let config = ConfigFile::read(&path).unwrap();
            std::fs::write(&path, r#"{"edited":true}"#).unwrap();
            assert_eq!(config.save().unwrap_err().message, "CONFIG_CHANGED");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"edited":true}"#);
        }
    }

    #[test]
    fn a_file_that_is_no_object_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for text in ["[]", "{", ""] {
            std::fs::write(&path, text).unwrap();
            assert!(ConfigFile::read(&path).is_err());
        }
    }
}
