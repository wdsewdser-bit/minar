//! Secrets in the credential manager of Windows, and DPAPI for those in settings files.

use std::ptr::{null, null_mut};

use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB as Blob,
    },
};

use super::KeyStoreError;

/// The logins of every version are saved under this name. A test has a name of its own: it must not sign in as the user.
const SERVICE: &str =
    if cfg!(any(test, feature = "test-support")) { "harness.test" } else { "harness.chatgpt.experimental" };

pub(super) fn load(name: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
    chunks::load(&Entries { name })
}

pub(super) fn store(name: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
    chunks::store(&Entries { name }, secret)
}

pub(super) fn delete(name: &str) -> Result<(), KeyStoreError> {
    chunks::delete(&Entries { name })
}

fn unavailable(error: keyring::Error) -> KeyStoreError {
    KeyStoreError(format!("the credential manager of Windows failed: {error}"))
}

/// The credentials of one secret: `name`, and `name` with a suffix for each part.
struct Entries<'a> {
    name: &'a str,
}

impl Entries<'_> {
    fn entry(&self, suffix: &str) -> Result<keyring::Entry, KeyStoreError> {
        keyring::Entry::new(SERVICE, &format!("{}{suffix}", self.name)).map_err(unavailable)
    }
}

impl chunks::Credentials for Entries<'_> {
    fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
        match self.entry(suffix)?.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(unavailable(error)),
        }
    }

    fn read_password(&self) -> Result<String, KeyStoreError> {
        // The error could hold the password.
        self.entry("")?.get_password().map_err(|_| KeyStoreError("a saved password is damaged".into()))
    }

    fn write(&self, suffix: &str, value: &[u8]) -> Result<(), KeyStoreError> {
        self.entry(suffix)?.set_secret(value).map_err(unavailable)
    }

    fn remove(&self, suffix: &str) -> Result<(), KeyStoreError> {
        match self.entry(suffix)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(unavailable(error)),
        }
    }
}

/// A credential holds 2560 bytes and a login is longer, so it is saved in parts. The credential without a suffix says where
/// they are: `HCHUNK2:<generation>:<count>`. It is written after the parts, so that it never points to incomplete ones.
mod chunks {
    use super::KeyStoreError;

    const LEGACY_TAG: &str = "HCHUNK1:";
    const GENERATION_TAG: &str = "HCHUNK2:";
    pub(super) const CHUNK_BYTES: usize = 2000;
    const MAX_CHUNKS: usize = 32;

    pub(super) trait Credentials {
        fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, KeyStoreError>;
        /// The oldest versions saved a login as one password.
        fn read_password(&self) -> Result<String, KeyStoreError>;
        fn write(&self, suffix: &str, value: &[u8]) -> Result<(), KeyStoreError>;
        fn remove(&self, suffix: &str) -> Result<(), KeyStoreError>;
    }

    enum Head<'a> {
        Password,
        Chunks { generation: Option<&'a str>, count: usize },
    }

    fn damaged() -> KeyStoreError {
        KeyStoreError("a credential of Harness is damaged".into())
    }

    fn count(text: &str) -> Result<usize, KeyStoreError> {
        text.parse::<usize>().ok().filter(|n| (1..=MAX_CHUNKS).contains(n)).ok_or_else(damaged)
    }

