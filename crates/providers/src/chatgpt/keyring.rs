//! 令牌只进 OS 密钥库；不回退明文文件或环境变量。
//! Tokens live only in the OS credential store; no plaintext-file or environment fallback.
//!
//! Windows 凭据单条上限 2560 字节，令牌 JSON 分段存储。HCHUNK2 的头指向已完整写入的世代。
//! The Windows credential head points to a fully written generation of token chunks.
use super::auth::{AuthError, TokenSet};
pub trait TokenKeyring: Send + Sync + 'static {
    fn load(&self) -> Result<Option<TokenSet>, AuthError>;
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError>;
    fn delete(&self) -> Result<(), AuthError> {
        Err(AuthError::KeyringUnavailable)
    }
}

#[cfg(all(windows, feature = "chatgpt-experimental"))]
const SERVICE: &str = "harness.chatgpt.experimental";

#[cfg(any(test, all(windows, feature = "chatgpt-experimental")))]
mod chunks {
    use super::*;

    const LEGACY_TAG: &str = "HCHUNK1:";
    const GENERATION_TAG: &str = "HCHUNK2:";
    pub(super) const CHUNK_BYTES: usize = 2000;
    const MAX_CHUNKS: usize = 32;

    pub(super) fn split_chunks(text: &str) -> Vec<&[u8]> {
        text.as_bytes().chunks(CHUNK_BYTES).collect()
    }

    pub(super) trait Credentials {
        fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, AuthError>;
        fn read_legacy_password(&self) -> Result<String, AuthError>;
        fn write(&self, suffix: &str, value: &[u8]) -> Result<(), AuthError>;
        fn remove(&self, suffix: &str) -> Result<(), AuthError>;
    }

    enum Head<'a> {
        Password,
        Chunks { generation: Option<&'a str>, count: usize },
    }

    fn count(text: &str) -> Result<usize, AuthError> {
        text.parse::<usize>().ok().filter(|n| (1..=MAX_CHUNKS).contains(n)).ok_or(AuthError::KeyringUnavailable)
    }

    fn head(raw: &[u8]) -> Result<Head<'_>, AuthError> {
        // Old set_password credentials are UTF-16 on Windows, not UTF-8.
        let Ok(text) = std::str::from_utf8(raw) else { return Ok(Head::Password) };
        if let Some(rest) = text.strip_prefix(GENERATION_TAG) {
            let (generation, n) = rest.split_once(':').ok_or(AuthError::KeyringUnavailable)?;
            if generation.len() != 32 || !generation.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(AuthError::KeyringUnavailable);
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

    fn remove_parts(db: &impl Credentials, head: Head<'_>) -> Result<(), AuthError> {
        let Head::Chunks { generation, count } = head else { return Ok(()) };
        let mut result = Ok(());
        for i in 0..count {
            if let Err(e) = db.remove(&part(generation, i)) {
                result = Err(e);
            }
        }
        result
    }

    pub(super) fn load<T: serde::de::DeserializeOwned>(db: &impl Credentials) -> Result<Option<T>, AuthError> {
        let Some(raw) = db.read("")? else { return Ok(None) };
        let bytes = match head(&raw)? {
            Head::Password => db.read_legacy_password()?.into_bytes(),
            Head::Chunks { generation, count } => {
                let mut bytes = Vec::new();
                for i in 0..count {
                    bytes.extend(db.read(&part(generation, i))?.ok_or(AuthError::KeyringUnavailable)?);
                }
                bytes
            }
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|_| AuthError::KeyringUnavailable)
    }

    pub(super) fn store(db: &impl Credentials, value: &impl serde::Serialize) -> Result<(), AuthError> {
        let old = db.read("")?;
        let text = serde_json::to_string(value).map_err(|_| AuthError::KeyringUnavailable)?;
        let parts = split_chunks(&text);
        if parts.len() > MAX_CHUNKS {
            return Err(AuthError::KeyringUnavailable);
        }
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|_| AuthError::KeyringUnavailable)?;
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
        // The new head is committed. Cleanup must not make the caller treat a successful
        // refresh as failed; never remove any of the currently published chunks.
        if let Some(old) = old.as_deref().and_then(|raw| head(raw).ok()) {
            let _ = remove_parts(db, old);
        }
        Ok(())
    }

