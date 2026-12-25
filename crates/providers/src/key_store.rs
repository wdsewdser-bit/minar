//! The secrets that the user saves: logins and API keys.
//!
//! Windows has a store for them, the credential manager. Other systems keep them in files that only the user can read, like
//! Claude Code and Codex do: a server, a container and WSL have no keyring, and macOS would ask for the password again after
//! every update of a program that is not signed.

use std::{
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::{de::DeserializeOwned, Serialize};

#[cfg(not(windows))]
#[path = "key_store/files.rs"]
mod system;
#[cfg(windows)]
#[path = "key_store/windows.rs"]
mod system;

/// Why a secret cannot be read or saved, without the secret.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct KeyStoreError(String);

/// A reader must not see the parts of a secret while another thread replaces them.
fn exclusive() -> MutexGuard<'static, ()> {
    static IO: Mutex<()> = Mutex::new(());
    IO.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes a text that only this user can read again, for a secret that has to be in a settings file.
pub fn encrypt(secret: &str) -> Result<String, KeyStoreError> {
    let _guard = exclusive();
    system::encrypt(secret)
}

pub fn decrypt(encrypted: &str) -> Result<String, KeyStoreError> {
    let _guard = exclusive();
    system::decrypt(encrypted)
}

/// One secret, saved under a name.
pub(crate) struct Slot(String);

impl Slot {
    pub(crate) fn new(name: &str) -> Result<Self, KeyStoreError> {
        // It becomes the name of a file.
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
            return Err(KeyStoreError(format!("{name:?} is not a name for a secret")));
        }
        Ok(Self(name.to_owned()))
    }

    pub(crate) fn load<T: DeserializeOwned>(&self) -> Result<Option<T>, KeyStoreError> {
        let _guard = exclusive();
        let Some(saved) = system::load(&self.0)? else { return Ok(None) };
        // The error of the parser would quote the secret.
        serde_json::from_slice(&saved).map(Some).map_err(|_| KeyStoreError(format!("the secret {} is damaged", self.0)))
    }

    pub(crate) fn store(&self, secret: &impl Serialize) -> Result<(), KeyStoreError> {
        let text = serde_json::to_vec(secret).map_err(|e| KeyStoreError(e.to_string()))?;
        let _guard = exclusive();
        system::store(&self.0, &text)
    }

    pub(crate) fn delete(&self) -> Result<(), KeyStoreError> {
        let _guard = exclusive();
        system::delete(&self.0)
    }
}

/// The API key that the user typed in for a provider.
pub struct ProviderKeySlot(Slot);

impl ProviderKeySlot {
    /// Every settings file has keys of its own.
    pub fn new(config: &Path, id: &str) -> Result<Self, KeyStoreError> {
        let path = std::path::absolute(config).map_err(|e| KeyStoreError(e.to_string()))?;
        let mut hash = blake3::Hasher::new();
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(b"\0");
        hash.update(id.as_bytes());
        Slot::new(&format!("native-{}", hash.finalize().to_hex())).map(Self)
    }

    pub fn load(&self) -> Result<Option<String>, KeyStoreError> {
        self.0.load()
    }

    pub fn update(&self, key: Option<&str>) -> Result<(), KeyStoreError> {
        match key {
            Some(key) => self.0.store(&key),
            None => self.0.delete(),
        }
    }
}