    fn head(raw: &[u8]) -> Result<Head<'_>, KeyStoreError> {
        // A password is UTF-16.
        let Ok(text) = std::str::from_utf8(raw) else { return Ok(Head::Password) };
        if let Some(rest) = text.strip_prefix(GENERATION_TAG) {
            let (generation, n) = rest.split_once(':').ok_or_else(damaged)?;
            if generation.len() != 32 || !generation.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(damaged());
            }
            return Ok(Head::Chunks { generation: Some(generation), count: count(n)? });
        }
        if let Some(n) = text.strip_prefix(LEGACY_TAG) {
            return Ok(Head::Chunks { generation: None, count: count(n)? });
        }
        Ok(Head::Password)
    }

    fn part(generation: Option<&str>, i: usize) -> String {
        match generation {
            Some(id) => format!("#g{id}#{i}"),
            None => format!("#{i}"),
        }
    }

    fn remove_parts(db: &impl Credentials, head: Head<'_>) -> Result<(), KeyStoreError> {
        let Head::Chunks { generation, count } = head else { return Ok(()) };
        let removed: Vec<_> = (0..count).map(|i| db.remove(&part(generation, i))).collect();
        removed.into_iter().collect()
    }

    pub(super) fn load(db: &impl Credentials) -> Result<Option<Vec<u8>>, KeyStoreError> {
        let Some(raw) = db.read("")? else { return Ok(None) };
        match head(&raw)? {
            Head::Password => db.read_password().map(|password| Some(password.into_bytes())),
            Head::Chunks { generation, count } => {
                let parts = (0..count).map(|i| db.read(&part(generation, i))?.ok_or_else(damaged));
                Ok(Some(parts.collect::<Result<Vec<_>, _>>()?.concat()))
            }
        }
    }

    pub(super) fn store(db: &impl Credentials, secret: &[u8]) -> Result<(), KeyStoreError> {
        let old = db.read("")?;
        let parts: Vec<_> = secret.chunks(CHUNK_BYTES).collect();
        if parts.len() > MAX_CHUNKS {
            return Err(KeyStoreError("the secret is too long".into()));
        }
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|e| KeyStoreError(format!("no random numbers: {e}")))?;
        let hex = blake3::hash(&random).to_hex();
        let generation = &hex[..32];
        let new = Head::Chunks { generation: Some(generation), count: parts.len() };
        let header = format!("{GENERATION_TAG}{generation}:{}", parts.len());
        let result = (|| {
            for (i, chunk) in parts.iter().enumerate() {
                db.write(&part(Some(generation), i), chunk)?;
            }
            db.write("", header.as_bytes())
        })();
        if let Err(e) = result {
            let _ = remove_parts(db, new);
            return Err(e);
        }
        // The new secret is saved. That the old parts are still there is no reason to call it a failure.
        if let Some(old) = old.as_deref().and_then(|raw| head(raw).ok()) {
            let _ = remove_parts(db, old);
        }
        Ok(())
    }

    pub(super) fn delete(db: &impl Credentials) -> Result<(), KeyStoreError> {
        let old = db.read("")?;
        db.remove("")?;
        match old.as_deref().and_then(|raw| head(raw).ok()) {
            Some(old) => remove_parts(db, old),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub(super) fn is_head(raw: &[u8]) -> bool {
        matches!(head(raw), Ok(Head::Chunks { .. }))
    }
}

/// The text is the one of `ConvertFrom-SecureString` in PowerShell, which earlier versions started for this: DPAPI for UTF-16, in
/// hexadecimal digits. So every version can read the settings of the others.
pub(super) fn encrypt(secret: &str) -> Result<String, KeyStoreError> {
    let utf16: Vec<u8> = secret.encode_utf16().flat_map(u16::to_le_bytes).collect();
    // SAFETY: `input` and `output` are valid for the call; the other pointers may be null.
    let sealed = with_blobs(&utf16, |input, output| unsafe {
        CryptProtectData(input, null(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, output)
    })?;
    Ok(sealed.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn decrypt(encrypted: &str) -> Result<String, KeyStoreError> {
    let damaged = || KeyStoreError("an encrypted secret is damaged".into());
    let digits: Option<Vec<u8>> = encrypted.chars().map(|c| c.to_digit(16).map(|digit| digit as u8)).collect();
    let digits = digits.filter(|digits| digits.len() % 2 == 0).ok_or_else(damaged)?;
    let sealed: Vec<u8> = digits.as_chunks::<2>().0.iter().map(|[high, low]| high << 4 | low).collect();
    // SAFETY: as in `encrypt`.
    let utf16 = with_blobs(&sealed, |input, output| unsafe {
        CryptUnprotectData(input, null_mut(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, output)
    })?;
    let units: Vec<u16> = utf16.as_chunks::<2>().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
    String::from_utf16(&units).map_err(|_| damaged())
}

fn with_blobs(input: &[u8], call: impl FnOnce(*const Blob, *mut Blob) -> i32) -> Result<Vec<u8>, KeyStoreError> {
    let input = Blob { cbData: input.len() as u32, pbData: input.as_ptr().cast_mut() };
    let mut output = Blob { cbData: 0, pbData: null_mut() };
    if call(&input, &mut output) == 0 {
        let error = std::io::Error::last_os_error();
        return Err(KeyStoreError(format!("Windows cannot encrypt or decrypt a secret for this user: {error}")));
    }
    // SAFETY: after a success the output has `cbData` bytes, which belong to the caller until `LocalFree`.
    unsafe {
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
    };

    use super::*;

    #[derive(Default)]
    struct Memory {
        entries: RefCell<BTreeMap<String, Vec<u8>>>,
        fail_write: Cell<Option<usize>>,
        writes: Cell<usize>,
    }

    impl chunks::Credentials for Memory {
        fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
            Ok(self.entries.borrow().get(suffix).cloned())
        }
        fn read_password(&self) -> Result<String, KeyStoreError> {
            let raw = self.read("")?.expect("a password");
            let units: Vec<_> = raw.as_chunks::<2>().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
            Ok(String::from_utf16(&units).unwrap())
        }
        fn write(&self, suffix: &str, value: &[u8]) -> Result<(), KeyStoreError> {
            let i = self.writes.replace(self.writes.get() + 1);
            if Some(i) == self.fail_write.get() {
                return Err(KeyStoreError("full".into()));
            }
            self.entries.borrow_mut().insert(suffix.to_owned(), value.to_vec());
            Ok(())
        }
        fn remove(&self, suffix: &str) -> Result<(), KeyStoreError> {
            self.entries.borrow_mut().remove(suffix);
            Ok(())
        }
    }

    #[test]
    fn a_failed_write_keeps_the_secret_before_it() {
        let db = Memory::default();
        let (old, new) = ("a".repeat(2400), "b".repeat(2600));
        chunks::store(&db, old.as_bytes()).unwrap();
        let before = db.entries.borrow().clone();
        // The second of two parts, and the head behind them.
        for failed in [1, 2] {
            db.writes.set(0);
            db.fail_write.set(Some(failed));
            assert!(chunks::store(&db, new.as_bytes()).is_err());
            assert_eq!(*db.entries.borrow(), before);
            assert_eq!(chunks::load(&db), Ok(Some(old.clone().into_bytes())));
        }
        db.fail_write.set(None);
        chunks::store(&db, new.as_bytes()).unwrap();
        assert_eq!(chunks::load(&db), Ok(Some(new.into_bytes())));
        assert!(before.keys().filter(|key| !key.is_empty()).all(|key| !db.entries.borrow().contains_key(key)));
        chunks::delete(&db).unwrap();
        assert!(db.entries.borrow().is_empty());
        assert_eq!(chunks::load(&db), Ok(None));
    }

    #[test]
    fn secrets_of_older_versions_can_be_read_and_the_next_save_replaces_them() {
        use chunks::Credentials;
        let db = Memory::default();
        let old = br#"{"refresh_token":"old"}"#;
        let password: Vec<_> = String::from_utf8_lossy(old).encode_utf16().flat_map(u16::to_le_bytes).collect();
        db.write("", &password).unwrap();
        assert_eq!(chunks::load(&db), Ok(Some(old.to_vec())));
        db.write("", b"HCHUNK1:1").unwrap();
        db.write("#0", old).unwrap();
        assert_eq!(chunks::load(&db), Ok(Some(old.to_vec())));
        let new = "b".repeat(2500).into_bytes();
        chunks::store(&db, &new).unwrap();
        assert_eq!(db.read("#0"), Ok(None));
        assert!(db.read("").unwrap().unwrap().starts_with(b"HCHUNK2:"));
        assert_eq!(chunks::load(&db), Ok(Some(new)));
    }

    #[test]
    fn a_part_fits_into_a_credential_and_a_damaged_head_is_not_a_secret() {
        let db = Memory::default();
        chunks::store(&db, &[b'x'; 4100]).unwrap();
        assert_eq!(db.entries.borrow().len(), 4, "three parts and the head");
        assert!(db.entries.borrow().values().all(|part| part.len() <= chunks::CHUNK_BYTES && part.len() < 2560));
        for (head, valid) in [
            ("HCHUNK1:3", true),
            ("HCHUNK1:0", false),
            ("HCHUNK1:999", false),
            (r#"{"issuer":1}"#, false),
            ("HCHUNK2:invalid:2", false),
        ] {
            assert_eq!(chunks::is_head(head.as_bytes()), valid, "{head}");
        }
    }

    /// Older versions of Harness started PowerShell for this, and their settings are still there.
    #[test]
    fn an_encrypted_secret_is_the_one_of_powershell() {
        let encrypted = encrypt("sk-fixture-ü-1").unwrap();
        assert!(!encrypted.contains("sk-") && encrypted.starts_with("01000000d08c9ddf"), "{encrypted}");
        assert_eq!(decrypt(&encrypted).as_deref(), Ok("sk-fixture-ü-1"));
        for damaged in ["", "0", "xy", "0102", &encrypted[..encrypted.len() - 2]] {
            assert!(decrypt(damaged).is_err(), "{damaged}");
        }
        let script = format!(
            "$ErrorActionPreference='Stop'; \
             $p=[Runtime.InteropServices.Marshal]::SecureStringToBSTR((ConvertTo-SecureString '{encrypted}')); \
             $t=[Runtime.InteropServices.Marshal]::PtrToStringBSTR($p); \
             if($t.Length -ne 14 -or $t[11] -ne [char]252){{exit 7}}; \
             [Console]::Write((ConvertFrom-SecureString (ConvertTo-SecureString 'of-powershell' -AsPlainText -Force)))"
        );
        let output = harness_process::command("powershell.exe")
            .env_remove("PSModulePath")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(decrypt(std::str::from_utf8(&output.stdout).unwrap()).as_deref(), Ok("of-powershell"));
    }

    /// Writes to the real credential manager: cargo test -p harness-providers -- --ignored credential_manager
    #[test]
    #[ignore]
    fn the_credential_manager_keeps_a_long_login() {
        let name = "harness-selftest-chunks";
        for secret in ["a".repeat(3400), "short".into()] {
            store(name, secret.as_bytes()).unwrap();
            assert_eq!(load(name), Ok(Some(secret.into_bytes())));
        }
        delete(name).unwrap();
        assert_eq!(load(name), Ok(None));
    }
}