    pub(super) fn delete(db: &impl Credentials) -> Result<(), AuthError> {
        let old = db.read("")?;
        db.remove("")?;
        if let Some(old) = old.as_deref().and_then(|raw| head(raw).ok()) {
            remove_parts(db, old)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn valid_chunk_header(raw: &[u8]) -> bool {
        matches!(head(raw), Ok(Head::Chunks { .. }))
    }
}

pub(super) const CURRENT_SLOT: &str = "current";
const INDEX_SLOT: &str = "account-index";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AccountRecord {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub added_at_ms: Option<i64>,
    #[serde(default)]
    pub cooldown: Option<Cooldown>,
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Cooldown {
    pub until: i64,
    pub estimated: bool,
    #[serde(default)]
    pub attempts: u8,
}

pub(super) fn rotation_default() -> bool {
    true
}

#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastMode {
    Off,
    #[default]
    TeamOnly,
    All,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AccountIndex {
    pub accounts: Vec<AccountRecord>,
    pub active: Option<String>,
    #[serde(default = "rotation_default")]
    pub auto_rotate: bool,
    #[serde(default)]
    pub fast_mode: FastMode,
}

pub(super) trait AccountVault: Send + Sync {
    fn slot(&self, name: &str) -> Result<std::sync::Arc<dyn TokenKeyring>, AuthError>;
    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError>;
    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError>;
}

pub(super) struct OsAccountVault;
impl AccountVault for OsAccountVault {
    fn slot(&self, name: &str) -> Result<std::sync::Arc<dyn TokenKeyring>, AuthError> {
        Ok(std::sync::Arc::new(OsTokenKeyring::new(name)?))
    }

    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
        let entry = OsTokenKeyring::new(INDEX_SLOT)?;
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::load(&entry)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = entry;
            Err(AuthError::Disabled)
        }
    }

    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError> {
        let entry = OsTokenKeyring::new(INDEX_SLOT)?;
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::store(&entry, index)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = (entry, index);
            Err(AuthError::Disabled)
        }
    }
}

/// Native provider credentials share the chunk protocol and IO lock, never OAuth slots.
pub struct ProviderKeySlot(OsTokenKeyring);

impl ProviderKeySlot {
    pub fn new(config: &std::path::Path, id: &str) -> Result<Self, AuthError> {
        let path = std::path::absolute(config).map_err(|_| AuthError::InvalidConfig)?;
        let mut hash = blake3::Hasher::new();
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(b"\0");
        hash.update(id.as_bytes());
        OsTokenKeyring::new(&format!("native-{}", hash.finalize().to_hex())).map(Self)
    }

    pub fn load(&self) -> Result<Option<String>, AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::load(&self.0)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }

    pub fn update(&self, value: Option<&str>) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            match value {
                Some(key) => chunks::store(&self.0, &key),
                None => chunks::delete(&self.0),
            }
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = (&self.0, value);
            Err(AuthError::Disabled)
        }
    }
}

/// 不支持的平台或未启用实验特性时安全失败。
/// Fail closed on unsupported platforms or when the experimental feature is off.
pub struct OsTokenKeyring {
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    account: String,
}
impl OsTokenKeyring {
    pub fn new(account: &str) -> Result<Self, AuthError> {
        if account.is_empty() {
            return Err(AuthError::InvalidConfig);
        }
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let keyring = Self { account: account.to_owned() };
            let _ = keyring.entry("")?;
            Ok(keyring)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }

    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    fn entry(&self, suffix: &str) -> Result<keyring::Entry, AuthError> {
        keyring::Entry::new(SERVICE, &format!("{}{suffix}", self.account)).map_err(|_| AuthError::KeyringUnavailable)
    }
}

