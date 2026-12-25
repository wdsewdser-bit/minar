//! Secrets in files that only the user can read: `credentials` in the Harness home, one file for each.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};

use super::KeyStoreError;
use crate::private_file;

const MASTER_KEY: &str = "master.key";
/// In front of an encrypted secret.
const VERSION: &str = "v1:";

fn failed(action: &str, path: &Path, error: io::Error) -> KeyStoreError {
    KeyStoreError(format!("{} cannot be {action}: {error}", path.display()))
}

struct Files {
    folder: PathBuf,
}

impl Files {
    fn of_the_user() -> Result<Self, KeyStoreError> {
        // Those of a test are beside the test program, never with those of the user.
        #[cfg(any(test, feature = "test-support"))]
        if std::env::var_os("HARNESS_HOME").is_none() {
            let program = std::env::current_exe().map_err(|e| KeyStoreError(e.to_string()))?;
            return Ok(Self { folder: program.with_file_name("test-credentials") });
        }
        let home = harness_process::harness_home()
            .ok_or_else(|| KeyStoreError("no home folder is known: set HOME or HARNESS_HOME".into()))?;
        Ok(Self { folder: home.join("credentials") })
    }

    fn secret(&self, name: &str) -> PathBuf {
        self.folder.join(format!("{name}.json"))
    }

    fn read(path: &Path) -> Result<Option<Vec<u8>>, KeyStoreError> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed("read", path, e)),
        }
    }

    fn create_folder(&self) -> Result<(), KeyStoreError> {
        private_file::create_dir_all(&self.folder).map_err(|e| failed("created", &self.folder, e))
    }

    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
        Self::read(&self.secret(name))
    }

    fn store(&self, name: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
        self.create_folder()?;
        let path = self.secret(name);
        private_file::replace(&path, secret).map_err(|e| failed("saved", &path, e))
    }

    fn delete(&self, name: &str) -> Result<(), KeyStoreError> {
        let path = self.secret(name);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(failed("deleted", &path, e)),
            _ => Ok(()),
        }
    }

    /// The key for the secrets in settings files.
    fn master_key(&self) -> Result<LessSafeKey, KeyStoreError> {
        let path = self.folder.join(MASTER_KEY);
        let bytes = fs::read(&path).map_err(|e| failed("read", &path, e))?;
        let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
            .map_err(|_| KeyStoreError(format!("{} is damaged: delete it and enter the keys again", path.display())))?;
        Ok(LessSafeKey::new(key))
    }

    fn encrypt(&self, secret: &str) -> Result<String, KeyStoreError> {
        let path = self.folder.join(MASTER_KEY);
        if Self::read(&path)?.is_none() {
            self.create_folder()?;
            private_file::replace(&path, &random::<32>()?).map_err(|e| failed("saved", &path, e))?;
        }
        let nonce = random::<NONCE_LEN>()?;
        let mut sealed = secret.as_bytes().to_vec();
        self.master_key()?
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut sealed)
            .map_err(|_| KeyStoreError("the secret cannot be encrypted".into()))?;
        Ok(format!("{VERSION}{}", STANDARD.encode([&nonce[..], &sealed].concat())))
    }

    fn decrypt(&self, encrypted: &str) -> Result<String, KeyStoreError> {
        let foreign = || KeyStoreError("the secret was encrypted by another user or on another computer".into());
        let text = encrypted.strip_prefix(VERSION).ok_or_else(foreign)?;
        let mut bytes = STANDARD.decode(text).map_err(|_| foreign())?;
        let (nonce, sealed) = bytes.split_first_chunk_mut::<NONCE_LEN>().ok_or_else(foreign)?;
        let nonce = Nonce::assume_unique_for_key(*nonce);
        let secret = self.master_key()?.open_in_place(nonce, Aad::empty(), sealed).map_err(|_| foreign())?.to_vec();
        String::from_utf8(secret).map_err(|_| foreign())
    }
}

fn random<const N: usize>() -> Result<[u8; N], KeyStoreError> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|e| KeyStoreError(format!("no random numbers: {e}")))?;
    Ok(bytes)
}

pub(super) fn load(name: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
    Files::of_the_user()?.load(name)
}

pub(super) fn store(name: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
    Files::of_the_user()?.store(name, secret)
}

pub(super) fn delete(name: &str) -> Result<(), KeyStoreError> {
    Files::of_the_user()?.delete(name)
}

pub(super) fn encrypt(secret: &str) -> Result<String, KeyStoreError> {
    Files::of_the_user()?.encrypt(secret)
}

pub(super) fn decrypt(encrypted: &str) -> Result<String, KeyStoreError> {
    Files::of_the_user()?.decrypt(encrypted)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::temp_dir::TempDir;

    fn files(root: &TempDir) -> Files {
        Files { folder: root.join("home/credentials") }
    }

    #[test]
    fn a_secret_is_there_after_a_restart_and_only_its_owner_can_read_it() {
        let root = TempDir::new();
        assert_eq!(files(&root).load("login"), Ok(None));
        files(&root).store("login", b"one").unwrap();
        files(&root).store("login", b"two").unwrap();
        files(&root).store("other", b"three").unwrap();
        assert_eq!(files(&root).load("login"), Ok(Some(b"two".to_vec())));

        let folder = files(&root).folder;
        let rights = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((rights(&folder), rights(&folder.join("login.json"))), (0o700, 0o600));
        let mut names: Vec<_> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["login.json", "other.json"]);

        files(&root).delete("login").unwrap();
        files(&root).delete("login").unwrap();
        assert_eq!(files(&root).load("login"), Ok(None));
        assert_eq!(files(&root).load("other"), Ok(Some(b"three".to_vec())));
    }

    #[test]
    fn a_secret_in_the_settings_can_be_read_with_the_key_of_this_home_only() {
        let root = TempDir::new();
        let [first, second] = ["sk-one", "sk-one"].map(|secret| files(&root).encrypt(secret).unwrap());
        assert!(!first.contains("sk-one") && first != second, "{first} {second}");
        assert_eq!(files(&root).decrypt(&first).as_deref(), Ok("sk-one"));
        assert_eq!(files(&root).decrypt(&second).as_deref(), Ok("sk-one"));

        let elsewhere = TempDir::new();
        files(&elsewhere).encrypt("another key").unwrap();
        for damaged in [first[..first.len() - 8].to_owned(), String::new(), "v1:".into(), "01000000d08c".into()] {
            assert!(files(&root).decrypt(&damaged).is_err(), "{damaged}");
        }
        assert!(files(&elsewhere).decrypt(&first).is_err());
    }

    #[test]
    fn a_failure_names_the_file() {
        let root = TempDir::new();
        fs::write(root.join("home"), "a file where the folder should be").unwrap();
        let error = files(&root).store("login", b"secret").unwrap_err().to_string();
        assert!(error.contains("home/credentials") && !error.contains("secret"), "{error}");
    }
}