#[cfg(all(windows, feature = "chatgpt-experimental"))]
impl chunks::Credentials for OsTokenKeyring {
    fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, AuthError> {
        match self.entry(suffix)?.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(AuthError::KeyringUnavailable),
        }
    }

    fn read_legacy_password(&self) -> Result<String, AuthError> {
        self.entry("")?.get_password().map_err(|_| AuthError::KeyringUnavailable)
    }

    fn write(&self, suffix: &str, value: &[u8]) -> Result<(), AuthError> {
        self.entry(suffix)?.set_secret(value).map_err(|_| AuthError::KeyringUnavailable)
    }

    fn remove(&self, suffix: &str) -> Result<(), AuthError> {
        match self.entry(suffix)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(AuthError::KeyringUnavailable),
        }
    }
}

// A reader in this process must not race deletion of the generation it just read.
#[cfg(all(windows, feature = "chatgpt-experimental"))]
static KEYRING_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl TokenKeyring for OsTokenKeyring {
    fn delete(&self) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::delete(self)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        Err(AuthError::Disabled)
    }

    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::load(self)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        Err(AuthError::Disabled)
    }

    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let _guard = KEYRING_IO.lock().map_err(|_| AuthError::KeyringUnavailable)?;
            chunks::store(self, tokens)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = tokens;
            Err(AuthError::Disabled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::chunks::{split_chunks, CHUNK_BYTES};
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
    };

    #[derive(Default)]
    struct MemoryCredentials {
        entries: RefCell<BTreeMap<String, Vec<u8>>>,
        fail_write: Cell<Option<usize>>,
        writes: Cell<usize>,
    }
    impl chunks::Credentials for MemoryCredentials {
        fn read(&self, suffix: &str) -> Result<Option<Vec<u8>>, AuthError> {
            Ok(self.entries.borrow().get(suffix).cloned())
        }
        fn read_legacy_password(&self) -> Result<String, AuthError> {
            let raw = self.read("")?.ok_or(AuthError::KeyringUnavailable)?;
            let units: Vec<_> = raw.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
            String::from_utf16(&units).map_err(|_| AuthError::KeyringUnavailable)
        }
        fn write(&self, suffix: &str, value: &[u8]) -> Result<(), AuthError> {
            let i = self.writes.get();
            self.writes.set(i + 1);
            if Some(i) == self.fail_write.get() {
                return Err(AuthError::KeyringUnavailable);
            }
            self.entries.borrow_mut().insert(suffix.to_owned(), value.to_vec());
            Ok(())
        }
        fn remove(&self, suffix: &str) -> Result<(), AuthError> {
            self.entries.borrow_mut().remove(suffix);
            Ok(())
        }
    }

    fn tokens(byte: &str, len: usize) -> TokenSet {
        serde_json::from_value(serde_json::json!({
            "issuer": "test", "account_id": "test", "access_token": byte.repeat(20),
            "refresh_token": byte.repeat(len), "expires_at_secs": 1
        }))
        .unwrap()
    }

    #[test]
    fn partial_chunk_and_head_failures_keep_the_previous_tokens_intact() {
        let db = MemoryCredentials::default();
        let old = tokens("a", 2400);
        let new = tokens("b", 2600);
        chunks::store(&db, &old).unwrap();
        let before = db.entries.borrow().clone();
        let part_count = split_chunks(&serde_json::to_string(&new).unwrap()).len();
        assert_eq!(part_count, 2);
        for failed in [1, part_count] {
            db.writes.set(0);
            db.fail_write.set(Some(failed));
            assert!(chunks::store(&db, &new).is_err());
            assert_eq!(*db.entries.borrow(), before);
            let loaded = chunks::load::<TokenSet>(&db).unwrap().unwrap();
            assert_eq!(loaded.access_token, old.access_token);
            assert_eq!(loaded.refresh_token, old.refresh_token);
        }
        db.fail_write.set(None);
        chunks::store(&db, &new).unwrap();
        let loaded = chunks::load::<TokenSet>(&db).unwrap().unwrap();
        assert_eq!(loaded.access_token, new.access_token);
        assert_eq!(loaded.refresh_token, new.refresh_token);
        assert!(before.keys().filter(|k| !k.is_empty()).all(|k| !db.entries.borrow().contains_key(k)));
        chunks::delete(&db).unwrap();
        assert!(db.entries.borrow().is_empty());
        assert!(chunks::load::<TokenSet>(&db).unwrap().is_none());
    }

    #[test]
    fn reads_legacy_password_and_chunk_formats_then_upgrades() {
        use super::chunks::Credentials;
        let db = MemoryCredentials::default();
        let old = tokens("a", 100);
        let text = serde_json::to_string(&old).unwrap();
        let legacy: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        db.write("", &legacy).unwrap();
        assert_eq!(chunks::load::<TokenSet>(&db).unwrap().unwrap().refresh_token, old.refresh_token);
        db.write("", b"HCHUNK1:1").unwrap();
        db.write("#0", text.as_bytes()).unwrap();
        assert_eq!(chunks::load::<TokenSet>(&db).unwrap().unwrap().refresh_token, old.refresh_token);
        let new = tokens("b", 2500);
        chunks::store(&db, &new).unwrap();
        assert!(db.read("#0").unwrap().is_none());
        assert!(db.read("").unwrap().unwrap().starts_with(b"HCHUNK2:"));
        assert_eq!(chunks::load::<TokenSet>(&db).unwrap().unwrap().refresh_token, new.refresh_token);
    }

    #[test]
    fn splits_large_tokens_into_parts_under_blob_limit() {
        let text = "x".repeat(4_100);
        let parts = split_chunks(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= CHUNK_BYTES && p.len() < 2560));
        assert_eq!(parts.concat(), text.as_bytes());
    }
    /// 真实写 Windows 凭据库：cargo test -p harness-providers --features chatgpt-experimental -- --ignored real_keyring
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    #[test]
    #[ignore]
    fn real_keyring_roundtrip_with_large_tokens() {
        let kr = OsTokenKeyring::new("harness-selftest-chunks").unwrap();
        let tokens: TokenSet = serde_json::from_value(serde_json::json!({
            "issuer": "https://auth.openai.com", "account_id": "acct-test",
            "access_token": "a".repeat(3_000), "refresh_token": "r".repeat(400), "expires_at_secs": 1
        }))
        .unwrap();
        kr.store(&tokens).unwrap();
        let back = kr.load().unwrap().expect("stored");
        assert_eq!(back.access_token.len(), 3_000);
        let small: TokenSet = serde_json::from_value(serde_json::json!({
            "issuer": "i", "account_id": "a", "access_token": "t", "refresh_token": "r", "expires_at_secs": 1
        }))
        .unwrap();
        kr.store(&small).unwrap();
        assert_eq!(kr.load().unwrap().unwrap().access_token, "t");
        kr.delete().unwrap();
        assert!(kr.load().unwrap().is_none());
    }
    #[test]
    fn header_parsing_rejects_garbage_and_out_of_range() {
        assert!(chunks::valid_chunk_header(b"HCHUNK1:3"));
        assert!(!chunks::valid_chunk_header(b"HCHUNK1:0"));
        assert!(!chunks::valid_chunk_header(b"HCHUNK1:999"));
        assert!(!chunks::valid_chunk_header(br#"{"issuer":1}"#));
        assert!(!chunks::valid_chunk_header(b"HCHUNK2:invalid:2"));
    }
}
